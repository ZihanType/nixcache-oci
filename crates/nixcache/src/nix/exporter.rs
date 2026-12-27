use std::{
    collections::HashMap,
    io,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use async_compression::{Level, tokio::write::ZstdEncoder};
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    IndexEntry, NarDigest, NarInfoMeta, OriginMetadata, StoreHash, SystemArch, timestamp,
};
use nixcache_ghcr::{BlobTransfer, OciClient, OciError, ReqwestTransport, TransportError};
use time::UtcDateTime;
use tokio::{
    fs::read_to_string,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
    time::sleep,
};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

use crate::{
    error::{BuilderError, CompressionError, NarInfoParseError, NixExecError, SigningError},
    nix::{
        STORE_PATH_BATCH_SIZE,
        driver::{NixCli, parse_path_info_items_typed},
        filter::NixPathInfoItem,
    },
};

pub(crate) fn transient(error: &OciError) -> bool {
    match error {
        OciError::Transport(
            TransportError::Timeout { .. }
            | TransportError::ConnectionFailed { .. }
            | TransportError::Io(_),
        ) => true,
        OciError::BlobCheckFailed(status)
        | OciError::BlobDownloadFailed(status)
        | OciError::BlobUploadFailed(status)
        | OciError::ManifestFetchFailed(status)
        | OciError::ManifestPushFailed(status)
        | OciError::Transport(TransportError::HttpStatus { status, .. }) => {
            status.is_server_error() || status.as_u16() == 429
        }
        _ => false,
    }
}

/// 导出管道环形缓冲区大小 (256KB)
pub const DUPLEX_BUFFER_SIZE: usize = 256 * 1024;

/// 原生流式单向复制数据并写入压缩编码器。
///
/// 避免使用通用 `tokio::io::copy` 在 Reader 产生 `Poll::Pending` 时频繁触发 flush。
/// 本函数采用 64KB 缓冲区进行流式传输，仅在流完全结束（EOF）后由调用方执行最终的 `shutdown`。
pub async fn copy_nar_stream<R, W>(reader: &mut R, writer: &mut W) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 64 * 1024];
    let mut total_bytes = 0u64;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).await?;
        total_bytes += n as u64;
    }
    Ok(total_bytes)
}

/// 并行导出与上传配置
#[derive(Clone, Debug)]
pub struct ParallelExportConfig {
    /// 最大并发 Worker 数
    pub concurrency: usize,
    /// 签名私钥文件路径
    pub signing_key_file: Option<String>,
    /// 是否在遇到单个产物导出失败时立即中止退出
    pub strict: bool,
    /// 目标平台系统架构
    pub system: SystemArch,
    /// 构建来源元数据
    pub origin: Option<OriginMetadata>,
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

    pub fn default_adaptive() -> Self {
        Self {
            concurrency: Self::default_concurrency(),
            signing_key_file: None,
            strict: false,
            system: SystemArch::detect_current(),
            origin: None,
        }
    }
}

impl Default for ParallelExportConfig {
    fn default() -> Self {
        Self::default_adaptive()
    }
}

/// 单个 Store Path 导出上传完成后的元数据
#[derive(Clone, Debug)]
pub struct ExportedStorePath {
    pub store_hash: StoreHash,
    pub index_entry: IndexEntry,
    /// 从 GHCR 已读回并核实归档绑定的受控清单。
    pub manifest_digest: NarDigest,
    pub file_size: u64,
}

/// 并行导出总览报告
#[derive(Clone, Debug, Default)]
pub struct ParallelExportReport {
    pub successful: Vec<ExportedStorePath>,
    pub failed: Vec<(String, String)>,
    pub total_bytes_uploaded: u64,
    pub elapsed: Duration,
}

/// 高性能无盘流式并行 Export 协调器
pub struct ParallelExporter;

impl ParallelExporter {
    /// 批量预处理、端到端无盘流式并行导出并上传
    pub async fn export_and_upload_paths(
        paths: &[String],
        oci_client: &OciClient<ReqwestTransport>,
        config: &ParallelExportConfig,
    ) -> Result<ParallelExportReport, BuilderError> {
        if paths.is_empty() {
            return Ok(ParallelExportReport::default());
        }

        // 1. 批量签名 (按批次调用，防止超出命令行长度限制)
        if let Some(ref key) = config.signing_key_file {
            Self::batch_sign_paths(paths, key).await?;
        }

        // 2. 批量预查强类型元数据
        let items = Self::batch_fetch_path_infos_typed(paths, 128).await?;

        // 3. 执行流式无盘并发池
        let mut modified_config = config.clone();
        modified_config.signing_key_file = None;
        Self::export_and_upload_paths_with_preinfo(&items, oci_client, &modified_config).await
    }

    /// 消费过滤后的强类型 NixPathInfoItem，端到端无盘流式并行导出并上传
    pub async fn export_and_upload_paths_with_preinfo(
        items: &[NixPathInfoItem],
        oci_client: &OciClient<ReqwestTransport>,
        config: &ParallelExportConfig,
    ) -> Result<ParallelExportReport, BuilderError> {
        if items.is_empty() {
            return Ok(ParallelExportReport::default());
        }

        let start_time = Instant::now();
        info!(
            "Starting parallel export with pre-info for {} items (concurrency: {}, strict: {})",
            items.len(),
            config.concurrency,
            config.strict
        );

        if let Some(ref key) = config.signing_key_file {
            let paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
            Self::batch_sign_paths(&paths, key).await?;
        }

        let concurrency = config.concurrency.max(1);
        let items_stream = stream::iter(items.iter().cloned().map(|item| {
            let oci_client = oci_client.clone();
            let system = config.system;
            let origin = config.origin.clone();

            async move {
                // 只重试当前失败路径，首次失败后分别等待两秒和四秒。
                let mut delays = [2, 4].into_iter();
                let transfer = BlobTransfer::default();
                let res = loop {
                    let result = Self::export_single_item_stream(
                        &item,
                        &oci_client,
                        system,
                        origin.clone(),
                        transfer.clone(),
                    )
                    .await;
                    if let Err(BuilderError::Oci(error)) = &result
                        && transient(error)
                        && let Some(seconds) = delays.next()
                    {
                        warn!("重试 {}，等待 {seconds} 秒", item.path);
                        sleep(Duration::from_secs(seconds)).await;
                        continue;
                    }
                    break result;
                };
                (item.path.clone(), res, transfer.sent())
            }
        }));

        let mut buffered = items_stream.buffer_unordered(concurrency);
        let mut report = ParallelExportReport::default();

        while let Some((path, result, sent)) = buffered.next().await {
            match result {
                Ok(exported) => {
                    info!(
                        "  [OK] Exported & uploaded {} ({} bytes)",
                        exported.index_entry.name, exported.file_size
                    );
                    if sent {
                        report.total_bytes_uploaded += exported.file_size;
                    }
                    report.successful.push(exported);
                }
                Err(e) => {
                    if config.strict {
                        return Err(e);
                    }
                    // 注册表上传地址可能包含临时查询参数，诊断仅保留此前的错误信息。
                    let mut message = e.to_string();
                    if let Some(offset) = message.find('?') {
                        message.truncate(offset);
                    }
                    report.failed.push((path, message));
                }
            }
        }

        report.elapsed = start_time.elapsed();
        info!(
            "Parallel export finished in {:.2?}: {} succeeded, {} failed, {} bytes uploaded",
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
        let bsize = if batch_size == 0 { 128 } else { batch_size };
        info!(
            "Batch querying typed path-info for {} paths (batch size: {})",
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

            let output = cmd.output().await?;
            if !output.status.success() {
                let err_msg = String::from_utf8_lossy(&output.stderr).to_string();
                return Err(NixExecError::ExitFailure {
                    command: "nix path-info".to_string(),
                    status: output.status,
                    stderr: err_msg,
                }
                .into());
            }

            let json_str = String::from_utf8_lossy(&output.stdout);
            let items = parse_path_info_items_typed(&json_str)?;
            all_items.extend(items);
        }

        Ok(all_items)
    }

    /// 执行强类型单个产物端到端无盘流式导出并推送到 OCI Registry
    pub async fn export_single_item_stream(
        item: &NixPathInfoItem,
        oci_client: &OciClient<ReqwestTransport>,
        system: SystemArch,
        origin: Option<OriginMetadata>,
        transfer: BlobTransfer,
    ) -> Result<ExportedStorePath, BuilderError> {
        let store_path = &item.path;
        let file_name = Path::new(store_path)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| NarInfoParseError::InvalidStorePath(store_path.clone()))?;

        if file_name.len() < 32 {
            return Err(NarInfoParseError::InvalidStorePath(format!(
                "Path name too short: {}",
                file_name
            ))
            .into());
        }
        let hash = &file_name[..32];
        let store_hash = StoreHash::parse(hash)?;
        if !file_name[32..].starts_with('-') {
            return Err(NarInfoParseError::InvalidStorePath(store_path.clone()).into());
        }

        // 通过当前 Store 读取已登记路径。直接 dump 宿主文件系统会绕过 NIX_REMOTE。
        let mut dump_proc = Command::new("nix")
            .args(["store", "dump-path", store_path])
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(NixExecError::Process)?;

        let dump_stdout = dump_proc.stdout.take().ok_or_else(|| {
            NixExecError::Execution("Failed to capture nix store dump-path stdout".to_string())
        })?;

        let (reader, writer) = tokio::io::duplex(DUPLEX_BUFFER_SIZE);

        let compress_handle = tokio::spawn(async move {
            // 正常使用 Zstd 的默认压缩级别 3。回环测试用快速模式模拟压缩版本变化。
            let level = Level::Precise(3);
            #[cfg(feature = "test-ghcr")]
            let level = {
                use crate::env::Env;

                if Env::get_bool("NIXCACHE_TEST_FAST_ZSTD") == Some(true) {
                    Level::Precise(-5)
                } else {
                    level
                }
            };
            let mut encoder = ZstdEncoder::with_quality(writer, level);
            let mut reader = dump_stdout;
            let res = copy_nar_stream(&mut reader, &mut encoder).await;
            let shutdown_res = encoder.shutdown().await;
            if let Err(e) = res {
                return Err(CompressionError::Zstd(e));
            }
            if let Err(e) = shutdown_res {
                return Err(CompressionError::Zstd(e));
            }
            Ok(())
        });

        let reader_stream = ReaderStream::new(reader);
        let oci_stream = Box::pin(reader_stream.map_err(TransportError::Io));

        let (nar_digest, nar_size) = oci_client
            .blobs()
            .push_tracked_stream(oci_stream, transfer)
            .await?;

        match compress_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(e) => return Err(BuilderError::Join(e)),
        }

        let dump_status = dump_proc.wait().await.map_err(NixExecError::Process)?;

        if !dump_status.success() {
            return Err(NixExecError::ExitFailure {
                command: format!("nix store dump-path {}", store_path),
                status: dump_status,
                stderr: String::new(),
            }
            .into());
        }

        let nar_digest_obj = NarDigest::parse(nar_digest.as_str())?;
        let deriver_bname = item
            .deriver
            .as_deref()
            .map(|deriver| {
                Path::new(deriver)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
                    .ok_or_else(|| NarInfoParseError::InvalidStorePath(deriver.to_string()))
            })
            .transpose()?;

        // 构造 NarInfo 与 IndexEntry

        let narinfo_meta = NarInfoMeta {
            store_path: store_path.to_string(),
            nar_basename: format!("{}.nar.zst", hash),
            compression: Some("zstd".to_string()),
            file_hash: Some(nar_digest_obj.to_string()),
            file_size: Some(nar_size),
            nar_hash: item.nar_hash.clone(),
            references: item.normalized_references(),
            deriver: deriver_bname,
            signatures: item.signatures.clone(),
            ca: item.ca.clone(),
        };

        let name = Path::new(store_path)
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.split_once('-'))
            .map(|x| x.1.to_string())
            .ok_or_else(|| NarInfoParseError::InvalidStorePath(store_path.clone()))?;

        let index_entry = IndexEntry {
            name,
            system: Some(system),
            narinfo_meta,
            nar_digest: nar_digest_obj,
            // Nix 签名覆盖未压缩大小；不可用更大的压缩文件大小替代它。
            nar_size: item.nar_size,
            added: timestamp::seconds_z(UtcDateTime::now()),
            origin,
        };
        index_entry.validate_structure()?;
        // GHCR 原始 blob 没有可删除的包版本；为每个 NAR 建立受控单层清单。
        let archive = oci_client
            .retention()
            .ensure_nar(&index_entry.nar_digest, nar_size, false)
            .await?;

        Ok(ExportedStorePath {
            store_hash,
            index_entry,
            manifest_digest: NarDigest::parse(&archive.manifest_digest)?,
            file_size: nar_size,
        })
    }

    /// 批量签名并将新生成的签名实时注入到内存中的 NixPathInfoItem 结构中
    pub async fn batch_sign_and_inject_signatures(
        items: &mut [NixPathInfoItem],
        signing_key_file: &str,
    ) -> Result<(), BuilderError> {
        if items.is_empty() {
            return Ok(());
        }

        let paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
        // 1. 调用 nix store sign 执行底层签名
        Self::batch_sign_paths(&paths, signing_key_file).await?;

        // 2. 读取私钥文件校验其存在性
        let _key_content = read_to_string(signing_key_file)
            .await
            .map_err(SigningError::Io)?;

        // 3. 一次性获取签名后的最新 sigs 并直接在内存结构中更新
        let updated_infos = NixCli.get_path_infos_typed(&paths).await?;
        let sig_map: HashMap<String, Vec<String>> = updated_infos
            .into_iter()
            .map(|info| (info.path, info.signatures))
            .collect();

        for item in items.iter_mut() {
            if let Some(sigs) = sig_map.get(&item.path) {
                item.signatures = sigs.clone();
            }
        }

        Ok(())
    }

    /// 分批执行 `nix store sign` 签名
    pub async fn batch_sign_paths(paths: &[String], key_file: &str) -> Result<(), BuilderError> {
        info!("Batch signing {} store paths", paths.len());
        for chunk in paths.chunks(STORE_PATH_BATCH_SIZE) {
            let mut cmd = Command::new("nix");
            cmd.args(["store", "sign", "--key-file", key_file]);
            for p in chunk {
                cmd.arg(p);
            }
            let status = cmd.output().await?.status;
            if !status.success() {
                return Err(NixExecError::Execution("nix store sign failed".to_string()).into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{self},
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use async_compression::tokio::{bufread::ZstdDecoder, write::ZstdEncoder};
    use nixcache_core::{
        IndexEntry, NarDigest, NarInfoMeta, OriginMetadata, StoreHash, SystemArch,
    };
    use nixcache_ghcr::create_tokio_reqwest_client;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

    use super::{
        ExportedStorePath, ParallelExporter, copy_nar_stream, parse_path_info_items_typed,
    };

    #[test]
    fn test_parse_path_info_json_array_and_object() {
        let array_json = r#"[
            {
                "path": "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg",
                "narHash": "sha256:1111",
                "narSize": 1024,
                "references": ["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep"],
                "deriver": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-test.drv",
                "signatures": ["sig1", "sig2"]
            }
        ]"#;

        let items = parse_path_info_items_typed(array_json).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(
            item.path,
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg"
        );
        assert_eq!(item.nar_hash, "sha256:1111");
        assert_eq!(item.nar_size, 1024);
        assert_eq!(
            item.normalized_references(),
            vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep"]
        );
        assert_eq!(
            item.deriver.as_deref(),
            Some("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-test.drv")
        );
        assert_eq!(item.signatures, vec!["sig1", "sig2"]);

        let object_json = r#"{
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test-pkg": {
                "narHash": "sha256:2222",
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
        assert_eq!(item2.nar_hash, "sha256:2222");
        assert_eq!(item2.nar_size, 2048);
    }

    #[test]
    fn test_exported_store_path_structure() {
        let store_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let nar_digest = NarDigest::new_sha256(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let meta = NarInfoMeta {
            store_path: "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-test".to_string(),
            nar_basename: "s66mzxpvicwk07gjbjfw9izjfa797vsw.nar.zst".to_string(),
            compression: Some("zstd".to_string()),
            file_hash: Some(
                "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    .to_string(),
            ),
            file_size: Some(100),
            nar_hash: "sha256:2222".to_string(),
            references: vec![],
            deriver: None,
            signatures: vec![],
            ca: None,
        };

        let index_entry = IndexEntry {
            name: "test".to_string(),
            system: Some(SystemArch::from("x86_64-linux")),
            narinfo_meta: meta,
            nar_digest: nar_digest.clone(),
            nar_size: 200,
            added: "2026-08-29T00:00:00Z".to_string(),
            origin: None,
        };

        let exported = ExportedStorePath {
            store_hash: store_hash.clone(),
            index_entry,
            manifest_digest: NarDigest::new_sha256(&"b".repeat(64)).unwrap(),
            file_size: 100,
        };

        assert_eq!(
            exported.store_hash.as_str(),
            "s66mzxpvicwk07gjbjfw9izjfa797vsw"
        );
        assert_eq!(exported.file_size, 100);
        assert_eq!(exported.index_entry.name, "test");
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
            self.index += 1;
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

        let copied_bytes = copy_nar_stream(&mut pending_reader, &mut encoder)
            .await
            .expect("copy_nar_stream should succeed without error");
        assert_eq!(copied_bytes, original_data.len() as u64);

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
        let oci = create_tokio_reqwest_client(
            &server.address().to_string(),
            "test/repo",
            "",
            true,
            Default::default(),
        )
        .unwrap();
        let config = super::ParallelExportConfig::default();
        let report = ParallelExporter::export_and_upload_paths(&[], &oci, &config)
            .await
            .unwrap();
        assert!(report.successful.is_empty());
        assert!(report.failed.is_empty());
        assert_eq!(report.total_bytes_uploaded, 0);
    }

    // 导出后按原标签回读受控清单。保留真实请求体，避免伪造摘要或在内存中复制 NAR。
    async fn accept_uploads(server: &MockServer) {
        let manifests = Arc::new(Mutex::new(HashMap::new()));
        let saved = manifests.clone();
        Mock::given(method("PUT"))
            .respond_with(move |request: &Request| {
                let path = request.url.path();
                if path.contains("/manifests/") {
                    saved
                        .lock()
                        .unwrap()
                        .insert(path.to_owned(), request.body.clone());
                }
                ResponseTemplate::new(201)
            })
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                match manifests.lock().unwrap().get(request.url.path()) {
                    Some(body) => ResponseTemplate::new(200).set_body_bytes(body.clone()),
                    None => ResponseTemplate::new(404),
                }
            })
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn test_parallel_exporter_real_store_mock_oci() {
        let nix_store_available = tokio::process::Command::new("nix-store")
            .arg("--version")
            .output()
            .await
            .is_ok_and(|o| o.status.success());

        if !nix_store_available {
            return;
        }

        let mut paths = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir("/nix/store").await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if let Some(name) = entry.file_name().to_str()
                    && !name.ends_with(".drv")
                    && !name.ends_with(".lock")
                {
                    paths.push(format!("/nix/store/{}", name));
                    if paths.len() >= 3 {
                        break;
                    }
                }
            }
        }

        if paths.is_empty() {
            return;
        }

        let server = wiremock::MockServer::start().await;
        let host = server.address().to_string();

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/v2/test/repo/nix-cache/blobs/uploads/",
            ))
            .respond_with(wiremock::ResponseTemplate::new(202).insert_header(
                "Location",
                "/v2/test/repo/nix-cache/blobs/uploads/session-mock",
            ))
            .mount(&server)
            .await;

        accept_uploads(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("PATCH"))
            .respond_with(wiremock::ResponseTemplate::new(202).insert_header("Range", "0-1048575"))
            .mount(&server)
            .await;

        let oci =
            create_tokio_reqwest_client(&host, "test/repo", "", true, Default::default()).unwrap();
        let config = super::ParallelExportConfig {
            concurrency: 4,
            signing_key_file: None,
            strict: true,
            system: SystemArch::from("x86_64-linux"),
            origin: Some(OriginMetadata {
                run_id: Some(42),
                job_id: Some("test".to_string()),
                ..Default::default()
            }),
        };

        let report = ParallelExporter::export_and_upload_paths(&paths, &oci, &config)
            .await
            .expect("Parallel export should succeed");

        assert_eq!(report.successful.len(), paths.len());
        assert!(report.failed.is_empty());
        assert!(report.total_bytes_uploaded > 0);
    }

    #[tokio::test]
    async fn test_parallel_exporter_prevents_ghcr_416_regression() {
        let nix_store_available = tokio::process::Command::new("nix-store")
            .arg("--version")
            .output()
            .await
            .is_ok_and(|o| o.status.success());

        if !nix_store_available {
            return;
        }

        let mut paths = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir("/nix/store").await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if let Some(name) = entry.file_name().to_str()
                    && !name.ends_with(".drv")
                    && !name.ends_with(".lock")
                {
                    paths.push(format!("/nix/store/{}", name));
                    if paths.len() >= 2 {
                        break;
                    }
                }
            }
        }

        if paths.is_empty() {
            return;
        }

        let server = wiremock::MockServer::start().await;
        let host = server.address().to_string();

        wiremock::Mock::given(wiremock::matchers::method("HEAD"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/v2/test/repo/nix-cache/blobs/uploads/",
            ))
            .respond_with(wiremock::ResponseTemplate::new(202).insert_header(
                "Location",
                "/v2/test/repo/nix-cache/blobs/uploads/session-mock",
            ))
            .mount(&server)
            .await;

        accept_uploads(&server).await;

        // 模拟 GHCR 对所有 PATCH 请求返回 416
        wiremock::Mock::given(wiremock::matchers::method("PATCH"))
            .respond_with(wiremock::ResponseTemplate::new(416))
            .mount(&server)
            .await;

        let oci =
            create_tokio_reqwest_client(&host, "test/repo", "", true, Default::default()).unwrap();
        let config = super::ParallelExportConfig {
            concurrency: 2,
            signing_key_file: None,
            strict: true,
            system: SystemArch::from("x86_64-linux"),
            origin: Some(OriginMetadata {
                run_id: Some(42),
                job_id: Some("test".to_string()),
                ..Default::default()
            }),
        };

        let report = ParallelExporter::export_and_upload_paths(&paths, &oci, &config)
            .await
            .expect("Parallel export must succeed without failing on GHCR 416");

        assert_eq!(report.successful.len(), paths.len());
        assert!(report.failed.is_empty());
        assert!(report.total_bytes_uploaded > 0);
    }

    #[test]
    fn test_parallel_export_config_adaptive() {
        let config = super::ParallelExportConfig::default_adaptive();
        let cpus = num_cpus::get();
        let expected = match cpus {
            0..=2 => 2,
            3..=4 => 3,
            _ => 4,
        };
        assert_eq!(config.concurrency, expected);
    }

    #[tokio::test]
    async fn test_batch_sign_and_inject_signatures_empty() {
        let mut items = Vec::new();
        let res =
            ParallelExporter::batch_sign_and_inject_signatures(&mut items, "/non/existent/key")
                .await;
        assert!(res.is_ok());
    }
}
