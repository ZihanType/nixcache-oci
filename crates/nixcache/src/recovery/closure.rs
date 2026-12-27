//! 按完整路径传播缺口，再从保留期内的私有根向下筛选，包括自引用和引用环。
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{StoreHash, backup::Saved, validate_store_path};
use nixcache_ghcr::{OciClient, ReqwestTransport};

use super::Result;
use crate::backup::Backup;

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

pub(super) async fn reconcile(
    backup: &mut Backup,
    at: i64,
    oci: &OciClient<ReqwestTransport>,
) -> Result<BTreeSet<StoreHash>> {
    let mut roots = Vec::new();
    let mut missing = Vec::new();
    let mut refs = BTreeMap::<_, Vec<_>>::new();
    let mut reverse = BTreeMap::<_, Vec<_>>::new();
    let mut archives = BTreeMap::new();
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
            let entry = &published.entry;
            let size = entry.narinfo_meta.file_size.ok_or("缺少归档大小")?;
            let desc = (size, &published.manifest_digest);
            if archives
                .insert(&entry.nar_digest, desc)
                .is_some_and(|prior| prior != desc)
            {
                return Err("共享归档描述不一致".into());
            }
        }
        for reference in description(item).1 {
            let name = format!("/nix/store/{reference}");
            let dep = validate_store_path(&name)?;
            if !backup
                .paths
                .get(&dep)
                .is_some_and(|item| description(item).0 == name)
            {
                missing.push(hash.clone());
            } else {
                refs.entry(hash.clone()).or_default().push(dep.clone());
                reverse.entry(dep).or_default().push(hash.clone());
            }
        }
    }
    // 只读取受控清单和 HEAD。与快照核实一样限制为八路，不会创建丢失的标签。
    let unavailable: BTreeSet<_> = stream::iter(archives)
        .map(|(digest, (size, manifest))| async move {
            let present = oci.retention().present_nar(digest, size, manifest).await?;
            Ok::<_, Box<dyn Error>>((!present).then_some(digest))
        })
        .buffer_unordered(8)
        .try_filter_map(|item| async move { Ok(item) })
        .try_collect()
        .await?;
    for (hash, item) in &backup.paths {
        if let Saved::Private { published, .. } = item
            && unavailable.contains(&published.entry.nar_digest)
        {
            missing.push(hash.clone());
        }
    }
    let broken = reachable(missing, &reverse);
    roots.retain(|hash| !broken.contains(hash));
    let live = reachable(roots, &refs);
    backup.paths.retain(|hash, _| live.contains(hash));
    // nix copy 必须拓扑排序。剥去无依赖的叶子，剩下环和依赖环的路径须逐份验签。
    // 这里只处理存活闭包，所有引用目标均存活。
    let mut degrees = BTreeMap::new();
    let mut leaves = Vec::new();
    for hash in &live {
        let degree = refs.get(hash).map_or(0, Vec::len);
        if degree == 0 {
            leaves.push(hash);
        }
        degrees.insert(hash, degree);
    }
    while let Some(hash) = leaves.pop() {
        if let Some(parents) = reverse.get(hash) {
            for parent in parents {
                if let Some(degree) = degrees.get_mut(parent) {
                    *degree -= 1;
                    if *degree == 0 {
                        leaves.push(parent);
                    }
                }
            }
        }
    }
    Ok(degrees
        .into_iter()
        .filter_map(|(hash, degree)| (degree > 0).then_some(hash.clone()))
        .collect())
}
