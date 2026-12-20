use std::{collections::HashMap, path::Path};

use nixcache_core::{
    BuildReceipt, BuildStats, IndexEntry, IndexValidationLimits, OriginMetadata, StoreHash,
    SystemArch, timestamp::seconds_z,
};
use nixcache_ghcr::{RegistryCredentials, create_tokio_reqwest_client};
use serde_json::to_string;
use time::UtcDateTime;
use tokio::fs::{create_dir_all, remove_file, write};
use tracing::info;

use crate::{
    env::Env,
    error::BuilderError,
    nix::{
        CaptureMode, NixCli,
        exporter::{ParallelExportConfig, ParallelExporter},
        filter::{ArtifactClassification, NixArtifactFilter, NixArtifactFilterContext},
        official,
    },
    progress::Progress,
    receipt::{Capture, Submission, attempt, check_entry, content, trust, verify_private},
    retention::{check_existing_package, invalid},
    snapshot::{committed_root, load_entries},
    summary::write_session_capture_summary,
    verification::capture_inputs,
};

#[derive(Debug, Clone)]
pub struct CaptureOptions<'a> {
    pub build_json: Option<&'a Path>,
    pub probe: Option<&'a str>,
    pub repo: &'a str,
    pub registry: &'a str,
    pub run_id: u64,
    pub job_id: &'a str,
    pub system_opt: Option<&'a str>,
    pub signing_key_file: Option<&'a str>,
    pub credentials: RegistryCredentials,
    pub output_receipt_path: Option<&'a Path>,
    pub export_concurrency: usize,
    pub check_official_cache: bool,
    pub explicit_paths: &'a [String],
    pub capture_mode: CaptureMode,
}

/// 先验签已发布条目，随后上传缺失产物并保存构建回执。
pub async fn run_capture(opts: &CaptureOptions<'_>) -> Result<(), BuilderError> {
    let system = match opts.system_opt {
        Some(s) if !s.trim().is_empty() => SystemArch::from(s.trim()),
        _ => {
            let detected = SystemArch::detect_current();
            if detected.is_known() {
                detected
            } else {
                SystemArch::from(NixCli.current_system().await?.as_str())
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
        remove_file(receipt_path).await?;
    }
    let own_pub_key = trust(opts.signing_key_file).await?;
    let mut capture = Capture {
        input: Env::get("NIXCACHE_INPUT_ID"),
        attempt: attempt()?,
        probe: opts.probe.map(str::to_owned),
        ..Default::default()
    };
    let oci = create_tokio_reqwest_client(
        opts.registry,
        opts.repo,
        opts.credentials.clone(),
        true,
        Default::default(),
    )?;
    let progress = Progress::capture_stdout().with_transport(oci.transport().clone());
    let closure_res = progress
        .wait(
            "计算捕获闭包",
            capture_inputs(
                opts.build_json,
                opts.explicit_paths,
                opts.capture_mode,
                &mut capture,
            ),
        )
        .await?;
    capture.paths = closure_res.items;
    capture.validate_probe()?;
    info!(
        "Closure calculation: {} candidate item(s) to evaluate, {} active GC root(s)",
        capture.paths.len(),
        closure_res.active_gc_roots.len()
    );

    check_existing_package(&oci).await?;
    let root = progress
        .wait("读取索引和账本", committed_root(&oci))
        .await?
        .ok_or_else(|| invalid("缺少全局生产索引，请检查访问权限。新缓存请先运行 nixcache init"))?;
    if !root.public_key.is_empty() && root.public_key != own_pub_key {
        return Err(invalid("baseline key mismatch"));
    }
    let baseline = load_entries(&oci, &root, &progress).await?;
    let all_known_hashes = baseline.keys().cloned().collect();
    for item in &capture.paths {
        if let Some(hash) = item.store_hash()
            && let Some(entry) = baseline.get(&hash)
        {
            check_entry(entry, &content(item)?, &own_pub_key, system)?;
        }
    }
    drop(baseline);

    // 5. 复用捕获时的本地元数据，只查询缺少官方签名的第三方候选。

    let filter_ctx = NixArtifactFilterContext {
        own_public_key: Some(&own_pub_key),
        remote_cached_hashes: &all_known_hashes,
        trusted_upstream_prefixes: &["cache.nixos.org-1".to_string()],
    };

    // 先核对生产索引，再将官方签名留在回执中。后续本地签名只修改待上传副本。
    let checks = progress
        .wait(
            "核对官方缓存",
            official::check(
                &mut capture.paths,
                &filter_ctx,
                capture.probe.as_deref(),
                opts.check_official_cache,
            ),
        )
        .await?;
    let mut decision_report =
        NixArtifactFilter::classify_and_filter(capture.paths.clone(), &filter_ctx);

    // 分片按未压缩大小限制 NAR，上传前拒绝读端无法接受的私有路径。
    let limit = oci.limits().max_nar_size();
    if let Some(item) = decision_report
        .to_export
        .iter()
        .find(|item| item.nar_size > limit)
    {
        return Err(invalid(&format!(
            "raw NAR for {} exceeds the {limit}-byte index limit",
            item.path
        )));
    }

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

    for item in &decision_report.to_export {
        verify_private(item, &own_pub_key)?;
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
            system,
            origin: origin.clone(),
        };

        let batch = &decision_report.to_export;
        check_existing_package(&oci).await?;
        let report = progress
            .wait(
                "上传缺失归档",
                ParallelExporter::export_and_upload_paths_with_preinfo(batch, &oci, &export_config),
            )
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
        seconds_z(UtcDateTime::now()),
        Some(own_pub_key.clone()),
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
        create_dir_all(parent).await?;
    }

    let submission = Submission { receipt, capture };
    if upload_complete {
        submission.validate(&own_pub_key)?;
    }
    let receipt_json = to_string(&submission)?;
    write(receipt_path, receipt_json).await?;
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
