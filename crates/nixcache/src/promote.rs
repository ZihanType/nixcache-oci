use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    time::Instant,
};

use futures_util::{StreamExt, stream};
use nixcache_core::PathOutcome;
use nixcache_ghcr::{RegistryCredentials, create_tokio_reqwest_client};
use tokio::fs;
use tracing::info;

use crate::{
    BuilderError,
    init::check_private_package,
    progress::Progress,
    publication::Plan,
    receipt::read_all,
    retention::invalid,
    snapshot::{METADATA_CONCURRENCY, Snapshot},
};

pub async fn publish(
    paths: &[PathBuf],
    plan: Option<&Path>,
    repo: &str,
    registry: &str,
    tag: &str,
    credentials: impl Into<RegistryCredentials>,
) -> Result<(), BuilderError> {
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    let started = Instant::now();
    let progress = Progress::stdout().with_transport(oci.transport().clone());
    progress
        .wait("核对包可见性", check_private_package(&oci))
        .await?;
    let mut snapshot = Snapshot::load(&oci, tag, &progress).await?;
    let first_publication = snapshot.root.public_key.is_empty();
    let mut ledger = progress
        .wait(
            "读取上传时间账本",
            oci.retention().read_ledger(&snapshot.index),
        )
        .await?;
    let mut ledger = ledger
        .take()
        .ok_or_else(|| invalid("missing committed ledger"))?;
    let mut observed = HashSet::new();
    let mut incoming_nars = HashSet::new();
    let mut bodies = Vec::new();
    let receipts = progress
        .wait(
            "校验平台回执",
            read_all(paths, &oci, &snapshot, &mut bodies),
        )
        .await?;
    let platforms = receipts.len();
    for receipt in receipts {
        snapshot.root.public_key = receipt
            .public_key
            .ok_or_else(|| invalid("missing receipt key"))?;
        for (hash, outcome) in receipt.outcomes {
            if matches!(outcome, PathOutcome::Official) {
                continue;
            }
            observed.insert(hash.clone());
            let PathOutcome::Uploaded(entry) = outcome else {
                continue;
            };
            let entry = *entry;
            // 先前的条目或第一份回执确定压缩归档。原始内容已跨全部回执核对。
            let chosen = snapshot.entries.entry(hash).or_insert(entry);
            incoming_nars.insert(chosen.nar_digest.clone());
        }
    }
    let entries = snapshot.all_entries();
    let mut sizes = BTreeMap::new();
    for (_, entry) in &entries {
        let size = entry
            .narinfo_meta
            .file_size
            .filter(|size| *size > 0)
            .ok_or_else(|| invalid("NAR compressed size is missing"))?;
        if sizes
            .insert(entry.nar_digest.clone(), size)
            .is_some_and(|previous| previous != size)
        {
            return Err(invalid("shared NAR has conflicting sizes"));
        }
    }
    ledger
        .retired_paths
        .retain(|digest, _| !sizes.contains_key(digest));
    let nar_total = sizes.len();
    let ensure = sizes
        .into_iter()
        .filter(|(digest, _)| !ledger.nars.contains_key(digest) || incoming_nars.contains(digest))
        .collect::<Vec<_>>();
    progress.message(&format!(
        "NAR 清单：共 {nar_total} 个，本轮需校验 {} 个",
        ensure.len()
    ));
    let anchors = progress
        .collect(
            "校验并准备 NAR 受控清单",
            ensure.len(),
            stream::iter(ensure)
                .map(|(digest, size)| {
                    let oci = &oci;
                    async move {
                        let artifact = oci.retention().ensure_nar(&digest, size, true).await?;
                        Ok::<_, BuilderError>((digest, artifact))
                    }
                })
                .buffer_unordered(METADATA_CONCURRENCY),
        )
        .await?;
    ledger.nars.extend(anchors);
    progress
        .wait("复核包可见性", check_private_package(&oci))
        .await?;
    if let Some(file) = plan {
        let body = snapshot
            .prepare(&oci, tag, &mut ledger, Some(&observed), &progress)
            .await?;
        return Plan::save(file, snapshot.digest, body, bodies, first_publication);
    }
    snapshot
        .publish(&oci, tag, &mut ledger, Some(&observed), &progress)
        .await?;
    progress.message(&format!(
        "发布完成：{} 个平台，{} 条索引记录，{} 条路径已确认续期，总用时 {:.3} 秒",
        platforms,
        entries.len(),
        observed.len(),
        started.elapsed().as_secs_f64()
    ));
    info!(
        observed_paths = observed.len(),
        "Upload ledger and content index committed"
    );
    Ok(())
}

pub(crate) async fn collect_receipt_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, BuilderError> {
    let mut files = Vec::new();
    let mut dirs_to_visit = Vec::new();

    for p in paths {
        if p.is_dir() {
            dirs_to_visit.push(p.clone());
        } else if p.is_file() && p.extension().and_then(|ext| ext.to_str()) == Some("json") {
            files.push(p.clone());
        } else {
            return Err(invalid("missing or invalid receipt path"));
        }
    }

    while let Some(current_dir) = dirs_to_visit.pop() {
        let mut dir_entries = fs::read_dir(&current_dir).await?;
        while let Some(entry) = dir_entries.next_entry().await? {
            let file_path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                dirs_to_visit.push(file_path)
            } else if file_type.is_file() && file_path.extension().is_some_and(|ext| ext == "json")
            {
                files.push(file_path)
            }
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}
