//! 公开 CI 只传输密文，认证通过并核对来源后才能向发布任务交付明文。
use error2::prelude::*;
mod keys;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write, stdout},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    result,
    string::FromUtf8Error,
};

use crate::{credentials::CredentialError, options::CliError};
use age::{DecryptError, EncryptError};
use base64::DecodeError;
use clap::{Subcommand, ValueEnum};
use nixcache_core::{
    BuildRound, Repository, RunAttempt, RunId, SystemArch,
    json::{JsonError, from_slice},
};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::{
    inputs::{ArtifactSource, Inputs},
    options::AuthTokenArgs,
    receipt::Submission,
    round::{FrozenReceipt, Record},
};

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Vault(#[from] CredentialError),
    #[error(transparent)]
    Cli(#[from] CliError),
    #[error(transparent)]
    Encrypt(#[from] EncryptError),
    #[error(transparent)]
    Utf8(#[from] FromUtf8Error),
    #[error(transparent)]
    Decode(#[from] JsonError),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
    #[error("缺少附件密钥来源")]
    MissingKey,
    #[error("缺少 --run-id")]
    MissingRun,
    #[error("缺少 --run-attempt")]
    MissingAttempt,
    #[error("缺少 --run-repository")]
    MissingRepository,
    #[error("回执缺少平台、输入标识或目标仓库")]
    MissingReceiptFields,
    #[error("无法读取构建回执（{0}）")]
    ReceiptData(#[source] JsonError),
    #[error("构建回执与加密上下文不匹配")]
    ReceiptContext,
    #[error("系统随机源不可用")]
    Random,
    #[error("无效的附件密钥")]
    InvalidKey,
    #[error("附件加密失败")]
    Seal,
    #[error("附件来源或用途不匹配")]
    Origin,
    #[error("回执来源尝试、输入或平台不匹配")]
    ReceiptOrigin,
    #[error("计量来源与任务不符")]
    MetricsOrigin,
    #[error("修复来源无效")]
    RepairSource,
    #[error("修复附件来源或用途不匹配")]
    RepairOrigin,
    #[error("轮次或仓库不符")]
    Round,
    #[error("快照附件来源不符")]
    SnapshotOrigin,
    #[error("报告来源或用途不匹配")]
    ReportOrigin,
    #[error("附件已截断")]
    Truncated,
    #[error("未知附件版本")]
    Version,
    #[error("无效附件")]
    Nonce,
    #[error("附件认证失败")]
    Authentication,
    #[error("缺少附件上下文")]
    MissingContext,
    #[error("计划和发布记录只能由统一发布任务生成")]
    RestrictedPurpose,
    #[error("附件密钥编码错误（{0}）")]
    Encoding(#[source] DecodeError),
    #[error("附件密钥长度错误")]
    KeyLength,
    #[error("请明确指定唯一的附件密钥来源")]
    KeySource,
    #[error("已取消、两次密码不一致或系统对话框不可用")]
    Dialog,
    #[error("无法读取备份密码（{0}）")]
    PasswordEncoding(#[source] FromUtf8Error),
    #[error("备份密码不能为空")]
    EmptyPassword,
    #[error("两次密码不一致")]
    PasswordMismatch,
    #[error("无法打开密钥输入管道")]
    KeyPipe,
    #[error("凭据写入失败，已保留加密备份")]
    WriteKey,
    #[error("无法访问本机密钥，请用 --backup 指定加密备份（{0}）")]
    Load(#[source] CredentialError),
    #[error("无法无交互读取本机附件密钥，已停止（{0}）")]
    SilentLoad(#[source] CredentialError),
    #[error("无法确认目标仓库的 Secret 状态")]
    SecretList,
    #[error("目标仓库已存在附件密钥，拒绝覆盖")]
    SecretExists,
    #[error("备份密码错误或备份损坏（{0}）")]
    Backup(#[source] DecryptError),
    #[error("备份或本机密钥已存在，拒绝重新生成")]
    BackupExists,
    #[error("加密备份回读失败")]
    BackupMismatch,
    #[error("本机凭据回读失败")]
    VaultMismatch,
    #[error("本机已有另一把附件密钥，拒绝覆盖")]
    VaultConflict,
}

type Result<T> = result::Result<T, ArtifactError>;
type Key = Zeroizing<[u8; 32]>;

const MAGIC: &[u8] = b"nixcache-artifact-v1\0";
const KEY_NAME: &str = "NIXCACHE_ARTIFACT_KEY";

#[derive(Subcommand, Debug)]
pub enum Artifact {
    /// 生成密钥、加密备份，写入本地凭据库和指定仓库的 Actions Secret
    InitKey {
        #[command(flatten)]
        auth: AuthTokenArgs,
        #[arg(long)]
        repo: Repository,
        #[arg(long, default_value = "artifact-key.age")]
        backup: PathBuf,
    },
    /// 将加密备份导入本机，可同时补写缺失的 Actions Secret
    ImportKey {
        #[command(flatten)]
        auth: AuthTokenArgs,
        backup: PathBuf,
        #[arg(long)]
        publish_to: Option<Repository>,
    },
    /// 在本机解密附件。未指定输出时写到标准输出
    Decrypt {
        input: PathBuf,
        #[arg(long, conflicts_with_all = ["artifact_key_file", "artifact_key_stored"])]
        backup: Option<PathBuf>,
        /// 禁止询问备份密码或交互解锁本机凭据库
        #[arg(long, conflicts_with = "backup")]
        non_interactive: bool,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// CI 在上传前加密文件
    Seal {
        #[arg(long)]
        repo: Option<Repository>,
        #[arg(long,value_parser=SystemArch::parse_strict)]
        system: Option<SystemArch>,
        purpose: Purpose,
        input: PathBuf,
        output: PathBuf,
    },
    /// CI 校验运行、平台、用途与输入后解密
    Open {
        #[arg(long)]
        repo: Option<Repository>,
        #[arg(long,value_parser=SystemArch::parse_strict)]
        system: Option<SystemArch>,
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
    repository: Repository,
    run: RunId,
    attempt: RunAttempt,
    system: Option<SystemArch>,
    input: Option<String>,
    target: Option<Repository>,
}

/// 一次命令只从指定来源取一次密钥，收齐多份回执时共用同一份运行身份。
pub(crate) struct Run<'a> {
    pub inputs: &'a Inputs,
    pub target: Option<Repository>,
    system: Option<SystemArch>,
    key: Option<Key>,
}
impl<'a> Run<'a> {
    pub fn new(
        inputs: &'a Inputs,
        target: Option<Repository>,
        system: Option<SystemArch>,
    ) -> Result<Self> {
        let key = if !matches!(inputs.artifact_key, ArtifactSource::Unspecified) {
            Some(keys::selected(inputs, None, false)?)
        } else {
            None
        };
        Ok(Self {
            inputs,
            target,
            system,
            key,
        })
    }
    pub fn key(&self) -> Result<&Key> {
        self.key.as_ref().ok_or(ArtifactError::MissingKey)
    }
    pub fn id(&self) -> Result<RunId> {
        self.inputs.run_id.ok_or(ArtifactError::MissingRun)
    }
    pub fn attempt(&self) -> Result<RunAttempt> {
        self.inputs.run_attempt.ok_or(ArtifactError::MissingAttempt)
    }
    fn repository(&self) -> Result<&Repository> {
        self.inputs
            .run_repository
            .as_ref()
            .ok_or(ArtifactError::MissingRepository)
    }
}

impl Context {
    fn current(session: &Run<'_>, purpose: Purpose) -> Result<Self> {
        let run = session.id()?;
        let attempt = session.attempt()?;
        let repository = session.repository()?.to_owned();
        let system = session.system;
        let input = if matches!(purpose, Purpose::Plan | Purpose::Snapshot) {
            None
        } else {
            session.inputs.input()?
        };
        let target = session.target.clone();
        if purpose == Purpose::Receipt && (system.is_none() || input.is_none() || target.is_none())
        {
            return Err(ArtifactError::MissingReceiptFields);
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
            && original.attempt <= self.attempt
    }

    // 通用加解密只导出已核对的原始字节。发布还会消费同一次解析得到的回执。
    fn checked_bytes<'a>(&self, bytes: &'a [u8]) -> Result<&'a [u8]> {
        match self.purpose {
            Purpose::Receipt => Ok(self.receipt(bytes)?.bytes),
            Purpose::Plan
            | Purpose::Snapshot
            | Purpose::PreparationFailure
            | Purpose::Sample
            | Purpose::Metrics
            | Purpose::Observation
            | Purpose::Inputs
            | Purpose::Gc
            | Purpose::Inventory
            | Purpose::Diagnostic => Ok(bytes),
        }
    }

    fn receipt<'a>(&self, bytes: &'a [u8]) -> Result<ReceiptView<'a>> {
        if self.purpose != Purpose::Receipt {
            return Err(ArtifactError::ReceiptOrigin);
        }
        let submission: Submission = from_slice(bytes).map_err(ArtifactError::ReceiptData)?;
        let receipt = &submission.receipt;
        if Some(self.attempt) != submission.capture.attempt
            || self.input != submission.capture.input
            || self.system != Some(receipt.system)
            || receipt.origin.run_id != self.run
            || receipt.origin.run_attempt != self.attempt
            || self.target.as_ref() != Some(&receipt.repo)
        {
            return Err(ArtifactError::ReceiptContext);
        }
        Ok(ReceiptView { bytes, submission })
    }
}

#[must_use]
pub(crate) struct ReceiptView<'a> {
    bytes: &'a [u8],
    submission: Submission,
}

impl ReceiptView<'_> {
    pub(crate) fn into_parts(self) -> Result<(String, Submission)> {
        Ok((String::from_utf8(self.bytes.to_vec())?, self.submission))
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| ArtifactError::Random)?;
    Ok(bytes)
}

fn cipher(key: &Key) -> Result<LessSafeKey> {
    Ok(LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| ArtifactError::InvalidKey)?,
    ))
}

fn seal(key: &Key, context: &Context, body: &[u8]) -> Result<Vec<u8>> {
    let body = context.checked_bytes(body)?;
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
        .map_err(|_| ArtifactError::Seal)?;
    Ok([MAGIC, &nonce, &payload].concat())
}

fn open<'a>(key: &Key, expected: Option<&Context>, bytes: &'a mut [u8]) -> Result<&'a [u8]> {
    let (context, body) = open_context(key, bytes)?;
    if expected.is_some_and(|e| !e.accepts(&context)) {
        return Err(ArtifactError::Origin);
    }
    context.checked_bytes(body)
}

/// 整轮收尾只接受对应平台的原始认证密文，缺件不能由同名明文或其他尝试替代。
pub(crate) fn open_receipt(
    session: &Run<'_>,
    path: &Path,
    system: SystemArch,
    attempt: RunAttempt,
    input: &str,
) -> Result<FrozenReceipt> {
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(session.key()?, &mut bytes)?;
    if &context.repository != session.repository()?
        || context.run != session.id()?
        || context.attempt != attempt
        || attempt > session.attempt()?
        || context.system != Some(system)
        || context.input.as_deref() != Some(input)
        || context.target != session.target
    {
        return Err(ArtifactError::ReceiptOrigin);
    }
    FrozenReceipt::from_artifact(context.receipt(body)?)
}

// 计量可以覆盖同一次运行的多次尝试。附件名、平台、尝试和目标均须与密文相符。
pub(crate) fn open_metrics<'a>(
    session: &Run<'_>,
    name: &str,
    bytes: &'a mut [u8],
) -> Result<&'a [u8]> {
    let (context, body) = open_context(session.key()?, bytes)?;
    let mut expected = Context::current(session, Purpose::Metrics)?;
    expected.system = context.system;
    let stage = context
        .system
        .as_ref()
        .map_or_else(|| "publish".into(), |s| format!("build-{s}"));
    if expected.target.is_none()
        || !expected.accepts(&context)
        || name != format!("nixcache-upload-{stage}-attempt-{}", context.attempt)
    {
        return Err(ArtifactError::MetricsOrigin);
    }
    Ok(body)
}

// 独立验收不再有原构建的环境变量。输入和参与平台已经在加密正文中固定。
fn snapshot_context(session: &Run<'_>) -> Result<Context> {
    let mut context = Context::current(session, Purpose::Snapshot)?;
    context.system = None;
    context.input = None;
    Ok(context)
}

pub(crate) fn seal_diagnostic(session: &Run<'_>, path: &Path, body: &[u8]) -> Result<()> {
    write_new(
        path,
        &seal(
            session.key()?,
            &Context::current(session, Purpose::Diagnostic)?,
            body,
        )?,
    )
}

pub(crate) enum RepairSource {
    Diagnostic(RunAttempt),
    Snapshot(BuildRound),
}

/// 修复作业与构建分属不同运行。只接收同仓、同目标、指定构建尝试的验收材料。
pub(crate) fn open_repair(
    session: &Run<'_>,
    path: &Path,
    run: RunId,
    source: RepairSource,
) -> Result<Zeroizing<Vec<u8>>> {
    let (purpose, attempt) = match source {
        RepairSource::Diagnostic(attempt) => (Purpose::Diagnostic, attempt),
        RepairSource::Snapshot(round) => (Purpose::Snapshot, round.originating_attempt()),
    };
    let mut expected = snapshot_context(session)?;
    if run == expected.run || expected.target.is_none() {
        return Err(ArtifactError::RepairSource);
    }
    expected.run = run;
    expected.attempt = attempt;
    expected.purpose = purpose;
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(session.key()?, &mut bytes)?;
    if context != expected {
        return Err(ArtifactError::RepairOrigin);
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) fn seal_round(path: &Path, record: Record<'_>) -> Result<()> {
    let session = record.session();
    let round = record.round().originating_attempt();
    let mut context = snapshot_context(session)?;
    if context.target.is_none() || round > context.attempt {
        return Err(ArtifactError::Round);
    }
    context.purpose = record.purpose();
    context.attempt = round;
    write_new(path, &seal(session.key()?, &context, record.bytes())?)
}

pub(crate) fn open_round(
    session: &Run<'_>,
    path: &Path,
    purpose: Purpose,
    round: BuildRound,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(fs::read(path)?);
    let (context, body) = open_context(session.key()?, &mut bytes)?;
    let mut expected = snapshot_context(session)?;
    expected.purpose = purpose;
    if expected.target.is_none()
        || !expected.accepts(&context)
        || BuildRound::from(context.attempt) != round
    {
        return Err(ArtifactError::SnapshotOrigin);
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) struct ReportKey(Key);
impl ReportKey {
    pub(crate) fn local(ctx: &Inputs, backup: Option<&Path>) -> Result<Self> {
        Ok(Self(keys::selected(ctx, backup, false)?))
    }

    pub(crate) fn read(
        &self,
        mut bytes: Vec<u8>,
        purpose: Purpose,
        repo: &Repository,
        run: RunId,
        attempt: RunAttempt,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let (context, body) = open_context(&self.0, &mut bytes)?;
        if context.purpose != purpose
            || context.run != run
            || context.attempt != attempt
            || &context.repository != repo
        {
            return Err(ArtifactError::ReportOrigin);
        }
        Ok(Zeroizing::new(body.to_vec()))
    }
}

fn open_context<'a>(key: &Key, bytes: &'a mut [u8]) -> Result<(Context, &'a [u8])> {
    let (header, payload) = bytes
        .split_at_mut_checked(
            MAGIC
                .len()
                .checked_add(12)
                .ok_or(ArtifactError::Truncated)?,
        )
        .ok_or(ArtifactError::Truncated)?;
    let nonce = header.strip_prefix(MAGIC).ok_or(ArtifactError::Version)?;
    let raw = cipher(key)?
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).map_err(|_| ArtifactError::Nonce)?,
            Aad::from(MAGIC),
            payload,
        )
        .map_err(|_| ArtifactError::Authentication)?;
    let split = raw
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(ArtifactError::MissingContext)?;
    let context: Context = from_slice(&raw[..split]).attach()?;
    let body = &raw[split..][1..];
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

pub async fn run(command: Artifact, ctx: &Inputs) -> Result<()> {
    match command {
        Artifact::InitKey { auth, repo, backup } => {
            keys::initialize(&repo, &backup, &auth.resolve_token()?).await
        }
        Artifact::ImportKey {
            auth,
            backup,
            publish_to,
        } => {
            let token = publish_to
                .as_ref()
                .map(|_| auth.resolve_token())
                .transpose()?;
            keys::import(
                &backup,
                publish_to
                    .as_ref()
                    .zip(token.as_deref().map(String::as_str)),
            )
            .await
        }
        Artifact::CheckKey => keys::selected(ctx, None, false).map(drop),
        Artifact::Seal {
            purpose,
            repo,
            system,
            input,
            output,
        } => {
            let session = &Run::new(ctx, repo, system)?;
            if matches!(purpose, Purpose::Plan | Purpose::Snapshot) {
                return Err(ArtifactError::RestrictedPurpose);
            }
            let bytes = Zeroizing::new(fs::read(input)?);
            write_new(
                &output,
                &seal(session.key()?, &Context::current(session, purpose)?, &bytes)?,
            )
        }
        Artifact::Open {
            purpose,
            repo,
            system,
            input,
            output,
        } => {
            let session = &Run::new(ctx, repo, system)?;
            let mut bytes = Zeroizing::new(fs::read(input)?);
            write_new(
                &output,
                open(
                    session.key()?,
                    Some(&Context::current(session, purpose)?),
                    &mut bytes,
                )?,
            )
        }
        Artifact::Decrypt {
            input,
            backup,
            non_interactive,
            output,
        } => {
            let mut bytes = Zeroizing::new(fs::read(input)?);
            let key = keys::selected(ctx, backup.as_deref(), non_interactive)?;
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
            repository: "owner/ci".parse().unwrap(),
            run: 4.try_into().unwrap(),
            attempt: 2.try_into().unwrap(),
            system: Some(SystemArch::X86_64Linux),
            input: Some("private-revision".into()),
            target: Some("owner/cache".parse().unwrap()),
        }
    }

    #[test]
    fn receipt_view_binds_the_authenticated_input_and_original_bytes() {
        let bytes = include_bytes!("round/receipt.json");
        let origin = Context {
            purpose: Purpose::Receipt,
            run: 7.try_into().unwrap(),
            attempt: 1.try_into().unwrap(),
            input: Some("sample".into()),
            ..context()
        };
        let view = origin.receipt(bytes).unwrap();
        assert_eq!(view.bytes, bytes);
        assert_eq!(view.submission.capture.input, origin.input);
        assert_eq!(view.submission.receipt.origin.run_id, origin.run);
        let changed = Context {
            input: Some("other".into()),
            ..origin
        };
        assert!(matches!(
            changed.receipt(bytes),
            Err(ArtifactError::ReceiptContext)
        ));
        assert!(matches!(
            context().receipt(bytes),
            Err(ArtifactError::ReceiptOrigin)
        ));
    }

    #[test]
    fn external_log_bytes_round_trip_without_utf8_or_redaction() {
        let key = Key::new([6; 32]);
        let bytes = b"\0\xfflog :: unknown\r\n";
        let mut encrypted = seal(&key, &context(), bytes).unwrap();
        assert_eq!(open(&key, Some(&context()), &mut encrypted).unwrap(), bytes);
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
                repository: "another/ci".parse().unwrap(),
                ..context()
            },
            Context {
                target: None,
                ..context()
            },
            Context {
                run: 5.try_into().unwrap(),
                ..context()
            },
            Context {
                system: None,
                ..context()
            },
            Context {
                attempt: 1.try_into().unwrap(),
                ..context()
            },
        ] {
            assert!(open(&key, Some(&wrong), &mut sealed.clone()).is_err());
        }
        let retry = Context {
            attempt: 3.try_into().unwrap(),
            ..context()
        };
        assert_eq!(
            open(&key, Some(&retry), &mut sealed.clone()).unwrap(),
            b"private-data"
        );
    }
}
