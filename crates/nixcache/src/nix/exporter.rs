use std::{
    collections::HashMap,
    num::{NonZeroU64, NonZeroUsize},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_compression::{Level, tokio::write::ZstdEncoder};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use error2::prelude::*;
use nixcache_core::{
    Compression, IndexEntry, IndexEntryFields, NarDigest, NarInfoFields, NarInfoMeta, NixHash,
    OriginMetadata, PublicKey, StoreHash, SystemArch, Timestamp, diagnostic, error::core_error,
    retention::ManagedArchive, runtime_info, widen,
};
use nixcache_ghcr::{
    BlobTransfer, OciClient, OciError, OciTransport, TokenError, TransportError,
    client::{ArchiveUpload, VerifiedPath},
    roles::Upload,
};
use ring::digest::{Context, Digest, SHA256};
use time::UtcDateTime;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, sink},
    process::Command,
    sync::Mutex,
};
#[cfg(any(test, feature = "test-ghcr"))]
use {
    crate::validation::ExportError,
    futures_util::{StreamExt, stream},
    nixcache_core::runtime_debug,
    std::{path::PathBuf, time::Instant},
};

use crate::{
    diagnostic::render,
    error::{
        BuilderError, CompressionError, NixCommand, builder_error, compression_error,
        nix_exec_error,
    },
    nix::{
        diagnostic::{Cause, Decision, Failures, Stage, Step},
        driver::parse_path_info_items_typed,
        filter::NixPathInfoItem,
        signing::PathSigner,
    },
    registry::Access,
    validation::{archive_error, export_error},
};

fn transient(error: &OciError) -> bool {
    match error {
        OciError::Transport {
            source:
                TransportError::Timeout { .. }
                | TransportError::ConnectionFailed { .. }
                | TransportError::Io { .. },
            ..
        }
        | OciError::Token {
            source:
                TokenError::FlightTimeout { .. }
                | TokenError::FlightConnection { .. }
                | TokenError::FlightIo { .. },
            ..
        } => true,
        OciError::Token {
            source: TokenError::ExchangeFailed { status, .. },
            ..
        }
        | OciError::BlobCheckFailed { status, .. }
        | OciError::BlobDownloadFailed { status, .. }
        | OciError::BlobUploadFailed { status, .. }
        | OciError::ManifestFetchFailed { status, .. }
        | OciError::ManifestPushFailed { status, .. }
        | OciError::Transport {
            source:
                TransportError::HttpStatus { status, .. } | TransportError::RequestStatus { status, .. },
            ..
        } => status.is_server_error() || status.as_u16() == 429,
        _ => false,
    }
}

pub(crate) fn retryable(error: &BuilderError) -> bool {
    matches!(error, BuilderError::Oci { source: oci, .. } if transient(oci))
}

#[derive(Clone, Copy, Eq, PartialEq, serde::Serialize)]
pub(crate) enum ExportPhase {
    #[serde(rename = "background")]
    Background,
    #[serde(rename = "reconcile")]
    Final,
}

// 同一代理会话共享已完整回读的归档身份，锁内不保留压缩正文。
#[derive(Clone, Default)]
pub(crate) struct ArchiveCache(Arc<Mutex<HashMap<CompressionKey, SharedArchive>>>);
type SharedArchive = Arc<Mutex<Option<ManagedArchive>>>;

#[derive(Eq, Hash, PartialEq)]
struct CompressionKey {
    hash: NixHash,
    size: NonZeroU64,
    level: i32,
}

impl CompressionKey {
    fn new(item: &NixPathInfoItem) -> Self {
        // 生产使用 Zstd 默认级别。回环测试允许为同一 NAR 生成另一种压缩结果。
        let level = 3;
        #[cfg(feature = "test-ghcr")]
        let level = {
            use crate::fixtures;
            if fixtures::get().test_fast_zstd {
                1
            } else {
                level
            }
        };
        Self {
            hash: item.nar_hash.canonical(),
            size: item.nar_size,
            level,
        }
    }
}

// 每条路径最多尝试三次。首次立即执行，两次重试分别等待两秒和四秒。
// 后台留最后一次给收尾，发送记录也跨阶段保留，避免把响应丢失误报成免传。
#[derive(Default)]
pub(crate) struct ExportAttempts {
    archives: ArchiveCache,
    used: usize,
    transfer: BlobTransfer,
    // 只属于原路径。PUT 响应丢失或回读中断后，先确认远端正文，不能直接共享。
    pending: Option<ManagedArchive>,
    // 只暴露最近一次尝试的固定阶段，原始错误可能携带上传地址和私有路径。
    stage: Step,
    failures: Option<Arc<Failures>>,
}

impl ExportAttempts {
    pub(crate) fn observed(failures: Arc<Failures>, archives: ArchiveCache) -> Self {
        Self {
            archives,
            failures: Some(failures),
            ..Self::default()
        }
    }

    pub(crate) fn sent(&self) -> bool {
        self.transfer.sent()
    }

    pub(crate) async fn export(
        &mut self,
        phase: ExportPhase,
        item: &NixPathInfoItem,
        client: &Access<Upload>,
        system: SystemArch,
        origin: OriginMetadata,
        signer: &PathSigner,
    ) -> Result<ExportedStorePath, BuilderError> {
        const DELAYS: [u64; 3] = [0, 2, 4];
        let limit = match phase {
            ExportPhase::Background => DELAYS.len().saturating_sub(1),
            ExportPhase::Final => DELAYS.len(),
        };
        while self.used < limit {
            let delay = DELAYS[self.used];
            if delay > 0 {
                client.retry_after(Duration::from_secs(delay)).await;
            }
            self.used = self
                .used
                .checked_add(1)
                .context(export_error::Exhausted2)
                .context(builder_error::Export2)?;
            let observed = self.failures.as_ref().map(|failures| {
                client.observed(failures.observer(
                    Stage::RegistryRead,
                    phase,
                    self.used,
                    &item.path,
                ))
            });
            let result = ParallelExporter::export_single_item_stream(
                item,
                observed.as_ref().unwrap_or(client),
                system,
                origin.clone(),
                self,
                signer,
            )
            .await
            .attach();
            let Err(error) = &result else {
                return result;
            };
            let transient = retryable(error);
            if let Some(failures) = &self.failures {
                let decision = if !transient {
                    Decision::Reject
                } else if self.used < limit {
                    Decision::Retry
                } else if matches!(phase, ExportPhase::Background) {
                    Decision::Defer
                } else {
                    Decision::Exhausted
                };
                failures.record(
                    phase,
                    self.used,
                    decision,
                    Cause::export(self.stage, error),
                    &item.path,
                );
            }
            if self.used == limit || !transient {
                return result;
            }
            diagnostic!("重试导出 attempt={}\n{}", self.used, render(error));
        }
        Err(export_error::Exhausted2
            .build()
            .context(builder_error::Export2))
    }
}

/// 原生流式单向复制数据并写入压缩编码器。
///
/// 避免使用通用 `tokio::io::copy` 在 Reader 产生 `Poll::Pending` 时频繁触发 flush。
/// 本函数采用 64KB 缓冲区进行流式传输，仅在流完全结束（EOF）后由调用方执行最终的 `shutdown`。
async fn copy_nar_stream<R, W>(
    reader: &mut R,
    writer: &mut W,
) -> Result<(u64, Digest), CompressionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 64 << 10];
    let mut digest = Context::new(&SHA256);
    let mut total_bytes = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .context(compression_error::Zstd2)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        total_bytes = total_bytes
            .checked_add(widen(n))
            .context(compression_error::LengthOverflow2)?;
        writer
            .write_all(&buf[..n])
            .await
            .context(compression_error::Zstd2)?;
    }
    Ok((total_bytes, digest.finish()))
}

/// 并行导出与上传配置
#[derive(Clone, Debug)]
pub struct ParallelExportConfig {
    /// 最大并发导出任务数
    pub concurrency: NonZeroUsize,
    /// 签名私钥文件路径
    #[cfg(any(test, feature = "test-ghcr"))]
    signing_key_file: Option<PathBuf>,
    /// 是否在遇到单个产物导出失败时立即中止退出
    pub strict: bool,
    /// 目标平台系统架构
    pub system: SystemArch,
    /// 构建来源元数据
    pub origin: OriginMetadata,
}

impl ParallelExportConfig {
    pub(crate) fn default_concurrency() -> usize {
        // 沿用导出器的 CPU 分档，同时限制 nix store dump-path 和 Zstd 压缩的并发数。
        match num_cpus::get() {
            0..=2 => 2,
            3..=4 => 3,
            _ => 4,
        }
    }

    #[cfg(any(test, feature = "test-ghcr"))]
    pub fn try_new(
        system: SystemArch,
        signing_key_file: Option<PathBuf>,
    ) -> Result<Self, ExportError> {
        if signing_key_file
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return export_error::MissingKey2.fail();
        }
        Ok(Self {
            concurrency: NonZeroUsize::new(Self::default_concurrency())
                .expect("各 CPU 分档均大于零"),
            #[cfg(any(test, feature = "test-ghcr"))]
            signing_key_file,
            strict: false,
            system,
            // 仅隔离测试上传使用合成作业，生产捕获必须从实际执行环境提供来源。
            origin: OriginMetadata {
                run_id: 1.try_into().expect("测试运行编号为正"),
                run_attempt: 1.try_into().expect("首次尝试"),
                job_id: "fixture".parse().expect("测试作业名"),
                runner_id: "fixture".parse().expect("测试执行者"),
            },
        })
    }

    #[cfg(test)]
    pub fn default_adaptive() -> Result<Self, BuilderError> {
        Self::try_new(
            SystemArch::detect_current()
                .context(core_error::Type2)
                .context(builder_error::Core2)?,
            None,
        )
        .context(builder_error::Export2)
    }
}

/// 导出结果的路径、清单和大小只能从同一份已验签的条目取得。
///
/// ```compile_fail
/// use nixcache::nix::exporter::ExportedStorePath;
/// use nixcache_core::IndexEntry;
/// fn replace(result: &mut ExportedStorePath, other: IndexEntry) {
///     result.index_entry = other;
/// }
/// ```
#[must_use]
#[derive(Clone, Debug)]
pub struct ExportedStorePath {
    store_hash: StoreHash,
    index_entry: IndexEntry,
    manifest_digest: NarDigest,
    file_size: NonZeroU64,
}

impl std::ops::Deref for ExportedStorePath {
    type Target = IndexEntry;

    fn deref(&self) -> &Self::Target {
        self.entry()
    }
}
impl From<VerifiedPath> for ExportedStorePath {
    fn from(path: VerifiedPath) -> Self {
        let file_size = path.size();
        let manifest_digest = path.digest().clone();
        let (store_hash, index_entry) = path.into_parts();
        Self {
            store_hash,
            index_entry,
            manifest_digest,
            file_size,
        }
    }
}
impl ExportedStorePath {
    pub(crate) fn preserve_added(&mut self, existing: &Self) {
        self.index_entry.preserve_added(existing.entry());
    }

    pub(crate) fn compressed_size(&self) -> NonZeroU64 {
        self.file_size
    }

    pub(crate) fn verify<T: OciTransport + Clone>(
        client: &OciClient<T>,
        index_entry: IndexEntry,
        key: &PublicKey,
    ) -> Result<Self, BuilderError> {
        let verified = client
            .paths()
            .verify(&index_entry, key)
            .context(builder_error::Oci2)?;
        let store_hash = verified.hash().clone();
        let manifest_digest = verified.digest().clone();
        let file_size = verified.size();
        Ok(Self {
            store_hash,
            index_entry,
            manifest_digest,
            file_size,
        })
    }

    pub fn store_hash(&self) -> &StoreHash {
        &self.store_hash
    }

    pub fn entry(&self) -> &IndexEntry {
        &self.index_entry
    }

    pub fn manifest_digest(&self) -> &NarDigest {
        &self.manifest_digest
    }

    pub fn file_size(&self) -> u64 {
        self.file_size.get()
    }

    pub fn into_entry(self) -> IndexEntry {
        self.index_entry
    }
}

/// 并行导出总览报告。由协调器按实际发送情况统计，调用方不能单独改写汇总。
#[must_use]
#[derive(Debug, Default)]
pub struct ParallelExportReport {
    successful: Vec<ExportedStorePath>,
    failed: Vec<(String, BuilderError)>,
    total_bytes_uploaded: u128,
    elapsed: Duration,
}

impl ParallelExportReport {
    pub fn successful(&self) -> &[ExportedStorePath] {
        &self.successful
    }

    pub fn into_successful(self) -> Vec<ExportedStorePath> {
        self.successful
    }

    pub fn failed(&self) -> &[(String, BuilderError)] {
        &self.failed
    }

    pub fn total_bytes_uploaded(&self) -> u128 {
        self.total_bytes_uploaded
    }

    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
}

/// 高性能无盘流式并行 Export 协调器
pub struct ParallelExporter;

#[must_use]
pub(crate) struct LocalArchive(ArchiveUpload);
impl LocalArchive {
    pub(crate) fn into_upload(self) -> ArchiveUpload {
        self.0
    }
}

#[must_use]
pub(crate) struct LocalPath(IndexEntry);
impl LocalPath {
    pub(crate) fn entry(self) -> IndexEntry {
        self.0
    }
}

impl ParallelExporter {
    /// 批量预处理、端到端无盘流式并行导出并上传
    #[cfg(test)]
    pub(crate) async fn export_and_upload_paths(
        paths: &[String],
        oci_client: &Access<Upload>,
        config: &ParallelExportConfig,
    ) -> Result<ParallelExportReport, BuilderError> {
        if paths.is_empty() {
            return Ok(ParallelExportReport::default());
        }

        let items = Self::batch_fetch_path_infos_typed(paths, super::STORE_PATH_BATCH_SIZE)
            .await
            .attach()?;

        // 只在内存签署已核实的内容，不修改 Store 签名。
        Self::export_and_upload_paths_with_preinfo(&items, oci_client, config)
            .await
            .attach()
    }

    /// 消费过滤后的强类型 NixPathInfoItem，端到端无盘流式并行导出并上传
    #[cfg(any(test, feature = "test-ghcr"))]
    pub(crate) async fn export_and_upload_paths_with_preinfo(
        items: &[NixPathInfoItem],
        oci_client: &Access<Upload>,
        config: &ParallelExportConfig,
    ) -> Result<ParallelExportReport, BuilderError> {
        if items.is_empty() {
            return Ok(ParallelExportReport::default());
        }

        let start_time = Instant::now();
        runtime_info!(
            "开始并行导出，路径数量 {}，并发数 {}",
            items.len(),
            config.concurrency
        );

        let key_file = config.signing_key_file.as_deref().ok_or(
            export_error::MissingKey2
                .build()
                .context(builder_error::Export2),
        )?;
        let signer = PathSigner::load(key_file).await.attach()?;

        let concurrency = config.concurrency.get();
        let archives = ArchiveCache::default();
        let items_stream = stream::iter(items.iter().cloned().map(|item| {
            let archives = archives.clone();
            let signer = &signer;
            let system = config.system;
            let origin = config.origin.clone();

            async move {
                let mut attempts = ExportAttempts {
                    archives,
                    ..Default::default()
                };
                let res = attempts
                    .export(
                        ExportPhase::Final,
                        &item,
                        oci_client,
                        system,
                        origin,
                        signer,
                    )
                    .await
                    .attach();
                (item.path.clone(), res, attempts.sent())
            }
        }));

        let mut buffered = items_stream.buffer_unordered(concurrency);
        let mut report = ParallelExportReport::default();

        while let Some((path, result, sent)) = buffered.next().await {
            match result {
                Ok(exported) => {
                    runtime_debug!("归档导出完成，大小 {} 字节", exported.file_size);
                    if sent {
                        report.total_bytes_uploaded = report
                            .total_bytes_uploaded
                            .checked_add(u128::from(exported.file_size()))
                            .context(export_error::UploadedBytesOverflow2)
                            .context(builder_error::Export2)?;
                    }
                    report.successful.push(exported);
                }
                Err(e) => {
                    if config.strict {
                        return Err(e);
                    }
                    report.failed.push((path.to_string(), e));
                }
            }
        }

        report.elapsed = start_time.elapsed();
        runtime_info!(
            "并行导出耗时 {:.2?}，成功 {}，失败 {}，上传 {} 字节",
            report.elapsed,
            report.successful.len(),
            report.failed.len(),
            report.total_bytes_uploaded
        );
        Ok(report)
    }

    /// 批量查询强类型 NixPathInfoItem 元数据
    pub async fn batch_fetch_path_infos_typed(
        paths: &[String],
        batch_size: usize,
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let bsize = NonZeroUsize::new(batch_size)
            .context(export_error::BatchSize2)
            .context(builder_error::Export2)?
            .get();
        runtime_info!(
            "批量查询路径信息，共 {} 条，每批最多 {} 条",
            paths.len(),
            bsize
        );
        let mut all_items = Vec::with_capacity(paths.len());

        for chunk in paths.chunks(bsize) {
            let mut cmd = Command::new("nix");
            cmd.args(["path-info", "--json"]);
            for p in chunk {
                cmd.arg(p);
            }

            let output = cmd.output().await.context(builder_error::Io2)?;
            if !output.status.success() {
                let err_msg = output.stderr;
                return Err(nix_exec_error::ExitFailure2 {
                    command: NixCommand::PathInfo,
                    status: output.status,
                    stderr: err_msg,
                }
                .build()
                .context(builder_error::Nix2));
            }

            let json_str = String::from_utf8_lossy(&output.stdout);
            let items = parse_path_info_items_typed(&json_str).attach()?;
            all_items.extend(items);
        }

        Ok(all_items)
    }

    // 先读取 Store 的真实导出，所有新路径都校验原始字节。进程退出失败时不得创建上传会话。
    async fn dump(
        item: &NixPathInfoItem,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), BuilderError> {
        let mut child = Command::new("nix")
            .args(["store", "dump-path", &item.path])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context(nix_exec_error::Process2)
            .context(builder_error::Nix2)?;
        let mut reader = child
            .stdout
            .take()
            .context(nix_exec_error::MissingDumpStdout2)
            .context(builder_error::Nix2)?;
        // 同时排空两条管道。复制失败时丢弃等待任务，由 kill_on_drop 回收进程。
        #[expect(
            clippy::disallowed_methods,
            reason = "Tokio 宏内部只提取已核实的成功值，两条管道的失败由 try_join 传播"
        )]
        let ((size, digest), output) = tokio::try_join!(
            async {
                copy_nar_stream(&mut reader, writer)
                    .await
                    .context(builder_error::Compression2)
            },
            async {
                child
                    .wait_with_output()
                    .await
                    .context(nix_exec_error::Process2)
                    .context(builder_error::Nix2)
            }
        )?;
        if !output.status.success() {
            return Err(nix_exec_error::ExitFailure2 {
                command: NixCommand::DumpPath,
                status: output.status,
                stderr: output.stderr,
            }
            .build()
            .context(builder_error::Nix2));
        }
        let hash = NixHash::try_from(format!("sha256-{}", STANDARD.encode(digest)))
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        if size != item.nar_size.get() || hash.nix32() != item.nar_hash.nix32() {
            return Err(archive_error::NarMismatch2 {
                expected_size: item.nar_size.get(),
                expected_hash: Box::new(item.nar_hash.clone()),
                actual_size: size,
                actual_hash: Box::new(hash),
            }
            .build()
            .context(builder_error::Archive2));
        }
        Ok(())
    }

    async fn compress(item: &NixPathInfoItem, level: i32) -> Result<LocalArchive, BuilderError> {
        #[cfg(feature = "test-ghcr")]
        {
            use crate::fixtures;
            fixtures::record_compression(item.nar_hash.nix32(), item.nar_size.get());
        }
        // 原上传层已有一份完整压缩缓冲。直接交付该缓冲，避免再次收集或复制。
        let mut encoder = ZstdEncoder::with_quality(Vec::new(), Level::Precise(level));
        Self::dump(item, &mut encoder).await.attach()?;
        encoder
            .shutdown()
            .await
            .context(compression_error::Zstd2)
            .context(builder_error::Compression2)?;
        Ok(LocalArchive(ArchiveUpload::new(Bytes::from(
            encoder.into_inner(),
        ))))
    }

    fn entry(
        item: &NixPathInfoItem,
        system: SystemArch,
        origin: OriginMetadata,
        archive: &ManagedArchive,
    ) -> Result<IndexEntry, BuilderError> {
        let store_path = &item.path;
        let store_hash = store_path.hash();
        let nar_digest_obj = archive.nar_digest.clone();
        let file_size = archive.compressed_size;
        let narinfo_meta = NarInfoMeta::from(NarInfoFields {
            store_path: store_path.clone(),
            nar_basename: format!("{store_hash}.nar.zst")
                .parse()
                .context(core_error::Type2)
                .context(builder_error::Core2)?,
            compression: Some(Compression::Zstd),
            file_hash: Some(
                nar_digest_obj
                    .as_str()
                    .parse()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
            ),
            file_size: Some(file_size),
            nar_hash: item.nar_hash.clone(),
            references: item.normalized_references(),
            deriver: item.deriver.as_ref().map(|path| path.basename()),
            signatures: item.signatures.clone(),
            ca: item.ca.clone(),
        });
        let name = store_path.name().to_string();
        IndexEntry::try_from(IndexEntryFields {
            manifest: None,
            name,
            system: Some(system),
            narinfo_meta,
            nar_digest: nar_digest_obj,
            // Nix 签名覆盖未压缩大小；不可用更大的压缩文件大小替代它。
            nar_size: item.nar_size,
            added: Timestamp::seconds(UtcDateTime::now())
                .context(core_error::Type2)
                .context(builder_error::Core2)?,
            origin: Some(origin),
        })
        .context(builder_error::Core2)
    }

    async fn export_single_item_stream(
        item: &NixPathInfoItem,
        oci_client: &Access<Upload>,
        system: SystemArch,
        origin: OriginMetadata,
        attempts: &mut ExportAttempts,
        signer: &PathSigner,
    ) -> Result<ExportedStorePath, BuilderError> {
        let key = CompressionKey::new(item);
        let level = key.level;
        let slot = attempts
            .archives
            .0
            .lock()
            .await
            .entry(key)
            .or_default()
            .clone();
        let mut shared = slot.lock().await;
        attempts.stage = Step::Export;
        let mut reused = None;
        if let Some(archive) = shared.as_ref().or(attempts.pending.as_ref()).cloned() {
            Self::dump(item, &mut sink()).await.attach()?;
            let entry = Self::entry(item, system, origin.clone(), &archive).attach()?;
            attempts.stage = Step::Verify;
            match oci_client.verify_local(LocalPath(entry)).await.attach() {
                Ok(body) => {
                    *shared = Some(archive);
                    reused = Some(body);
                }
                Err(BuilderError::Oci {
                    source: OciError::BlobNotFound { .. },
                    ..
                }) => {
                    *shared = None;
                    attempts.pending = None;
                }
                Err(error) => return Err(error),
            }
        }
        let body = if let Some(entry) = reused {
            entry
        } else {
            attempts.stage = Step::Export;
            let bytes = Self::compress(item, level).await.attach()?;
            let digest = NarDigest::parse(bytes.0.digest().as_str())
                .context(core_error::Type2)
                .context(builder_error::Core2)?;
            let archive =
                ManagedArchive::try_new(digest, bytes.0.size()).context(builder_error::Core2)?;
            attempts.pending = Some(archive.clone());
            attempts.stage = Step::Upload;
            let uploaded = oci_client
                .upload(bytes, attempts.transfer.clone())
                .await
                .context(builder_error::Oci2)?;
            if uploaded.as_str() != archive.nar_digest.as_str() {
                return Err(archive_error::ContentConflict2
                    .build()
                    .context(builder_error::Archive2));
            }
            let entry = Self::entry(item, system, origin, &archive).attach()?;
            attempts.stage = Step::Verify;
            let body = oci_client.verify_local(LocalPath(entry)).await.attach()?;
            *shared = Some(archive);
            body
        };
        // 受控清单按路径独立发布，首条路径清单失败不影响已核实的共享正文。
        attempts.pending = None;
        drop(shared);
        attempts.stage = Step::Manifest;
        let index_entry = body
            .publish_path(signer)
            .await
            .context(builder_error::Oci2)?;
        ExportedStorePath::verify(oci_client, index_entry, signer.public_key()).attach()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{self},
        path::PathBuf,
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use async_compression::tokio::{bufread::ZstdDecoder, write::ZstdEncoder};
    use nixcache_core::{OriginMetadata, SystemArch, widen};
    use nixcache_ghcr::RegistryCredentials;
    use tempfile::tempdir;
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf},
        process::Command,
    };
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

    use super::{
        ParallelExportConfig, ParallelExporter, PathSigner, copy_nar_stream,
        parse_path_info_items_typed,
    };
    use crate::{command::test_upload, receipt::content, registry::Access};

    #[test]
    fn test_parse_path_info_json_array_and_object() {
        let array_json = r#"[
            {
                "path": "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg",
                "narHash": "sha256:0111111111111111111111111111111111111111111111111111",
                "narSize": 1024,
                "references": ["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep"],
                "deriver": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-test.drv",
                "signatures": ["one:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==", "two:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="]
            }
        ]"#;

        let items = parse_path_info_items_typed(array_json).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(
            item.path,
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg"
        );
        assert_eq!(
            item.nar_hash,
            "sha256:0111111111111111111111111111111111111111111111111111"
        );
        assert_eq!(item.nar_size.get(), 1024);
        assert_eq!(
            item.normalized_references(),
            vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep"]
        );
        assert_eq!(
            item.deriver.as_deref(),
            Some("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-test.drv")
        );
        assert_eq!(
            item.signatures,
            vec![
                "one:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
                "two:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
            ]
        );

        let object_json = r#"{
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg": {
                "narHash": "sha256:0222222222222222222222222222222222222222222222222222",
                "narSize": 2048,
                "references": []
            }
        }"#;

        let items2 = parse_path_info_items_typed(object_json).unwrap();
        assert_eq!(items2.len(), 1);
        let item2 = &items2[0];
        assert_eq!(
            item2.path,
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg"
        );
        assert_eq!(
            item2.nar_hash,
            "sha256:0222222222222222222222222222222222222222222222222222"
        );
        assert_eq!(item2.nar_size.get(), 2048);
    }

    #[test]
    fn export_config_rejects_an_explicit_empty_key() {
        assert!(
            ParallelExportConfig::try_new(SystemArch::X86_64Linux, Some(PathBuf::new())).is_err()
        );
    }

    struct IntermittentPendingReader {
        chunks: Vec<Vec<u8>>,
        index: usize,
        yielded_pending: bool,
    }

    impl AsyncRead for IntermittentPendingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.index >= self.chunks.len() {
                return Poll::Ready(Ok(()));
            }

            if !self.yielded_pending {
                self.yielded_pending = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }

            self.yielded_pending = false;
            let chunk = &self.chunks[self.index];
            buf.put_slice(chunk);
            self.index = self.index.checked_add(1).unwrap();
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_copy_nar_stream_zstd() {
        let mut original_data = Vec::new();
        let mut chunks = Vec::new();
        for i in 0..10 {
            let chunk =
                format!("Chunk data payload section {} - {}\n", i, "X".repeat(1024)).into_bytes();
            original_data.extend_from_slice(&chunk);
            chunks.push(chunk);
        }

        let mut pending_reader = IntermittentPendingReader {
            chunks,
            index: 0,
            yielded_pending: false,
        };

        let compressed_buf = Vec::new();
        let mut encoder =
            ZstdEncoder::with_quality(compressed_buf, async_compression::Level::Precise(3));

        let (copied_bytes, _) = copy_nar_stream(&mut pending_reader, &mut encoder)
            .await
            .expect("copy_nar_stream should succeed without error");
        assert_eq!(copied_bytes, widen(original_data.len()));

        encoder
            .shutdown()
            .await
            .expect("Encoder shutdown should succeed");

        let compressed = encoder.into_inner();
        assert!(!compressed.is_empty());

        let mut decoder = ZstdDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder
            .read_to_end(&mut decompressed)
            .await
            .expect("Decompression should succeed");
        assert_eq!(decompressed, original_data);
    }

    #[tokio::test]
    async fn test_parallel_exporter_empty_paths() {
        let server = wiremock::MockServer::start().await;
        let oci = Access::open(
            test_upload(),
            &server.address().to_string(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::anonymous(),
            Default::default(),
        )
        .unwrap();
        let config = super::ParallelExportConfig::default_adaptive().unwrap();
        let report = ParallelExporter::export_and_upload_paths(&[], &oci, &config)
            .await
            .unwrap();
        assert!(report.successful.is_empty());
        assert!(report.failed.is_empty());
        assert_eq!(report.total_bytes_uploaded, 0);
    }

    // 导出后按摘要回读正文、按标签回读清单。保留实际请求体，不伪造签名或摘要。
    async fn accept_uploads(server: &MockServer) {
        let bodies = Arc::new(Mutex::new(HashMap::new()));
        let saved = bodies.clone();
        Mock::given(method("PUT"))
            .respond_with(move |request: &Request| {
                let path = request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "digest")
                    .map(|(_, digest)| format!("/v2/test/repo/nix-cache/blobs/{digest}"))
                    .unwrap_or_else(|| request.url.path().into());
                saved.lock().unwrap().insert(path, request.body.clone());
                ResponseTemplate::new(201)
            })
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                match bodies.lock().unwrap().get(request.url.path()) {
                    Some(body) => ResponseTemplate::new(200).set_body_bytes(body.clone()),
                    None => ResponseTemplate::new(404),
                }
            })
            .mount(server)
            .await;
    }

    async fn check_signed_exports(patch_status: u16, concurrency: usize) {
        if !Command::new("nix-store")
            .arg("--version")
            .output()
            .await
            .is_ok_and(|o| o.status.success())
        {
            return;
        }
        // 只导出测试生成的小样本，在内存中附上测试签名，宿主已有路径和信任配置保持不变。
        let dir = tempdir().unwrap();
        let key = dir.path().join("secret");
        let status = Command::new("nix-store")
            .args(["--generate-binary-cache-key", "fixture-1"])
            .arg(&key)
            .arg(dir.path().join("public"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let signer = PathSigner::load(&key).await.unwrap();
        let mut paths = Vec::new();
        for i in 0..3 {
            let output = Command::new("nix")
                .args(["eval", "--offline", "--impure", "--raw", "--expr"])
                .arg(format!(
                    r#"builtins.toFile "nixcache-sample-{i}" "sample {i}""#
                ))
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            paths.push(String::from_utf8(output.stdout).unwrap());
        }
        let mut items = ParallelExporter::batch_fetch_path_infos_typed(&paths, paths.len())
            .await
            .unwrap();
        for item in &mut items {
            item.set_signatures(vec![signer.sign(&content(item))]);
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(202).insert_header(
                "Location",
                "/v2/test/repo/nix-cache/blobs/uploads/session-mock",
            ))
            .mount(&server)
            .await;
        accept_uploads(&server).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(patch_status))
            .mount(&server)
            .await;
        let oci = Access::open(
            test_upload(),
            &server.address().to_string(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::anonymous(),
            Default::default(),
        )
        .unwrap();
        let config = ParallelExportConfig {
            concurrency: concurrency.try_into().unwrap(),
            signing_key_file: Some(key.clone()),
            strict: true,
            system: SystemArch::X86_64Linux,
            origin: OriginMetadata {
                run_id: 42.try_into().unwrap(),
                run_attempt: 1.try_into().unwrap(),
                job_id: "test".parse().unwrap(),
                runner_id: "runner".parse().unwrap(),
            },
        };
        let report = ParallelExporter::export_and_upload_paths_with_preinfo(&items, &oci, &config)
            .await
            .unwrap();
        assert_eq!(report.successful.len(), paths.len());
        assert!(report.failed.is_empty());
        assert!(report.total_bytes_uploaded() > 0);
        for exported in report.successful() {
            let entry = exported.entry();
            assert_eq!(entry.store_hash(), exported.store_hash());
            assert_eq!(entry.narinfo_meta.file_size, Some(exported.file_size));
            assert_eq!(
                entry.manifest.as_ref().map(|p| &p.digest),
                Some(exported.manifest_digest())
            );
        }
    }

    #[tokio::test]
    async fn test_parallel_exporter_real_store_mock_oci() {
        check_signed_exports(202, 4).await;
    }

    #[tokio::test]
    async fn test_parallel_exporter_prevents_ghcr_416_regression() {
        // 即使 GHCR 拒绝 PATCH，完整 PUT 也应成功。
        check_signed_exports(416, 2).await;
    }

    #[test]
    fn test_parallel_export_config_adaptive() {
        let config = super::ParallelExportConfig::default_adaptive().unwrap();
        let cpus = num_cpus::get();
        let expected = match cpus {
            0..=2 => 2,
            3..=4 => 3,
            _ => 4,
        };
        assert_eq!(config.concurrency.get(), expected);
    }
}
