//! 公开 CI 只传输密文，认证通过并核对来源后才能向发布任务交付明文。
mod keys;

use std::{
    env,
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Write, stdout},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    result,
};

use clap::{Subcommand, ValueEnum};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_slice, to_vec};
use zeroize::Zeroizing;

use crate::receipt::Submission;

type Result<T> = result::Result<T, Box<dyn Error>>;
type Key = Zeroizing<[u8; 32]>;

const MAGIC: &[u8] = b"nixcache-artifact-v1\0";
const KEY_NAME: &str = "NIXCACHE_ARTIFACT_KEY";

#[derive(Subcommand, Debug)]
pub enum Artifact {
    /// 生成密钥、加密备份，写入本地凭据库和指定仓库的 Actions Secret
    InitKey {
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "artifact-key.age")]
        backup: PathBuf,
    },
    /// 将加密备份导入本机，可同时补写缺失的 Actions Secret
    ImportKey {
        backup: PathBuf,
        #[arg(long)]
        publish_to: Option<String>,
    },
    /// 在本机解密附件。未指定输出时写到标准输出
    Decrypt {
        input: PathBuf,
        #[arg(long)]
        backup: Option<PathBuf>,
        /// 只从可无交互读取的本机凭据库获取密钥，禁止询问备份密码
        #[arg(long, conflicts_with = "backup")]
        non_interactive: bool,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// CI 在上传前加密文件
    Seal {
        purpose: Purpose,
        input: PathBuf,
        output: PathBuf,
    },
    /// CI 校验运行、平台、用途与输入后解密
    Open {
        purpose: Purpose,
        input: PathBuf,
        output: PathBuf,
    },
    /// 在执行有副作用的任务前确认密钥可用
    CheckKey,
}

#[derive(Clone, Copy, Debug, ValueEnum, Serialize, Deserialize, PartialEq, Eq)]
pub enum Purpose {
    Receipt,
    Plan,
    PreparationFailure,
    Snapshot,
    Backup,
    Sample,
    Metrics,
    Observation,
    Inputs,
    Gc,
    Inventory,
    Diagnostic,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Context {
    purpose: Purpose,
    repository: String,
    run: u64,
    attempt: u64,
    system: Option<String>,
    input: Option<String>,
    target: Option<String>,
}

impl Context {
    fn current(purpose: Purpose) -> Result<Self> {
        let field = |name| env::var(name).ok().filter(|s| !s.is_empty());
        let run = env::var("GITHUB_RUN_ID")?.parse()?;
        let attempt = env::var("GITHUB_RUN_ATTEMPT")?.parse()?;
        let repository = field("GITHUB_REPOSITORY").ok_or("缺少运行仓库")?;
        if run == 0 || attempt == 0 {
            return Err("无效的运行标识".into());
        }
        let system = field("NIXCACHE_SYSTEM");
        let input = field("NIXCACHE_INPUT_ID");
        let target = field("NIXCACHE_REPO");
        if purpose == Purpose::Receipt && (system.is_none() || input.is_none() || target.is_none())
        {
            return Err("回执缺少平台、输入标识或目标仓库".into());
        }
        Ok(Self {
            purpose,
            repository,
            run,
            attempt,
            system,
            input,
            target,
        })
    }

    fn accepts(&self, original: &Self) -> bool {
        // 仅同一运行的成功任务可跨尝试复用，回执的原始尝试不能被改写。
        self.purpose == original.purpose
            && self.repository == original.repository
            && self.run == original.run
            && self.system == original.system
            && self.input == original.input
            && self.target == original.target
            && original.attempt > 0
            && original.attempt <= self.attempt
    }

    fn check_receipt(&self, bytes: &[u8]) -> Result<()> {
        if self.purpose != Purpose::Receipt {
            return Ok(());
        }
        let submission: Submission = from_slice(bytes).map_err(|_| "无法读取构建回执")?;
        let receipt = submission.receipt;
        if Some(self.attempt) != submission.capture.attempt
            || self.input != submission.capture.input
            || self.system.as_deref() != Some(receipt.system.as_str())
            || receipt.origin.as_ref().and_then(|o| o.run_id) != Some(self.run)
            || !self
                .target
                .as_ref()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&receipt.repo))
        {
            return Err("构建回执与加密上下文不匹配".into());
        }
        Ok(())
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "系统随机源不可用")?;
    Ok(bytes)
}

fn cipher(key: &Key) -> Result<LessSafeKey> {
    Ok(LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| "无效的附件密钥")?,
    ))
}

fn seal(key: &Key, context: &Context, body: &[u8]) -> Result<Vec<u8>> {
    context.check_receipt(body)?;
    // 上下文包含私有提交标识，和正文一起加密。头部仅含格式与随机 nonce。
    let mut payload = to_vec(context)?;
    payload.push(b'\n');
    payload.extend_from_slice(body);
    let nonce = random::<12>()?;
    cipher(key)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MAGIC),
            &mut payload,
        )
        .map_err(|_| "附件加密失败")?;
    Ok([MAGIC, &nonce, &payload].concat())
}

fn open<'a>(key: &Key, expected: Option<&Context>, bytes: &'a mut [u8]) -> Result<&'a [u8]> {
    let (context, body) = open_context(key, bytes)?;
    if expected.is_some_and(|e| !e.accepts(&context)) {
        return Err("附件来源或用途不匹配".into());
    }
    Ok(body)
}

/// 整轮收尾只接受对应平台的原始认证密文，缺件不能由同名明文或其他尝试替代。
pub(crate) fn open_receipt(path: &Path, system: &str, attempt: u64, input: &str) -> Result<String> {
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(&keys::ci()?, &mut bytes)?;
    if context.purpose != Purpose::Receipt
        || context.repository != env::var("GITHUB_REPOSITORY")?
        || context.run != env::var("GITHUB_RUN_ID")?.parse::<u64>()?
        || context.attempt != attempt
        || attempt == 0
        || attempt > env::var("GITHUB_RUN_ATTEMPT")?.parse::<u64>()?
        || context.system.as_deref() != Some(system)
        || context.input.as_deref() != Some(input)
        || context.target != Some(env::var("NIXCACHE_REPO")?)
    {
        return Err("回执来源尝试、输入或平台不匹配".into());
    }
    Ok(String::from_utf8(body.to_vec())?)
}

// 计量可以覆盖同一次运行的多次尝试。附件名、平台、尝试和目标均须与密文相符。
pub(crate) fn open_metrics<'a>(name: &str, bytes: &'a mut [u8]) -> Result<&'a [u8]> {
    let (context, body) = open_context(&keys::ci()?, bytes)?;
    let mut expected = Context::current(Purpose::Metrics)?;
    expected.system = context.system.clone();
    let stage = context
        .system
        .as_ref()
        .map_or_else(|| "publish".into(), |s| format!("build-{s}"));
    if expected.target.is_none()
        || !expected.accepts(&context)
        || name != format!("nixcache-upload-{stage}-attempt-{}", context.attempt)
    {
        return Err("计量来源与任务不符".into());
    }
    Ok(body)
}

// 独立验收不再有原构建的环境变量。输入和参与平台已经在加密正文中固定。
fn snapshot_context() -> Result<Context> {
    let mut context = Context::current(Purpose::Snapshot)?;
    context.system = None;
    context.input = None;
    Ok(context)
}

pub(crate) fn seal_diagnostic(path: &Path, body: &[u8]) -> Result<()> {
    write_new(
        path,
        &seal(&keys::ci()?, &Context::current(Purpose::Diagnostic)?, body)?,
    )
}

/// 修复作业与构建分属不同运行。只接收同仓、同目标、指定构建尝试的验收材料。
pub(crate) fn open_repair(
    path: &Path,
    purpose: Purpose,
    run: u64,
    attempt: u64,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut expected = snapshot_context()?;
    if run == 0
        || attempt == 0
        || run == expected.run
        || expected.target.is_none()
        || !matches!(purpose, Purpose::Diagnostic | Purpose::Snapshot)
    {
        return Err("修复来源无效".into());
    }
    expected.run = run;
    expected.attempt = attempt;
    expected.purpose = purpose;
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(&keys::ci()?, &mut bytes)?;
    if context != expected {
        return Err("修复附件来源或用途不匹配".into());
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) fn seal_backup(path: &Path, body: &[u8]) -> Result<()> {
    let context = Context::current(Purpose::Backup)?;
    let key = keys::ci()?;
    write_new(path, &seal(&key, &context, body)?)?;
    let mut bytes = Zeroizing::new(fs::read(path)?);
    if open(&key, Some(&context), &mut bytes)? != body {
        return Err("备份回读核验失败".into());
    }
    Ok(())
}

/// 恢复在另一台管理员机器进行，必须显式核对原始仓库、运行及尝试，不能跨运行借用附件。
pub(crate) fn open_backup(
    path: &Path,
    repository: &str,
    run: u64,
    attempt: u64,
    key_backup: Option<&Path>,
) -> Result<Zeroizing<Vec<u8>>> {
    let key = if key_backup.is_none() && env::var_os(KEY_NAME).is_some() {
        keys::ci()?
    } else {
        keys::local(key_backup)?
    };
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(&key, &mut bytes)?;
    if context.purpose != Purpose::Backup
        || !context.repository.eq_ignore_ascii_case(repository)
        || context.run != run
        || run == 0
        || context.attempt != attempt
        || attempt == 0
        || context.target != Some(env::var("NIXCACHE_REPO")?)
    {
        return Err("备份来源或用途不匹配".into());
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) fn seal_round(path: &Path, purpose: Purpose, round: u64, body: &[u8]) -> Result<()> {
    let mut context = snapshot_context()?;
    if context.target.is_none() || round == 0 || round > context.attempt {
        return Err("轮次或仓库不符".into());
    }
    context.purpose = purpose;
    context.attempt = round;
    write_new(path, &seal(&keys::ci()?, &context, body)?)
}

pub(crate) fn open_round(path: &Path, purpose: Purpose, round: u64) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(&keys::ci()?, &mut bytes)?;
    let mut expected = snapshot_context()?;
    expected.purpose = purpose;
    if expected.target.is_none() || !expected.accepts(&context) || context.attempt != round {
        return Err("快照附件来源不符".into());
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) struct ReportKey(Key);
impl ReportKey {
    pub(crate) fn local(backup: Option<&Path>) -> Result<Self> {
        Ok(Self(keys::local(backup)?))
    }

    pub(crate) fn read(
        &self,
        mut bytes: Vec<u8>,
        purpose: Purpose,
        repo: &str,
        run: u64,
    ) -> Result<Value> {
        let (context, body) = open_context(&self.0, &mut bytes)?;
        if context.purpose != purpose
            || context.run != run
            || !context.repository.eq_ignore_ascii_case(repo)
        {
            return Err("报告来源或用途不匹配".into());
        }
        Ok(from_slice(body)?)
    }
}

fn open_context<'a>(key: &Key, bytes: &'a mut [u8]) -> Result<(Context, &'a [u8])> {
    let (header, payload) = bytes
        .split_at_mut_checked(MAGIC.len() + 12)
        .ok_or("附件已截断")?;
    let nonce = header.strip_prefix(MAGIC).ok_or("未知附件版本")?;
    let raw = cipher(key)?
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).map_err(|_| "无效附件")?,
            Aad::from(MAGIC),
            payload,
        )
        .map_err(|_| "附件认证失败")?;
    let split = raw
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("缺少附件上下文")?;
    let context: Context = from_slice(&raw[..split])?;
    let body = &raw[split + 1..];
    context.check_receipt(body)?;
    Ok((context, body))
}

pub(crate) fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = private_file(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub fn run(command: Artifact) -> Result<()> {
    match command {
        Artifact::InitKey { repo, backup } => keys::initialize(&repo, &backup),
        Artifact::ImportKey { backup, publish_to } => keys::import(&backup, publish_to.as_deref()),
        Artifact::CheckKey => keys::ci().map(drop),
        Artifact::Seal {
            purpose,
            input,
            output,
        } => {
            if matches!(purpose, Purpose::Plan | Purpose::Snapshot) {
                return Err("计划和发布记录只能由统一发布任务生成".into());
            }
            let bytes = Zeroizing::new(fs::read(input)?);
            write_new(
                &output,
                &seal(&keys::ci()?, &Context::current(purpose)?, &bytes)?,
            )
        }
        Artifact::Open {
            purpose,
            input,
            output,
        } => {
            let mut bytes = Zeroizing::new(fs::read(input)?);
            write_new(
                &output,
                open(&keys::ci()?, Some(&Context::current(purpose)?), &mut bytes)?,
            )
        }
        Artifact::Decrypt {
            input,
            backup,
            non_interactive,
            output,
        } => {
            let mut bytes = Zeroizing::new(fs::read(input)?);
            let key = if non_interactive {
                keys::silent()?
            } else {
                keys::local(backup.as_deref())?
            };
            let body = open(&key, None, &mut bytes)?;
            if let Some(path) = output {
                write_new(&path, body)
            } else {
                Ok(stdout().lock().write_all(body)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            purpose: Purpose::Diagnostic,
            repository: "owner/ci".into(),
            run: 4,
            attempt: 2,
            system: Some("x86_64-linux".into()),
            input: Some("private-revision".into()),
            target: Some("owner/cache".into()),
        }
    }

    #[test]
    fn envelope_hides_context_and_authenticates_every_byte_and_origin() {
        let key = Key::new([7; 32]);
        let sealed = seal(&key, &context(), b"private-data").unwrap();
        assert!(!sealed.windows(7).any(|part| part == b"private"));
        assert_ne!(sealed, seal(&key, &context(), b"private-data").unwrap());
        for i in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[i] ^= 1;
            assert!(open(&key, None, &mut changed).is_err());
        }
        assert!(open(&Key::new([1; 32]), None, &mut sealed.clone()).is_err());
        for wrong in [
            Context {
                purpose: Purpose::Gc,
                ..context()
            },
            Context {
                input: None,
                ..context()
            },
            Context {
                repository: "another/ci".into(),
                ..context()
            },
            Context {
                target: None,
                ..context()
            },
            Context {
                run: 5,
                ..context()
            },
            Context {
                system: None,
                ..context()
            },
            Context {
                attempt: 1,
                ..context()
            },
        ] {
            assert!(open(&key, Some(&wrong), &mut sealed.clone()).is_err());
        }
        let retry = Context {
            attempt: 3,
            ..context()
        };
        assert_eq!(
            open(&key, Some(&retry), &mut sealed.clone()).unwrap(),
            b"private-data"
        );
    }
}
