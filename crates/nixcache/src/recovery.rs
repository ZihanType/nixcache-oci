//! 只在管理员本机使用 cf；不允许普通构建触发恢复。
mod closure;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    result,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::{Args, Subcommand};
use nixcache_core::{
    backup::{Recovery, Saved},
    metadata::{BATCH_LIMIT, BuildIdentity},
};
use nixcache_ghcr::{
    OciClient, ReqwestTransport, canonical_repository, create_tokio_reqwest_client,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, to_string, to_vec};
use zeroize::Zeroizing;

use crate::{
    artifact::{open_backup, write_new},
    backup::Backup,
    device::{query, valid_database, valid_name},
    env::Env,
    init::check_private_package,
    metadata::recover,
    options::{AuthTokenArgs, OciTargetArgs},
    receipt::trust,
    snapshot::cache,
};

type Result<T> = result::Result<T, Box<dyn Error>>;

const MARKER: &str = "NIXCACHE_MAINTENANCE";
const WORKER: &str = "nixcache-metadata";

#[derive(Args, Debug)]
pub struct Recover {
    #[arg(long, env = "NIXCACHE_D1_ID", hide_env_values = true)]
    database: String,
    #[arg(long)]
    session: PathBuf,
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Subcommand, Debug)]
enum Operation {
    /// 进入维护，按时间点或加密附件恢复，记录需要重新登记的全部设备名
    Begin {
        #[arg(long, value_delimiter = ',', required = true)]
        devices: Vec<String>,
        /// cf d1 time-travel 返回的书签
        #[arg(long, required_unless_present = "input", conflicts_with = "input")]
        bookmark: Option<String>,
        /// 已下载的独立加密备份，仅和原始公开仓库、运行、尝试一同使用
        #[arg(long, requires_all = ["repository","run","attempt"])]
        input: Option<PathBuf>,
        #[arg(long, requires = "input")]
        repository: Option<String>,
        #[arg(long, requires = "input")]
        run: Option<u64>,
        #[arg(long, requires = "input")]
        attempt: Option<u64>,
        /// 未使用系统凭据库时，在本机通过备份密码打开的附件密钥文件
        #[arg(long, requires = "input")]
        key_backup: Option<PathBuf>,
    },
    /// 重新核对全部新设备和归档，完整验收通过后解除维护
    Reopen,
}

fn cf(args: &[&str]) -> Result<()> {
    let result = Command::new("cf")
        .args(args)
        .output()
        .map_err(|_| "无法启动 cf")?;
    if !result.status.success() {
        return Err("cf 管理操作失败，请保持维护状态".into());
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Session {
    database: String,
    endpoint: String,
    proof: String,
    devices: BTreeSet<String>,
    digest: String,
}

async fn probe(proof: &str) -> Result<i64> {
    let repo = canonical_repository(&Env::get("NIXCACHE_REPO").ok_or("缺少目标仓库")?)?;
    Ok(recover(
        proof,
        &Recovery::Probe {
            repo,
            public_key: trust(None).await?,
        },
    )
    .await?)
}

async fn lock(db: &str, proof: &str) -> Result<i64> {
    let session = BuildIdentity::input_hash(proof.as_bytes());
    let rows = query(
        db,
        "UPDATE recovery SET session = ? WHERE singleton = 1 RETURNING session AS name",
        &[&session],
    )?;
    if rows.len() != 1 || rows[0].name != session {
        return Err("无法确认 D1 目标".into());
    }
    probe(proof).await
}

async fn read(proof: &str) -> Result<Backup> {
    Backup::read(|after| async move { Ok(recover(proof, &Recovery::Read { after }).await?) }).await
}

async fn oci(auth: &AuthTokenArgs) -> Result<OciClient<ReqwestTransport>> {
    let target = OciTargetArgs {
        repo: Env::get("NIXCACHE_REPO"),
    };
    let (repo, registry, credentials) = target.authenticated(auth).await?;
    let client =
        create_tokio_reqwest_client(&registry, &repo, credentials, false, Default::default())?;
    check_private_package(&client).await?;
    Ok(client)
}

fn digest(backup: &Backup) -> Result<String> {
    Ok(BuildIdentity::input_hash(&to_vec(backup)?))
}

async fn restore(
    mut backup: Backup,
    at: i64,
    auth: &AuthTokenArgs,
    mut session: Session,
    file: &Path,
) -> Result<()> {
    let proof = &session.proof;
    let before = backup.paths.len();
    closure::reconcile(&mut backup, at, &oci(auth).await?).await?;
    session.digest = digest(&backup)?;
    let retained = backup.paths.len();
    recover::<()>(proof, &Recovery::Reset).await?;
    let mut paths = backup.paths.into_iter();
    loop {
        let items = paths.by_ref().take(BATCH_LIMIT).collect::<Vec<_>>();
        if items.is_empty() {
            break;
        }
        recover::<()>(proof, &Recovery::Insert(items)).await?;
    }
    // 先恢复全部签名引用，再由 Worker 从故障归档递归重算可见性，和本地结果一起回读核对。
    let mut faults = backup.faults.into_iter();
    loop {
        let items = faults
            .by_ref()
            .take(BATCH_LIMIT)
            .collect::<BTreeMap<_, _>>();
        if items.is_empty() {
            break;
        }
        recover::<()>(proof, &Recovery::Isolate(items)).await?;
    }
    if digest(&read(proof).await?)? != session.digest {
        return Err("恢复回读与已核实内容不符".into());
    }
    write_new(file, &Zeroizing::new(to_vec(&session)?))?;
    println!(
        "维护中，已恢复 {retained} 条元数据，移除 {} 条。请逐台重新登记设备后验收。",
        before - retained
    );
    Ok(())
}

fn devices(db: &str) -> Result<BTreeSet<String>> {
    Ok(
        query(db, "SELECT name FROM read_devices ORDER BY name", &[])?
            .into_iter()
            .map(|row| row.name)
            .collect(),
    )
}

async fn reopen(args: &Recover, endpoint: &str) -> Result<()> {
    let session: Session = from_slice(&Zeroizing::new(fs::read(&args.session)?))?;
    let db = &args.database;
    if session.database != *db
        || session.endpoint != endpoint
        || session.devices.is_empty()
        || devices(db)? != session.devices
    {
        return Err("恢复目标或重新登记的设备集合不符".into());
    }
    let proof = &session.proof;
    let at = probe(proof).await?;
    let mut backup = read(proof).await?;
    let client = oci(&args.auth).await?;
    let cycles = closure::reconcile(&mut backup, at, &client).await?;
    if digest(&backup)? != session.digest {
        return Err("恢复期间归档或隔离范围发生变化，请重新恢复".into());
    }
    backup
        .paths
        .retain(|hash, _| !backup.isolated.contains(hash));
    if !backup
        .paths
        .values()
        .any(|item| matches!(item, Saved::Private { .. }))
    {
        return Err("无法确认完整的恢复范围，请重新恢复".into());
    }
    cache::verify_recovery(&backup, &cycles, client)
        .await
        .map_err(|_| "恢复验收失败，请核对私有和官方归档以及本机 Nix 验签环境")?;
    // 验收可能持续较长时间。再次核对会话、范围和设备，在同一条 SQL 中撤下内层保护。
    if digest(&read(proof).await?)? != session.digest {
        return Err("验收期间索引发生变化".into());
    }
    let marker = BuildIdentity::input_hash(proof.as_bytes());
    let rows = query(
        db,
        "UPDATE recovery SET session = NULL, opened_at = unixepoch()
         WHERE singleton = 1 AND session = ?
         AND (SELECT json_group_array(name) FROM (SELECT name FROM read_devices ORDER BY name)) = ?
         RETURNING 'ok' AS name",
        &[&marker, &to_string(&session.devices)?],
    )?;
    if rows.len() != 1 || rows[0].name != "ok" {
        return Err("验收期间恢复会话或设备发生变化".into());
    }
    cf(&[
        "workers", "secrets", "delete", MARKER, "--worker", WORKER, "--force",
    ])?;
    println!("重新登记的设备和完整归档验收通过，已解除维护。");
    Ok(())
}

pub async fn run(args: Recover) -> Result<()> {
    let db = &args.database;
    if !valid_database(db) {
        return Err("需要 D1 数据库 UUID".into());
    }
    let endpoint = Env::get("NIXCACHE_METADATA_URL").ok_or("缺少恢复服务地址")?;
    match args.operation {
        Operation::Begin {
            bookmark,
            devices,
            input,
            repository,
            run,
            attempt,
            key_backup,
        } => {
            let count = devices.len();
            let devices = devices.into_iter().collect::<BTreeSet<_>>();
            if devices.len() != count
                || devices.iter().any(|name| !valid_name(name))
                || args.session.try_exists()?
            {
                return Err("需要唯一的在用设备名及新的本机会话文件".into());
            }
            // 每次恢复独立生成 256 位能力；只有摘要经过 cf 参数和 Worker Secret 绑定。
            let mut random = [0u8; 32];
            SystemRandom::new()
                .fill(&mut random)
                .map_err(|_| "随机源不可用")?;
            let proof = URL_SAFE_NO_PAD.encode(random);
            let marker = BuildIdentity::input_hash(proof.as_bytes());
            cf(&[
                "workers",
                "secrets",
                "update",
                MARKER,
                "--worker",
                WORKER,
                "--type",
                "secret_text",
                "--text",
                &marker,
            ])?;
            let mut at = lock(db, &proof).await?;
            let backup = if let Some(bookmark) = bookmark {
                cf(&[
                    "d1",
                    "time-travel",
                    "restore",
                    db,
                    "--bookmark",
                    &bookmark,
                    "--force",
                ])?;
                at = lock(db, &proof).await?;
                query(db, "DELETE FROM read_devices RETURNING name", &[])?;
                read(&proof).await?
            } else {
                let raw = open_backup(
                    &input.ok_or("缺少附件")?,
                    &repository.ok_or("缺少来源")?,
                    run.ok_or("缺少运行")?,
                    attempt.ok_or("缺少尝试")?,
                    key_backup.as_deref(),
                )?;
                let backup: Backup = from_slice(&raw)?;
                if Env::get("NIXCACHE_REPO").as_ref() != Some(&backup.repo)
                    || backup.public_key != trust(None).await?
                {
                    return Err("备份目标或公钥不一致".into());
                }
                query(db, "DELETE FROM read_devices RETURNING name", &[])?;
                backup
            };
            let session = Session {
                database: db.clone(),
                endpoint,
                proof,
                devices,
                digest: String::new(),
            };
            restore(backup, at, &args.auth, session, &args.session).await
        }
        Operation::Reopen => reopen(&args, &endpoint).await,
    }
}
