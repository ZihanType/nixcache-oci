//! 每份独立附件由已验签的生产索引和官方证据组成，公开日志只报告总数。
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::Path,
    result,
};

use nixcache_core::{
    NarDigest, StoreHash,
    backup::{BackupPage, Fault, Saved},
};
use nixcache_ghcr::canonical_repository;
use serde::{Deserialize, Serialize};
use serde_json::to_vec;

use crate::{artifact::seal_backup, env::Env, metadata::MaintenanceClient, receipt::trust};

type Result<T> = result::Result<T, Box<dyn Error>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Backup {
    pub(crate) repo: String,
    pub(crate) public_key: String,
    pub(crate) paths: BTreeMap<StoreHash, Saved>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) isolated: BTreeSet<StoreHash>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) faults: BTreeMap<NarDigest, Fault>,
}

impl Backup {
    pub(crate) async fn read<F, Fut>(mut page: F) -> Result<Self>
    where
        F: FnMut(Option<StoreHash>) -> Fut,
        Fut: Future<Output = Result<BackupPage>>,
    {
        let repo = canonical_repository(&Env::get("NIXCACHE_REPO").ok_or("缺少缓存目标")?)?;
        let public_key = trust(None).await?;
        let mut paths = BTreeMap::new();
        let mut faults = BTreeMap::new();
        let mut isolated = BTreeSet::new();
        let mut after = None;
        let mut total = None;
        loop {
            let batch = page(after.clone()).await?;
            if after.is_none() {
                total = batch.total;
            }
            if batch.public_key != public_key || total.is_none() {
                return Err("备份身份或范围不符".into());
            }
            isolated.extend(batch.isolated);
            for (digest, fault) in batch.faults {
                if faults.get(&digest).is_some_and(|prior| prior != &fault) {
                    return Err("备份期间共享归档的隔离依据发生变化".into());
                }
                faults.insert(digest, fault);
            }
            let empty = batch.entries.is_empty();
            for (hash, item) in batch.entries {
                if after.as_ref().is_some_and(|prior| prior >= &hash)
                    || item.fingerprint(&hash, &public_key).is_none()
                {
                    return Err("生产索引内容、签名或原保留期不符".into());
                }
                after = Some(hash.clone());
                paths.insert(hash, item);
            }
            if Some(paths.len() as u64) == total {
                return Ok(Self {
                    repo,
                    public_key,
                    paths,
                    isolated,
                    faults,
                });
            }
            if empty || Some(paths.len() as u64) > total {
                return Err("备份期间生产索引范围变化".into());
            }
        }
    }
}

pub async fn run(output: &Path, expect_empty: bool) -> Result<()> {
    let repo = canonical_repository(&Env::get("NIXCACHE_REPO").ok_or("缺少缓存目标")?)?;
    let client = &MaintenanceClient::new(&repo)?;
    let backup = Backup::read(|after| async move { Ok(client.backup(after).await?) }).await?;
    if expect_empty && !backup.paths.is_empty() {
        return Err("首次部署预期空库，实际存在缓存元数据".into());
    }
    seal_backup(output, &to_vec(&backup)?)?;
    println!("已加密备份 {} 条元数据", backup.paths.len());
    Ok(())
}
