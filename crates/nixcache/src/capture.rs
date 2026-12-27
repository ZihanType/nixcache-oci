use std::{collections::HashMap, path::Path};

use nixcache_core::{
    BuildReceipt, IndexEntry, IndexValidationLimits, OriginMetadata, PathOutcome, StoreHash,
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
    init::check_private_package,
    nix::{
        CaptureMode, NixCli,
        exporter::{ParallelExportConfig, ParallelExporter},
        filter::{ArtifactClassification, NixArtifactFilter, NixArtifactFilterContext},
        official,
    },
    progress::Progress,
    receipt::{Capture, Submission, attempt, check_entry, content, trust, verify_private},
    retention::invalid,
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
    let Some(closure_res) = progress
        .wait(
            "计算捕获闭包",
            capture_inputs(
                opts.build_json,
                opts.explicit_paths,
                opts.capture_mode,
                &mut capture,
            ),
        )
        .await?
    else {
        // 只有明确声明构建失败且图内没有任何已实现输出时才允许跳过。正常捕获缺回执仍报错。
        let marker = Env::get_path("NIXCACHE_EMPTY_CAPTURE_FILE")
            .ok_or_else(|| invalid("failed build has no realised outputs"))?;
        write(marker, b"empty\n").await?;
        return Ok(());
    };
    capture.paths = closure_res.items;
    capture.validate_probe()?;
    info!(
        "Closure calculation: {} candidate item(s) to evaluate, {} active GC root(s)",
        capture.paths.len(),
        closure_res.active_gc_roots.len()
    );

    check_private_package(&oci).await?;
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
    // 只向独立观测文件写入复用归档的大小与身份，不能让统计影响回执。
    if let Some(path) = Env::get_path("NIXCACHE_OBSERVATION_BASELINE") {
        let archives: HashMap<_, _> = capture
            .paths
            .iter()
            .filter_map(|item| {
                let hash = item.store_hash()?;
                let entry = baseline.get(&hash)?;
                Some((
                    hash,
                    (
                        &entry.nar_digest,
                        entry.narinfo_meta.file_size,
                        verify_private(item, &own_pub_key).is_ok(),
                    ),
                ))
            })
            .collect();
        if let Ok(raw) = to_string(&archives)
            && write(path, raw).await.is_err()
        {
            eprintln!("警告：无法写入复用归档的观测数据");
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
        check_private_package(&oci).await?;
        let report = progress
            .wait(
                "上传缺失归档",
                ParallelExporter::export_and_upload_paths_with_preinfo(batch, &oci, &export_config),
            )
            .await?;
        for exported in report.successful {
            new_entries.insert(exported.store_hash, exported.index_entry);
            uploaded_count += 1;
        }
        if !report.failed.is_empty() {
            for (path, err) in &report.failed {
                eprintln!("Failed to export & upload {}: {}", path, err);
            }
            return Err(invalid("incomplete upload; no receipt generated"));
        }
    }

    let candidate_count = capture.paths.len();
    let mut outcomes = HashMap::with_capacity(candidate_count);
    for item in &capture.paths {
        let hash = item
            .store_hash()
            .ok_or_else(|| invalid("invalid captured path"))?;
        let outcome = match decision_report.decisions.get(&item.path) {
            Some(ArtifactClassification::AlreadyCached { .. }) => PathOutcome::Reused,
            Some(ArtifactClassification::Substituted { .. }) => PathOutcome::Official,
            Some(ArtifactClassification::LocallyBuilt) => PathOutcome::Uploaded(Box::new(
                new_entries
                    .remove(&hash)
                    .ok_or_else(|| invalid("missing uploaded entry"))?,
            )),
            _ => return Err(invalid("unclassified capture path")),
        };
        if outcomes.insert(hash, outcome).is_some() {
            return Err(invalid("duplicate captured path"));
        }
    }
    if !new_entries.is_empty() {
        return Err(invalid("uploaded entry outside capture"));
    }
    let receipt = BuildReceipt::new(
        system,
        opts.repo.to_string(),
        seconds_z(UtcDateTime::now()),
        Some(own_pub_key.clone()),
        outcomes,
        closure_res.active_gc_roots,
        origin,
    )?;

    if let Some(parent) = receipt_path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all(parent).await?;
    }

    let submission = Submission { receipt, capture };
    submission.validate(&own_pub_key)?;
    let receipt_json = to_string(&submission)?;
    write(receipt_path, receipt_json).await?;
    info!("Build receipt written to {:?}", receipt_path);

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
