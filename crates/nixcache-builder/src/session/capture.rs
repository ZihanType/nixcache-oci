use std::{collections::HashMap, path::Path, time::Duration};

use chrono::{SecondsFormat, Utc};
use nixcache_core::{BuildReceipt, BuildStats, IndexEntry, OriginMetadata, StoreHash, SystemArch};
use nixcache_oci::{RegistryCredentials, RegistryKind, UploadConfig};
use nixcache_oci_backend::create_tokio_reqwest_client;
use nixcache_utils::Env;
use tokio::fs;
use tracing::info;

use crate::{
    error::BuilderError,
    nix::{
        self, CaptureMode, ClosureEngine, TargetResolver,
        exporter::{ParallelExportConfig, ParallelExporter},
        filter::{ArtifactClassification, NixArtifactFilter, NixArtifactFilterContext},
        official,
    },
    receipt::{self, Capture, Submission},
    retention::invalid,
    session::init::StoreSnapshotLoader,
    summary::write_session_capture_summary,
    verification::from_build,
    worker,
};

#[derive(Debug, Clone)]
pub struct SessionCaptureOptions<'a> {
    pub build_json: Option<&'a Path>,
    pub probe: Option<&'a str>,
    pub repo: &'a str,
    pub registry: &'a str,
    pub run_id: u64,
    pub job_id: &'a str,
    pub system_opt: Option<&'a str>,
    pub signing_key_file: Option<&'a str>,
    pub credentials: RegistryCredentials,
    pub baseline_tag: &'a str,
    pub output_receipt_path: Option<&'a Path>,
    pub proxy_url: Option<&'a str>,
    pub snapshot_before: Option<&'a Path>,
    pub export_concurrency: usize,
    pub check_official_cache: bool,
    pub explicit_paths: &'a [String],
    pub out_link_pattern: Option<&'a str>,
    pub targets_expr: Option<&'a str>,
    pub capture_mode: CaptureMode,
    pub strict_closure: bool,
    pub workspace_root: &'a Path,
}

/// Session Capture: 并发目标解析 -> 内存快照差集闭包计算 -> 先验过滤 -> 内存签名注入 -> 无盘流式上传 -> CAS 提交
pub async fn run_session_capture(opts: &SessionCaptureOptions<'_>) -> Result<(), BuilderError> {
    let system = match opts.system_opt {
        Some(s) if !s.trim().is_empty() => SystemArch::from(s.trim()),
        _ => {
            let detected = SystemArch::detect_current();
            if detected.is_known() {
                detected
            } else {
                SystemArch::from(nix::get_system().await?.as_str())
            }
        }
    };

    info!(
        "Capturing session for Job: {} | Run ID: {} | System: {} | Repo: {}/{} | Mode: {:?}",
        opts.job_id, opts.run_id, system, opts.registry, opts.repo, opts.capture_mode
    );

    let receipt_path = opts
        .output_receipt_path
        .unwrap_or_else(|| Path::new("receipt.json"));
    if receipt_path.try_exists()? {
        fs::remove_file(receipt_path).await?;
    }
    let own_pub_key = receipt::trust(opts.signing_key_file).await?;
    let mut capture = Capture {
        input: Env::get("NIXCACHE_INPUT_ID"),
        attempt: receipt::attempt()?,
        probe: opts.probe.map(str::to_owned),
        ..Default::default()
    };
    let closure_res = if let Some(file) = opts.build_json {
        from_build(file, opts.capture_mode, &mut capture).await?
    } else {
        let roots = TargetResolver::resolve_target_roots(
            opts.explicit_paths,
            opts.targets_expr,
            Some(opts.out_link_pattern.unwrap_or("./result*")),
            opts.workspace_root,
        )
        .await?;
        // 验收依赖整张运行时图。快照中的既有依赖同样要核对生产索引和签名。
        let runtime = opts.capture_mode == CaptureMode::RuntimeClosure && !roots.is_empty();
        let snapshot = if !runtime && let Some(file) = opts.snapshot_before {
            Some(StoreSnapshotLoader::load_snapshot_set(file).await?)
        } else {
            None
        };
        let closure = ClosureEngine::compute_candidate_closure(
            &roots,
            snapshot.as_ref(),
            opts.capture_mode,
            opts.strict_closure,
        )
        .await?;
        if runtime {
            capture.roots = roots;
            capture.runtime = closure.items.iter().map(|i| i.path.clone()).collect();
        }
        closure
    };
    capture.paths = closure_res.items;
    info!(
        "Closure calculation: {} candidate item(s) to evaluate, {} active GC root(s)",
        capture.paths.len(),
        closure_res.active_gc_roots.len()
    );

    let oci = create_tokio_reqwest_client(
        opts.registry,
        opts.repo,
        opts.credentials.clone(),
        true,
        Default::default(),
    )?;

    // 4. 获取远端已缓存 StoreHash 集合 (基线 tag 默认 cache-index)
    let baseline = worker::fetch_baseline(&oci, &system, opts.baseline_tag).await?;
    let all_known_hashes = baseline.keys().cloned().collect();
    for item in &capture.paths {
        if let Some(hash) = item.store_hash()
            && let Some(entry) = baseline.get(&hash)
        {
            receipt::check_entry(
                entry,
                &receipt::content(item)?,
                own_pub_key.as_deref(),
                system,
            )?;
        }
    }
    drop(baseline);

    // 5. 复用捕获时的本地元数据，只查询缺少官方签名的第三方候选。

    let filter_ctx = NixArtifactFilterContext {
        own_public_key: own_pub_key.as_deref(),
        remote_cached_hashes: &all_known_hashes,
        trusted_upstream_prefixes: &["cache.nixos.org-1".to_string()],
    };

    // 先核对生产索引，再将官方签名留在回执中。后续本地签名只修改待上传副本。
    let checks = official::check(
        &mut capture.paths,
        &filter_ctx,
        capture.probe.as_deref(),
        opts.check_official_cache,
    )
    .await?;
    let mut decision_report =
        NixArtifactFilter::classify_and_filter(capture.paths.clone(), &filter_ctx);

    info!(
        "Pre-filtering result: {} to upload, {} substituted (upstream), {} already-cached, {} ignored",
        decision_report.to_export.len(),
        decision_report.substituted_count,
        decision_report.already_cached_count,
        decision_report.ignored_count
    );

    // 6. 内存级确定性签名注入
    if let Some(key_file) = opts.signing_key_file
        && !decision_report.to_export.is_empty()
    {
        info!(
            "Signing and injecting signatures for {} export items",
            decision_report.to_export.len()
        );
        ParallelExporter::batch_sign_and_inject_signatures(
            &mut decision_report.to_export,
            key_file,
        )
        .await?;
    }

    // 7. 自适应并发无盘流式上传
    let mut new_entries: HashMap<StoreHash, IndexEntry> = HashMap::new();
    let mut uploaded_count = 0;
    let mut total_bytes_uploaded = 0u64;
    let mut upload_complete = true;
    let origin = Some(OriginMetadata {
        run_id: Some(opts.run_id),
        job_id: Some(opts.job_id.to_string()),
    });

    if !decision_report.to_export.is_empty() {
        info!(
            "Capturing {} path(s) via ParallelExporter (Diskless, concurrency: {})",
            decision_report.to_export.len(),
            opts.export_concurrency
        );

        let export_config = ParallelExportConfig {
            concurrency: opts.export_concurrency,
            signing_key_file: None, // 前序已在内存中完成签名注入
            strict: false,
            upload_config: UploadConfig::default(),
            system,
            origin: origin.clone(),
        };

        // GHCR 在首份清单写入时创建包。并发创建同一个新包可能返回 403，
        // 先完成首个归档再并行上传其余路径，真实权限错误仍直接失败。
        let first = usize::from(oci.kind() == RegistryKind::Ghcr && all_known_hashes.is_empty());
        let (initial, remaining) = decision_report.to_export.split_at(first);
        for batch in [initial, remaining].into_iter().filter(|b| !b.is_empty()) {
            let report =
                ParallelExporter::export_and_upload_paths_with_preinfo(batch, &oci, &export_config)
                    .await?;
            for exported in report.successful {
                new_entries.insert(exported.store_hash, exported.index_entry);
                uploaded_count += 1;
                total_bytes_uploaded += exported.file_size;
            }
            if !report.failed.is_empty() {
                upload_complete = false;
                for (path, err) in &report.failed {
                    eprintln!("Failed to export & upload {}: {}", path, err);
                }
                break;
            }
        }
    }

    // 8. 本地 Proxy 热注册 (Tier 0)
    if !new_entries.is_empty() {
        let purl = opts.proxy_url.unwrap_or("http://127.0.0.1:37515");
        let register_endpoint = format!("{}/_session/register", purl.trim_end_matches('/'));
        if let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .connect_timeout(Duration::from_millis(200))
            .build()
            && let Ok(resp) = client
                .post(&register_endpoint)
                .json(&new_entries)
                .send()
                .await
            && resp.status().is_success()
        {
            info!(
                "Hot-registered {} entries to proxy at {}",
                new_entries.len(),
                register_endpoint
            );
        }
    }

    let candidate_count = decision_report.to_export.len()
        + decision_report.substituted_count
        + decision_report.already_cached_count
        + decision_report.ignored_count;

    // 9. 强制输出 BuildReceipt
    let stats = BuildStats {
        discovered_outputs: candidate_count,
        built_paths: decision_report.to_export.len(),
        uploaded_blobs: uploaded_count,
        total_bytes_uploaded,
        substituted_paths: decision_report.substituted_count,
    };

    let mut observed_paths: Vec<_> = decision_report
        .decisions
        .values()
        .filter_map(|decision| match decision {
            ArtifactClassification::AlreadyCached { store_hash } => Some(store_hash.clone()),
            _ => None,
        })
        .chain(new_entries.keys().cloned())
        .collect();
    observed_paths.sort_unstable();
    observed_paths.dedup();
    let mut receipt = BuildReceipt::new(
        system,
        opts.repo.to_string(),
        Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        own_pub_key,
        new_entries,
        closure_res.active_gc_roots,
        stats,
        origin,
    )?;
    receipt.observed_paths = Some(observed_paths);
    receipt.upload_complete = Some(upload_complete);

    if let Some(parent) = receipt_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).await?;
    }

    let submission = Submission { receipt, capture };
    if upload_complete {
        submission.validate(submission.receipt.public_key.as_deref())?;
    }
    let receipt_json = serde_json::to_string(&submission)?;
    fs::write(receipt_path, receipt_json).await?;
    info!("Build receipt written to {:?}", receipt_path);

    if !upload_complete {
        return Err(invalid("incomplete upload; do not promote this receipt"));
    }
    write_session_capture_summary(
        opts.job_id,
        system.as_str(),
        candidate_count,
        uploaded_count,
        checks,
    )
    .await;

    Ok(())
}
