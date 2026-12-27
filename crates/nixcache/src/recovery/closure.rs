//! 按完整路径传播缺口，再从保留期内的私有根向下筛选，包括自引用和引用环。
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    mem,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    NarDigest, StoreHash,
    backup::{Fault, Saved},
    metadata::Published,
    validate_store_path,
};
use nixcache_ghcr::{OciClient, OciError, ReqwestTransport};

use super::Result;
use crate::{
    BuilderError, backup::Backup, round::VERIFY_CONCURRENCY, snapshot::archives::verify_uploaded,
    verification::individual_paths,
};

fn description(item: &Saved) -> (&str, &[String]) {
    match item {
        Saved::Private { published, .. } => {
            let info = &published.entry.narinfo_meta;
            (&info.store_path, &info.references)
        }
        Saved::Official { narinfo_meta } => (&narinfo_meta.store_path, &narinfo_meta.references),
    }
}

fn reachable(
    mut start: Vec<StoreHash>,
    edges: &BTreeMap<StoreHash, Vec<StoreHash>>,
) -> BTreeSet<StoreHash> {
    let mut seen = BTreeSet::new();
    while let Some(next) = start.pop() {
        if seen.contains(&next) {
            continue;
        }
        if let Some(adjacent) = edges.get(&next) {
            start.extend(adjacent.iter().cloned());
        }
        seen.insert(next);
    }
    seen
}

// 恢复只读 GHCR。即使清单已缺失，也要确认正文状态，不能让 404 掩盖另一侧的权限或内容冲突。
async fn inspect(oci: &OciClient<ReqwestTransport>, published: &Published) -> Result<(bool, bool)> {
    let digest = &published.entry.nar_digest;
    let size = published
        .entry
        .narinfo_meta
        .file_size
        .ok_or("缺少归档大小")?;
    let manifest = oci
        .retention()
        .present_manifest(digest, size, &published.manifest_digest)
        .await?;
    let body = oci.blobs().head_size(digest.as_str()).await?;
    if body.is_some_and(|actual| actual != size) {
        return Err("归档大小不符".into());
    }
    Ok((body.is_none(), !manifest))
}

pub(super) async fn reconcile(
    backup: &mut Backup,
    at: i64,
    oci: &OciClient<ReqwestTransport>,
) -> Result<BTreeSet<StoreHash>> {
    let mut roots = Vec::new();
    let mut missing = Vec::new();
    let mut refs = BTreeMap::<_, Vec<_>>::new();
    let mut reverse = BTreeMap::<_, Vec<_>>::new();
    for (hash, item) in &backup.paths {
        item.fingerprint(hash, &backup.public_key)
            .ok_or("元数据恢复验签失败")?;
        if let Saved::Private { published, .. } = item {
            if published.retained_at > at {
                return Err("备份保留时间晚于当前 Worker 时间".into());
            }
            if published.retain_until >= at {
                roots.push(hash.clone());
            }
        }
        for reference in description(item).1 {
            let name = format!("/nix/store/{reference}");
            let dep = validate_store_path(&name)?;
            let Some(dependency) = backup.paths.get(&dep) else {
                missing.push(hash.clone());
                continue;
            };
            if description(dependency).0 != name {
                return Err("备份引用的完整路径冲突".into());
            }
            refs.entry(hash.clone()).or_default().push(dep.clone());
            reverse.entry(dep).or_default().push(hash.clone());
        }
    }
    // 元数据本身不闭合的分支不能导入。确证归档缺失则保留整条链的账本，仍按原期保护依赖。
    let broken = reachable(missing, &reverse);
    roots.retain(|hash| !broken.contains(hash));
    let live = reachable(roots, &refs);
    backup.paths.retain(|hash, _| live.contains(hash));

    let mut archives = BTreeMap::<&NarDigest, &Published>::new();
    for item in backup.paths.values() {
        if let Saved::Private { published, .. } = item {
            let entry = &published.entry;
            if let Some(prior) = archives.insert(&entry.nar_digest, published)
                && (prior.manifest_digest != published.manifest_digest
                    || prior.entry.narinfo_meta.file_size != entry.narinfo_meta.file_size
                    || prior.entry.nar_size != entry.nar_size
                    || prior.entry.narinfo_meta.nar_hash != entry.narinfo_meta.nar_hash)
            {
                return Err("共享归档描述不一致".into());
            }
        }
    }
    let mut old = mem::take(&mut backup.faults);
    let mut checks = stream::iter(&archives)
        .map(|(&digest, &published)| async move {
            Ok::<_, Box<dyn Error>>((digest, inspect(oci, published).await?))
        })
        .buffer_unordered(VERIFY_CONCURRENCY);
    while let Some((digest, (blob_missing, manifest_missing))) = checks.try_next().await? {
        if blob_missing || manifest_missing {
            let fault = old
                .remove(digest)
                .filter(|f| {
                    f.blob_missing == blob_missing && f.manifest_missing == manifest_missing
                })
                .unwrap_or(Fault {
                    blob_missing,
                    manifest_missing,
                    confirmed_at: at,
                    snapshot: None,
                });
            backup.faults.insert(digest.clone(), fault);
        }
    }
    let mut unavailable = Vec::new();
    for (hash, item) in &backup.paths {
        if let Saved::Private { published, .. } = item
            && backup.faults.contains_key(&published.entry.nar_digest)
        {
            unavailable.push(hash.clone());
        }
    }
    backup.isolated = reachable(unavailable, &reverse);
    backup.isolated.retain(|hash| live.contains(hash));
    // 可见闭包由 Nix 完整验收。隔离路径不会交给 Nix，单独核实其正文，拒绝 HEAD 与 GET 矛盾。
    let mut checked = BTreeSet::new();
    for hash in &backup.isolated {
        if let Saved::Private { published, .. } = &backup.paths[hash]
            && checked.insert(&published.entry.nar_digest)
        {
            let missing = backup
                .faults
                .get(&published.entry.nar_digest)
                .is_some_and(|f| f.blob_missing);
            match verify_uploaded(oci, &published.entry).await {
                Ok(_) if !missing => {}
                Err(BuilderError::Oci(OciError::BlobNotFound { .. })) if missing => {}
                _ => return Err("无法核实隔离归档正文".into()),
            }
        }
    }
    Ok(individual_paths(&live, &refs, &reverse))
}
