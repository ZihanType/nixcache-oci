//! 公开 CI 只传输密文，认证通过并核对来源后才能向发布任务交付明文。
use error2::prelude::*;
mod batch;
mod destination;
mod gather;
pub(crate) use gather::Sources;
pub(crate) mod lock;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write, stdout},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    result,
    string::FromUtf8Error,
};

use base64::{DecodeError, Engine, engine::general_purpose::STANDARD};
use clap::{Subcommand, ValueEnum};
pub use destination::Destination;
use nixcache_core::{
    BuildRound, Repository, RunAttempt, RunId, SystemArch,
    json::{JsonError, from_slice},
};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use zeroize::Zeroizing;

use crate::{
    inputs::Inputs,
    options::CliError,
    receipt::Submission,
    round::{FrozenReceipt, Record},
};

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ArtifactError {
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Cli { source: CliError },
    #[error2(display("{source}"))]
    Utf8 {
        source: FromUtf8Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Decode { source: JsonError },
    #[error2(display("{source}"))]
    Encode {
        source: serde_json::Error,
        backtrace: Backtrace,
    },
    #[error2(display("目录或文件操作失败（{source}）"))]
    Directory { source: Errno, backtrace: Backtrace },
    #[error2(display("输入和输出目录不能相同或相互包含"))]
    Overlap { backtrace: Backtrace },
    #[error2(display("附件路径无效或已变化"))]
    InvalidPath { backtrace: Backtrace },
    #[error2(display("未找到可解密的 .enc 文件"))]
    EmptyBatch { backtrace: Backtrace },
    #[error2(display("处理 {path:?} 失败（{source}）"))]
    Entry {
        path: PathBuf,
        source: Box<ArtifactError>,
    },
    #[error2(display("批量解密未全部成功"))]
    Batch {
        failures: Vec<ArtifactError>,
        backtrace: Backtrace,
    },
    #[error2(display("缺少 --artifact-key-file"))]
    MissingKey { backtrace: Backtrace },
    #[error2(display("缺少 --run-id"))]
    MissingRun { backtrace: Backtrace },
    #[error2(display("缺少 --run-attempt"))]
    MissingAttempt { backtrace: Backtrace },
    #[error2(display("缺少 --run-repository"))]
    MissingRepository { backtrace: Backtrace },
    #[error2(display("回执缺少平台、输入标识或目标仓库"))]
    MissingReceiptFields { backtrace: Backtrace },
    #[error2(display("无法读取构建回执（{source}）"))]
    ReceiptData { source: JsonError },
    #[error2(display("构建回执与加密上下文不匹配"))]
    ReceiptContext { backtrace: Backtrace },
    #[error2(display("系统随机源不可用"))]
    Random { backtrace: Backtrace },
    #[error2(display("无效的附件密钥"))]
    InvalidKey { backtrace: Backtrace },
    #[error2(display("附件加密失败"))]
    Seal { backtrace: Backtrace },
    #[error2(display("附件来源或用途不匹配"))]
    Origin { backtrace: Backtrace },
    #[error2(display("回执来源尝试、输入或平台不匹配"))]
    ReceiptOrigin { backtrace: Backtrace },
    #[error2(display("计量来源与任务不符"))]
    MetricsOrigin { backtrace: Backtrace },
    #[error2(display("修复来源无效"))]
    RepairSource { backtrace: Backtrace },
    #[error2(display("修复附件来源或用途不匹配"))]
    RepairOrigin { backtrace: Backtrace },
    #[error2(display("轮次或仓库不符"))]
    Round { backtrace: Backtrace },
    #[error2(display("快照附件来源不符"))]
    SnapshotOrigin { backtrace: Backtrace },
    #[error2(display("报告来源或用途不匹配"))]
    ReportOrigin { backtrace: Backtrace },
    #[error2(display("附件已截断"))]
    Truncated { backtrace: Backtrace },
    #[error2(display("未知附件版本"))]
    Version { backtrace: Backtrace },
    #[error2(display("无效附件"))]
    Nonce { backtrace: Backtrace },
    #[error2(display("附件认证失败"))]
    Authentication { backtrace: Backtrace },
    #[error2(display("缺少附件上下文"))]
    MissingContext { backtrace: Backtrace },
    #[error2(display("计划和发布记录只能由统一发布任务生成"))]
    RestrictedPurpose { backtrace: Backtrace },
    #[error2(display("附件密钥编码错误（{source}）"))]
    Encoding {
        source: DecodeError,
        backtrace: Backtrace,
    },
    #[error2(display("附件密钥长度错误"))]
    KeyLength { backtrace: Backtrace },
}

type Result<T> = result::Result<T, ArtifactError>;
type Key = Zeroizing<[u8; 32]>;

const MAGIC: &[u8] = b"nixcache-artifact-v1\0";

#[derive(Subcommand, Debug)]
pub enum Artifact {
    /// 独立密封可读的故障记录，成功后才标记已交付的代理诊断
    Gather(gather::Sources),
    /// 解密单个附件或整个目录。单文件未指定输出时写到标准输出
    Decrypt {
        #[command(flatten)]
        paths: Destination,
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
    Publication,
    Inputs,
    Gc,
    Inventory,
    Diagnostic,
    BuildFailure,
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

fn decode_key(encoded: &[u8]) -> Result<Key> {
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_ascii())
            .context(artifact_error::Encoding2)?,
    );
    let mut key = Key::default();
    if bytes.len() != key.len() {
        return artifact_error::KeyLength2.fail();
    }
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn read_key(path: &Path) -> Result<Key> {
    decode_key(&Zeroizing::new(
        fs::read(path).context(artifact_error::Io2)?,
    ))
    .attach()
}

fn required_key(path: Option<&Path>) -> Result<Key> {
    read_key(path.context(artifact_error::MissingKey2)?).attach()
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
        let key = inputs
            .artifact_key_file
            .as_deref()
            .map(read_key)
            .transpose()
            .attach()?;
        Ok(Self {
            inputs,
            target,
            system,
            key,
        })
    }

    pub fn key(&self) -> Result<&Key> {
        self.key.as_ref().context(artifact_error::MissingKey2)
    }

    pub fn id(&self) -> Result<RunId> {
        self.inputs.run_id.context(artifact_error::MissingRun2)
    }

    pub fn attempt(&self) -> Result<RunAttempt> {
        self.inputs
            .run_attempt
            .context(artifact_error::MissingAttempt2)
    }

    pub(crate) fn repository(&self) -> Result<&Repository> {
        self.inputs
            .run_repository
            .as_ref()
            .context(artifact_error::MissingRepository2)
    }
}

impl Context {
    fn current(session: &Run<'_>, purpose: Purpose) -> Result<Self> {
        let run = session.id().attach()?;
        let attempt = session.attempt().attach()?;
        let repository = session.repository().attach()?.to_owned();
        let system = session.system;
        let input = if matches!(purpose, Purpose::Plan | Purpose::Snapshot) {
            None
        } else {
            session.inputs.input().context(artifact_error::Cli2)?
        };
        let target = session.target.clone();
        if purpose == Purpose::Receipt && (system.is_none() || input.is_none() || target.is_none())
        {
            return artifact_error::MissingReceiptFields2.fail();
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
            Purpose::Receipt => Ok(self.receipt(bytes).attach()?.bytes),
            Purpose::Plan
            | Purpose::Snapshot
            | Purpose::PreparationFailure
            | Purpose::Sample
            | Purpose::Metrics
            | Purpose::Publication
            | Purpose::Observation
            | Purpose::Inputs
            | Purpose::Gc
            | Purpose::Inventory
            | Purpose::BuildFailure
            | Purpose::Diagnostic => Ok(bytes),
        }
    }

    fn receipt<'a>(&self, bytes: &'a [u8]) -> Result<ReceiptView<'a>> {
        if self.purpose != Purpose::Receipt {
            return artifact_error::ReceiptOrigin2.fail();
        }
        let view = ReceiptView::parse(bytes).context(artifact_error::ReceiptData2)?;
        let submission = view.submission();
        let receipt = &submission.receipt;
        if Some(self.attempt) != submission.capture.attempt
            || self.input != submission.capture.input
            || self.system != Some(receipt.system)
            || receipt.origin.run_id != self.run
            || receipt.origin.run_attempt != self.attempt
            || self.target.as_ref() != Some(&receipt.repo)
        {
            return artifact_error::ReceiptContext2.fail();
        }
        Ok(view)
    }
}

#[must_use]
pub(crate) struct ReceiptView<'a> {
    bytes: &'a [u8],
    submission: Submission,
}

impl<'a> ReceiptView<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> result::Result<Self, JsonError> {
        Ok(Self {
            bytes,
            submission: from_slice(bytes).attach()?,
        })
    }

    pub(crate) fn submission(&self) -> &Submission {
        &self.submission
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes
    }

    pub(crate) fn into_parts(self) -> Result<(String, Submission)> {
        Ok((
            String::from_utf8(self.bytes.to_vec()).context(artifact_error::Utf82)?,
            self.submission,
        ))
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| artifact_error::Random2.build())?;
    Ok(bytes)
}

fn cipher(key: &Key) -> Result<LessSafeKey> {
    Ok(LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key.as_ref())
            .map_err(|_| artifact_error::InvalidKey2.build())?,
    ))
}

fn seal(key: &Key, context: &Context, body: &[u8]) -> Result<Vec<u8>> {
    let body = context.checked_bytes(body).attach()?;
    // 上下文包含私有提交标识，和正文一起加密。头部仅含格式与随机 nonce。
    let mut payload = to_vec(context).context(artifact_error::Encode2)?;
    payload.push(b'\n');
    payload.extend_from_slice(body);
    let nonce = random::<12>().attach()?;
    cipher(key)
        .attach()?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MAGIC),
            &mut payload,
        )
        .map_err(|_| artifact_error::Seal2.build())?;
    Ok([MAGIC, &nonce, &payload].concat())
}

fn open<'a>(key: &Key, expected: Option<&Context>, bytes: &'a mut [u8]) -> Result<&'a [u8]> {
    let (context, body) = open_context(key, bytes).attach()?;
    if expected.is_some_and(|e| !e.accepts(&context)) {
        return artifact_error::Origin2.fail();
    }
    context.checked_bytes(body).attach()
}

/// 整轮收尾只接受对应平台的原始认证密文，缺件不能由同名明文或其他尝试替代。
pub(crate) fn open_attempt(
    session: &Run<'_>,
    path: &Path,
    purpose: Purpose,
    attempt: RunAttempt,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    open_for(session, &mut bytes, purpose, attempt, session.system).attach()
}

pub(crate) fn open_for(
    session: &Run<'_>,
    bytes: &mut [u8],
    purpose: Purpose,
    attempt: RunAttempt,
    system: Option<SystemArch>,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut expected = Context::current(session, purpose).attach()?;
    expected.system = system;
    if attempt > expected.attempt {
        return artifact_error::Round2.fail();
    }
    expected.attempt = attempt;
    let (origin, raw) = open_context(session.key().attach()?, bytes).attach()?;
    if origin != expected {
        return artifact_error::Round2.fail();
    }
    Ok(Zeroizing::new(origin.checked_bytes(raw).attach()?.to_vec()))
}

/// 部分回执只允许配合同一构建已完整密封的失败记录。通用诊断和计时不能代替它。
pub(crate) fn confirm_partial(
    session: &Run<'_>,
    system: SystemArch,
    attempt: RunAttempt,
    receipt: &Path,
    diagnostic: &Path,
) -> Result<()> {
    let mut bytes = Zeroizing::new(fs::read(diagnostic).context(artifact_error::Io2)?);
    let (context, body) = open_context(session.key().attach()?, &mut bytes).attach()?;
    if context.purpose != Purpose::BuildFailure
        || body.trim_ascii().is_empty()
        || &context.repository != session.repository().attach()?
        || context.target != session.target
        || context.run != session.id().attach()?
        || context.attempt != attempt
        || context.system != Some(system)
    {
        return artifact_error::Origin2.fail();
    }
    let input = context
        .input
        .as_deref()
        .context(artifact_error::MissingReceiptFields2)?;
    let mut raw = Zeroizing::new(fs::read(receipt).context(artifact_error::Io2)?);
    let (origin, data) = open_context(session.key().attach()?, &mut raw).attach()?;
    if origin.system != Some(system)
        || origin.run != context.run
        || origin.attempt != attempt
        || origin.repository != context.repository
        || origin.input.as_deref() != Some(input)
        || origin.target != context.target
        || origin
            .receipt(data)
            .attach()?
            .submission
            .capture
            .partial
            .is_none()
    {
        return artifact_error::ReceiptOrigin2.fail();
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DiagnosticScope {
    Control,
    Platform(SystemArch),
    BuildFailure(SystemArch),
}

/// 控制命令的附带诊断只绑定运行。构建、代理等有明确平台的诊断不能由它代替。
pub(crate) fn audit_diagnostic(
    session: &Run<'_>,
    bytes: &mut [u8],
    attempt: RunAttempt,
    scope: DiagnosticScope,
) -> Result<()> {
    let (origin, body) = open_context(session.key().attach()?, bytes).attach()?;
    let bound = match scope {
        DiagnosticScope::Control => {
            origin.purpose == Purpose::Diagnostic && origin.system.is_none()
        }
        DiagnosticScope::Platform(system) => {
            origin.system == Some(system)
                && (origin.purpose == Purpose::Diagnostic
                    || origin.purpose == Purpose::BuildFailure
                        && origin.input.as_ref().is_some_and(|i| !i.is_empty()))
        }
        DiagnosticScope::BuildFailure(system) => {
            origin.system == Some(system)
                && origin.purpose == Purpose::BuildFailure
                && origin.input.as_ref().is_some_and(|i| !i.is_empty())
        }
    };
    if !bound
        || origin.repository != *session.repository().attach()?
        || origin.run != session.id().attach()?
        || origin.attempt != attempt
        || attempt > session.attempt().attach()?
        || origin.target != session.target
        || body.trim_ascii().is_empty()
    {
        return artifact_error::Origin2.fail();
    }
    Ok(())
}

pub(crate) fn open_receipt(
    session: &Run<'_>,
    path: &Path,
    system: SystemArch,
    attempt: RunAttempt,
    input: &str,
) -> Result<FrozenReceipt> {
    let mut bytes = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    let (context, body) = open_context(session.key().attach()?, &mut bytes).attach()?;
    if &context.repository != session.repository().attach()?
        || context.run != session.id().attach()?
        || context.attempt != attempt
        || attempt > session.attempt().attach()?
        || context.system != Some(system)
        || context.input.as_deref() != Some(input)
        || context.target != session.target
    {
        return artifact_error::ReceiptOrigin2.fail();
    }
    FrozenReceipt::from_artifact(context.receipt(body).attach()?).attach()
}

// 计量可以覆盖同一次运行的多次尝试。附件名、平台、尝试和目标均须与密文相符。
pub(crate) fn open_metrics<'a>(
    session: &Run<'_>,
    name: &str,
    bytes: &'a mut [u8],
) -> Result<&'a [u8]> {
    let (context, body) = open_context(session.key().attach()?, bytes).attach()?;
    let mut expected = Context::current(session, Purpose::Metrics).attach()?;
    expected.system = context.system;
    let stage = context
        .system
        .as_ref()
        .map_or_else(|| "publish".into(), |s| format!("build-{s}"));
    if expected.target.is_none()
        || !expected.accepts(&context)
        || name != format!("nixcache-upload-{stage}-attempt-{}", context.attempt)
    {
        return artifact_error::MetricsOrigin2.fail();
    }
    Ok(body)
}

// 独立验收不再有原构建的环境变量。输入和参与平台已经在加密正文中固定。
fn snapshot_context(session: &Run<'_>) -> Result<Context> {
    let mut context = Context::current(session, Purpose::Snapshot).attach()?;
    context.system = None;
    context.input = None;
    Ok(context)
}

pub(crate) fn seal_diagnostic(session: &Run<'_>, path: &Path, body: &[u8]) -> Result<()> {
    write_new(
        path,
        &seal(
            session.key().attach()?,
            &Context::current(session, Purpose::Diagnostic).attach()?,
            body,
        )
        .attach()?,
    )
    .attach()
}

/// 只让完整落盘的密文出现在交付路径，不能覆盖另一阶段已交付的诊断。
pub(crate) fn deliver(session: &Run<'_>, output: &Path, body: &[u8]) -> Result<()> {
    deliver_as(session, Purpose::Diagnostic, output, body).attach()
}

pub(crate) fn deliver_as(
    session: &Run<'_>,
    purpose: Purpose,
    output: &Path,
    body: &[u8],
) -> Result<()> {
    use tempfile::tempdir_in;
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempdir_in(dir).context(artifact_error::Io2)?;
    let sealed = tmp.path().join("encrypted");
    let mut origin = Context::current(session, purpose).attach()?;
    // 样本以回执原文字节的摘要关联构建输入，汇总端只持有冻结的回执。
    if purpose == Purpose::Sample {
        origin.input = None;
    }
    write_new(
        &sealed,
        &seal(session.key().attach()?, &origin, body).attach()?,
    )
    .attach()?;
    fs::hard_link(sealed, output).context(artifact_error::Io2)
}

pub(crate) fn deliver_trace(ctx: &Inputs, input: &Path, output: &Path) -> Result<()> {
    let body = match fs::read(input) {
        Ok(bytes) if bytes.is_empty() => return Ok(()),
        Ok(bytes) => Zeroizing::new(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.context(artifact_error::Io2)),
    };
    let session = Run {
        inputs: ctx,
        target: ctx.diagnostic_repo.clone(),
        system: None,
        key: Some(required_key(ctx.diagnostic_key_file.as_deref()).attach()?),
    };
    deliver(&session, output, &body).attach()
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
    let mut expected = snapshot_context(session).attach()?;
    if run == expected.run || expected.target.is_none() {
        return artifact_error::RepairSource2.fail();
    }
    expected.run = run;
    expected.attempt = attempt;
    expected.purpose = purpose;
    let mut bytes = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    let (context, body) = open_context(session.key().attach()?, &mut bytes).attach()?;
    if context != expected {
        return artifact_error::RepairOrigin2.fail();
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) fn seal_round(path: &Path, record: Record<'_>) -> Result<()> {
    let session = record.session();
    let round = record.round().originating_attempt();
    let mut context = snapshot_context(session).attach()?;
    if context.target.is_none() || round > context.attempt {
        return artifact_error::Round2.fail();
    }
    context.purpose = record.purpose();
    context.attempt = round;
    write_new(
        path,
        &seal(session.key().attach()?, &context, record.bytes()).attach()?,
    )
    .attach()
}

pub(crate) fn open_round(
    session: &Run<'_>,
    path: &Path,
    purpose: Purpose,
    round: BuildRound,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    let (context, body) = open_context(session.key().attach()?, &mut bytes).attach()?;
    let mut expected = snapshot_context(session).attach()?;
    expected.purpose = purpose;
    if expected.target.is_none()
        || !expected.accepts(&context)
        || BuildRound::from(context.attempt) != round
    {
        return artifact_error::SnapshotOrigin2.fail();
    }
    Ok(Zeroizing::new(body.to_vec()))
}

pub(crate) struct ReportKey(Key);
impl ReportKey {
    pub(crate) fn local(path: Option<&Path>) -> Result<Self> {
        Ok(Self(required_key(path).attach()?))
    }

    pub(crate) fn read(
        &self,
        mut bytes: Vec<u8>,
        purpose: Purpose,
        repo: &Repository,
        target: &Repository,
        run: RunId,
        attempt: RunAttempt,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let (context, body) = open_context(&self.0, &mut bytes).attach()?;
        if context.purpose != purpose
            || context.run != run
            || context.attempt != attempt
            || &context.repository != repo
            || context.target.as_ref() != Some(target)
            || context.system.is_some()
            || context.input.is_some()
        {
            return artifact_error::ReportOrigin2.fail();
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
                .context(artifact_error::Truncated2)?,
        )
        .context(artifact_error::Truncated2)?;
    let nonce = header
        .strip_prefix(MAGIC)
        .context(artifact_error::Version2)?;
    let raw = cipher(key)
        .attach()?
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).map_err(|_| artifact_error::Nonce2.build())?,
            Aad::from(MAGIC),
            payload,
        )
        .map_err(|_| artifact_error::Authentication2.build())?;
    let split = raw
        .iter()
        .position(|&b| b == b'\n')
        .context(artifact_error::MissingContext2)?;
    let context: Context = from_slice(&raw[..split]).context(artifact_error::Decode2)?;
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
    let file = private_file(path).context(artifact_error::Io2)?;
    write_and_sync(file, bytes, File::sync_all).attach()
}

fn write_and_sync<W: Write>(
    mut file: W,
    bytes: &[u8],
    sync: impl FnOnce(&W) -> io::Result<()>,
) -> Result<()> {
    file.write_all(bytes).context(artifact_error::Io2)?;
    sync(&file).context(artifact_error::Io2)
}

pub fn run(command: Artifact, ctx: &Inputs) -> Result<()> {
    let key_file = ctx.artifact_key_file.as_deref();
    match command {
        Artifact::Gather(sources) => sources.seal(ctx).attach(),
        Artifact::CheckKey => required_key(key_file).attach().map(drop),
        Artifact::Seal {
            purpose,
            repo,
            system,
            input,
            output,
        } => {
            let session = &Run::new(ctx, repo, system).attach()?;
            if matches!(
                purpose,
                Purpose::Plan
                    | Purpose::Snapshot
                    | Purpose::Publication
                    | Purpose::Observation
                    | Purpose::BuildFailure
            ) {
                return artifact_error::RestrictedPurpose2.fail();
            }
            let bytes = Zeroizing::new(fs::read(input).context(artifact_error::Io2)?);
            write_new(
                &output,
                &seal(
                    session.key().attach()?,
                    &Context::current(session, purpose).attach()?,
                    &bytes,
                )
                .attach()?,
            )
            .attach()
        }
        Artifact::Open {
            purpose,
            repo,
            system,
            input,
            output,
        } => {
            let session = &Run::new(ctx, repo, system).attach()?;
            let mut bytes = Zeroizing::new(fs::read(input).context(artifact_error::Io2)?);
            write_new(
                &output,
                open(
                    session.key().attach()?,
                    Some(&Context::current(session, purpose).attach()?),
                    &mut bytes,
                )
                .attach()?,
            )
            .attach()
        }
        Artifact::Decrypt {
            paths: Destination::Directory { input, output },
        } => batch::decrypt(&input, &output, key_file).attach(),
        Artifact::Decrypt {
            paths: Destination::Single { input, output },
        } => {
            let mut bytes = Zeroizing::new(fs::read(input).context(artifact_error::Io2)?);
            let key = required_key(key_file).attach()?;
            let body = open(&key, None, &mut bytes).attach()?;
            if let Some(path) = output {
                write_new(&path, body).attach()
            } else {
                Ok(stdout()
                    .lock()
                    .write_all(body)
                    .context(artifact_error::Io2)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_write_and_sync_failures_keep_distinct_sites() {
        use std::io::ErrorKind;

        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let create = write_new(dir.path(), b"x").unwrap_err();
        let write =
            write_and_sync(&mut [][..], b"x", |_| panic!("写失败不应继续同步")).unwrap_err();
        let sync = write_and_sync(Vec::new(), b"x", |_| Err(ErrorKind::Other.into())).unwrap_err();
        let sites = [create, write, sync].map(|error| {
            assert!(matches!(error, ArtifactError::Io { .. }));
            let trace = error.backtrace().error_message();
            assert!(trace.contains("src/artifact.rs:"));
            trace
        });
        assert_ne!(sites[0], sites[1]);
        assert_ne!(sites[1], sites[2]);
    }

    #[test]
    fn key_file_requires_a_base64_encoded_32_byte_key() {
        let expected = [27; 32];
        let encoded = STANDARD.encode(expected);
        assert!(
            decode_key(format!("{encoded}\n").as_bytes())
                .unwrap()
                .as_ref()
                == expected
        );
        for size in [0, 31, 33] {
            let input = STANDARD.encode(vec![0; size]);
            assert!(matches!(
                decode_key(input.as_bytes()),
                Err(ArtifactError::KeyLength { .. })
            ));
        }
        assert!(matches!(
            decode_key(b"***"),
            Err(ArtifactError::Encoding { .. })
        ));
        assert!(matches!(
            required_key(None),
            Err(ArtifactError::MissingKey { .. })
        ));
    }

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
            Err(ArtifactError::ReceiptContext { .. })
        ));
        assert!(matches!(
            context().receipt(bytes),
            Err(ArtifactError::ReceiptOrigin { .. })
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
