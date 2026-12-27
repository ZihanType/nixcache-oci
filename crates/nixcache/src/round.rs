//! 每轮只关闭和续期一次。某个平台的附件失效不能让其他平台失去验收材料。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fs::{OpenOptions, read_to_string},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{IndexEntry, StoreHash, SystemArch, timestamp, validate_store_path};
use nixcache_ghcr::{OciClient, ReqwestTransport, create_tokio_reqwest_client};
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_writer};
use time::{Duration, UtcDateTime};

use crate::{
    BuilderError,
    artifact::open_receipt,
    cli::ReadArgs,
    env::Env,
    metadata::MetadataClient,
    nix::CaptureMode,
    receipt::{Submission, check_content, content, trust},
    retention::invalid,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Round {
    pub(crate) repo: String,
    pub(crate) run: u64,
    pub(crate) attempt: u64,
    pub(crate) input: String,
    pub(crate) attempts: BTreeMap<String, u64>,
    pub(crate) receipts: BTreeMap<String, String>,
    pub(crate) renewed_at: i64,
    pub(crate) failed: bool,
}

fn save(path: &Path, value: &impl Serialize) -> Result<(), BuilderError> {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    to_writer(file, value)?;
    Ok(())
}

async fn validate(
    submission: &Submission,
    key: &str,
    index: &HashMap<StoreHash, IndexEntry>,
    oci: &OciClient<ReqwestTransport>,
    carried: bool,
) -> Result<(), BuilderError> {
    submission.validate(key)?;
    let capture = &submission.capture;
    if capture.build_json_mode != Some(CaptureMode::BuildClosure) || capture.probe.is_none() {
        return Err(invalid("缺少构建闭包或独立验收探针"));
    }
    let mut blobs = HashMap::new();
    for item in &capture.paths {
        let hash = validate_store_path(&item.path)?;
        match (capture.private.get(&hash), index.get(&hash)) {
            (None, None) => (),
            (Some(stored), Some(entry)) if stored.entry == *entry => {
                if carried {
                    blobs.insert(entry.nar_digest.clone(), entry.narinfo_meta.file_size);
                }
            }
            _ => return Err(invalid("原回执依赖已缺失或内容变更")),
        }
    }
    if carried {
        // 沿用回执不能超过加密附件的两天期限。原私有归档要重新 HEAD，禁止写回缺失清单。
        let issued = timestamp::parse(&submission.receipt.timestamp)
            .ok_or_else(|| invalid("无效回执时间"))?;
        let now = UtcDateTime::now();
        if now < issued || now - issued >= Duration::days(2) {
            return Err(invalid("原回执已过期"));
        }
        stream::iter(blobs)
            .map(|(digest, size)| async move {
                if oci.blobs().head_size(digest.as_str()).await? != size {
                    return Err(invalid("原回执归档缺失"));
                }
                Ok::<_, BuilderError>(())
            })
            .buffer_unordered(8)
            .try_collect::<Vec<_>>()
            .await?;
    }
    Ok(())
}

pub async fn finish(
    input: &Path,
    dir: &Path,
    diagnostics: Option<&Path>,
    target: ReadArgs,
) -> Result<(), Box<dyn Error>> {
    let metadata = MetadataClient::from_actions(input)?;
    // 收尾作业最先撤销待发布授权，附件丢失和冲突不能阻止关闭。
    metadata.close_round().await?;
    let conflicts = metadata.conflicts().await?;
    if !conflicts.is_empty()
        && let Some(path) = diagnostics
    {
        save(path, &conflicts)?;
    }
    let (repo, registry, credentials) = target.oci.authenticated(&target.auth).await?;
    if repo != metadata.identity().repo {
        return Err("目标仓库不符".into());
    }
    let oci =
        create_tokio_reqwest_client(&registry, &repo, credentials, false, Default::default())?;
    let key = trust(None).await?;
    let selection: BTreeMap<String, u64> =
        from_str(&Env::get("NIXCACHE_RECEIPT_ATTEMPTS").ok_or("缺少回执来源")?)?;
    let mut round = Round {
        repo,
        run: metadata.identity().run_id.parse()?,
        attempt: metadata.identity().run_attempt.parse()?,
        input: read_to_string(input)?,
        attempts: BTreeMap::new(),
        receipts: BTreeMap::new(),
        renewed_at: 0,
        failed: !conflicts.is_empty(),
    };
    let production = metadata.index().await?;
    if production.public_key.as_ref() != Some(&key) {
        return Err("可信公钥不符".into());
    }
    let mut index = HashMap::new();
    for entry in production.entries {
        index.insert(entry.store_hash().ok_or("无效生产条目")?, entry);
    }
    let mut probes = HashSet::new();
    let mut incoming = HashMap::new();
    let mut carried: BTreeMap<u64, BTreeSet<StoreHash>> = BTreeMap::new();
    for (system, attempt) in selection {
        if !SystemArch::from(system.as_str()).is_known() {
            return Err("无效平台".into());
        }
        let path = dir.join(format!("receipt-{system}.enc"));
        let valid = async {
            let body = open_receipt(&path, &system, attempt, &round.input)?;
            let submission: Submission = from_str(&body)?;
            validate(&submission, &key, &index, &oci, attempt != round.attempt).await?;
            let capture = submission.capture;
            let probe = capture.probe.ok_or("缺少探针")?;
            if !probes.insert(probe) {
                return Err("重复的验收探针".into());
            }
            for item in &capture.paths {
                check_content(
                    &mut incoming,
                    &validate_store_path(&item.path)?,
                    &content(item)?,
                )?;
            }
            if attempt != round.attempt {
                carried
                    .entry(attempt)
                    .or_default()
                    .extend(capture.private.into_keys());
            }
            Ok::<_, Box<dyn Error>>(body)
        }
        .await;
        match valid {
            Ok(body) => {
                round.attempts.insert(system.clone(), attempt);
                round.receipts.insert(system, body);
            }
            Err(_) => {
                round.failed = true;
                eprintln!("{system} 回执缺失或核验失败，已排除此平台");
            }
        }
    }
    round.renewed_at = metadata.renew(carried).await?;
    save(&target.output, &round)?;
    if round.failed {
        return Err("已保留有效回执，整轮存在发布冲突或失效回执".into());
    }
    Ok(())
}
