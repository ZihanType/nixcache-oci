//! ADR-0020。持久化计划先于唯一一次标签写入。恢复与验收只读原清单。
pub(crate) mod archives;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};

use clap::ValueEnum;
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{PathOutcome, timestamp, validate_store_path};
use nixcache_ghcr::{ContentDigest, OciClient, OciImageManifest, OciTransport};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, from_str, json, to_vec};
use time::{Duration, UtcDateTime};

use self::archives::Selection;
use crate::{
    BuilderError,
    env::Env,
    init::check_private_package,
    options::DEFAULT_BASELINE_TAG as TAG,
    progress::Progress,
    receipt::{Submission, check_entry, content, trust},
    retention::invalid,
    snapshot::{METADATA_CONCURRENCY, Snapshot},
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum Operation {
    Commit,
    Recover,
    Inspect,
}

impl Operation {
    pub fn writes(self) -> bool {
        self == Self::Commit
    }
}

/// 发布前确定验收范围。封存原因以便只读恢复和重跑使用相同的判定。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Verification {
    Manual,
    Bootstrap,
    Rollout,
    Daily,
    Catchup,
    History,
    Regular,
    Covered,
}

impl Verification {
    fn choose(reason: &str, first: bool) -> Result<Self, BuilderError> {
        let selected = Self::from_str(reason, false).map_err(|_| invalid("无效的验收原因"))?;
        Ok(if first && selected != Self::Manual {
            Self::Bootstrap
        } else {
            selected
        })
    }

    fn full(self) -> bool {
        !matches!(self, Self::Regular | Self::Covered)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    verification: Verification,
    base: String,
    manifest: String,
    digest: String,
    input: String,
    run: u64,
    receipts: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) committed: String,
    plan: Plan,
}

fn digest(raw: &str) -> String {
    ContentDigest::from_bytes(raw.as_bytes()).to_string()
}

fn save(path: &Path, body: &[u8]) -> Result<(), BuilderError> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(body)?;
    file.sync_all()?;
    Ok(())
}

impl Plan {
    pub(crate) fn save(
        file: &Path,
        base: String,
        manifest: String,
        bodies: Vec<String>,
        first: bool,
    ) -> Result<(), BuilderError> {
        let reason = Env::get("NIXCACHE_VERIFICATION");
        let plan = Self {
            verification: Verification::choose(reason.as_deref().unwrap_or("manual"), first)?,
            base,
            digest: digest(&manifest),
            manifest,
            input: Env::get("NIXCACHE_INPUT_ID").ok_or_else(|| invalid("missing input ID"))?,
            run: Env::parse("GITHUB_RUN_ID").ok_or_else(|| invalid("missing run ID"))?,
            receipts: bodies.into_iter().map(|s| (digest(&s), s)).collect(),
        };
        save(file, &to_vec(&plan)?)
    }

    fn submissions(&self, repo: &str, key: &str) -> Result<Vec<Submission>, BuilderError> {
        if self.run == 0
            || Env::parse::<u64, _>("GITHUB_RUN_ID") != Some(self.run)
            || self.input.is_empty()
            || self.digest != digest(&self.manifest)
            || self.digest == self.base
            || self.receipts.is_empty()
        {
            return Err(invalid("publication identity mismatch"));
        }
        ContentDigest::parse(&self.base)?;
        let mut systems = BTreeSet::new();
        let mut results = Vec::new();
        for (expected, raw) in &self.receipts {
            if &digest(raw) != expected {
                return Err(invalid("receipt digest mismatch"));
            }
            let item: Submission = from_str(raw)?;
            item.validate(key)?;
            let r = &item.receipt;
            if !r.repo.eq_ignore_ascii_case(repo)
                || item.capture.input.as_ref() != Some(&self.input)
                || r.origin.as_ref().and_then(|o| o.run_id) != Some(self.run)
                || !systems.insert(r.system.to_string())
            {
                return Err(invalid("unrelated platform receipt"));
            }
            results.push(item);
        }
        if let Some(expected) = Env::get("NIXCACHE_EXPECT_SYSTEMS")
            && (expected.split(',').count() != systems.len()
                || expected.split(',').any(|s| !systems.contains(s)))
        {
            return Err(invalid("platform set mismatch"));
        }
        Ok(results)
    }
}

fn check_window(committed: &str, now: UtcDateTime) -> Result<(), BuilderError> {
    let start = timestamp::parse(committed).ok_or_else(|| invalid("invalid commit timestamp"))?;
    if now < start || now - start >= Duration::hours(24) {
        return Err(invalid("独立验收窗口已过期或提交时间无效，请重新构建"));
    }
    Ok(())
}

// 使用 GHCR 创建该清单版本的时间，不能使用计划生成时间或补写记录时的时钟。
async fn committed_at<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    expected: &str,
) -> Result<String, BuilderError> {
    let api = oci.github()?;
    for page in 1.. {
        let Some(rows) = api.version_page(page).await? else {
            break;
        };
        if let Some(row) = rows.iter().find(|row| row.name == expected)
            && let Some(at) = &row.created_at
        {
            check_window(at, UtcDateTime::now())?;
            return Ok(at.clone());
        }
        if rows.len() < 100 {
            break;
        }
    }
    Err(invalid("无法确认原提交时间，停止恢复"))
}

async fn inspect<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    record: Record,
    output: &Path,
    key: &str,
) -> Result<(), BuilderError> {
    let start = Instant::now();
    check_window(&record.committed, UtcDateTime::now())?;
    let reason = record.plan.verification;
    let plan = record.plan;
    let submissions = plan.submissions(oci.repo(), key)?;
    let snapshot = Snapshot::load(oci, &plan.digest, &Progress::default()).await?;
    if snapshot.root.public_key != key || snapshot.digest != plan.digest {
        return Err(invalid("publication root mismatch"));
    }
    oci.retention()
        .read_ledger(&snapshot.index)
        .await?
        .ok_or_else(|| invalid("missing ledger"))?;
    let mut blobs = BTreeMap::new();
    let mut selection = Selection::default();
    for s in &submissions {
        selection.include(s)?;
        for item in &s.capture.paths {
            let hash = validate_store_path(&item.path)?;
            match snapshot.entries.get(&hash) {
                Some(entry) => {
                    check_entry(entry, &content(item)?, key, s.receipt.system)?;
                    let size = entry.narinfo_meta.file_size;
                    if let Some(other) = blobs.insert(entry.nar_digest.clone(), size)
                        && size != other
                    {
                        return Err(invalid("共享归档大小不一致"));
                    }
                }
                None if matches!(s.receipt.outcomes.get(&hash), Some(PathOutcome::Official)) => (),
                None => return Err(invalid("原快照缺少私有路径，禁止回源")),
            }
        }
    }
    let downloads = selection.select(&snapshot, reason.full())?;
    let archives = downloads.count();
    let snapshot_ms = start.elapsed().as_millis();
    let heads = Instant::now();
    let private_count = blobs.len();
    // 纯构建依赖也要检查存在性与压缩大小。
    stream::iter(blobs)
        .map(|(blob, size)| async move {
            match oci.blobs().head_size(blob.as_str()).await? {
                None => Err(invalid("原快照所需归档已过期")),
                actual if actual != size => Err(invalid("归档大小不匹配")),
                _ => Ok::<_, BuilderError>(()),
            }
        })
        .buffer_unordered(METADATA_CONCURRENCY)
        .try_collect::<Vec<_>>()
        .await?;
    let heads_ms = heads.elapsed().as_millis();
    let download = Instant::now();
    let stream_bytes = downloads.verify(oci).await?;
    // 只有已核验的部分回执可以没有系统根。仍须下载每个平台的独立探针。
    let dependency_only = submissions
        .iter()
        .filter(|s| s.capture.partial.is_some() && s.capture.roots.is_empty())
        .map(|s| s.receipt.system.to_string())
        .collect::<Vec<_>>();
    let stats = json!({
        "reason": reason, "level": if reason.full() { "full" } else { "light" },
        "dependencyOnly": dependency_only, "platforms": submissions.len(),
        "partialPlatforms": submissions.iter().filter(|s| s.capture.partial.is_some()).count(),
        "peakBytes":selection.peak_bytes,"archives":archives,"privateCount":private_count,
        "snapshotMs":snapshot_ms, "headsMs":heads_ms,
        "streamMs":download.elapsed().as_millis(), "streamBytes":stream_bytes,
    });
    fs::create_dir(output)?;
    save(&output.join("stats.json"), &to_vec(&stats)?)?;
    for s in submissions {
        save(
            &output.join(format!("receipt-{}.json", s.receipt.system)),
            &to_vec(&s)?,
        )?;
    }
    save(&output.join("digest"), plan.digest.as_bytes())
}

pub async fn run<T: OciTransport + Clone + Send + Sync>(
    oci: &OciClient<T>,
    op: Operation,
    input: &Path,
    output: &Path,
) -> Result<(), BuilderError> {
    check_private_package(oci).await?;
    let key = trust(None).await?;
    let bytes = fs::read(input)?;
    if op == Operation::Inspect {
        return inspect(oci, from_slice(&bytes)?, output, &key).await;
    }
    let plan: Plan = from_slice(&bytes)?;
    plan.submissions(oci.repo(), &key)?;
    if op.writes() {
        let index = oci.indexes();
        let manifest: OciImageManifest = from_str(&plan.manifest)?;
        let root = index.decode_root_manifest(&manifest, TAG).await?;
        if root.public_key != key || oci.retention().read_ledger(&manifest).await?.is_none() {
            return Err(invalid("invalid planned snapshot"));
        }
        let Some((_, base)) = index.get_image_manifest(TAG).await? else {
            return Err(invalid("missing baseline"));
        };
        if base != plan.base {
            return Err(invalid("生产基线已改变，禁止覆盖"));
        }
        Progress::stdout()
            .with_transport(oci.transport().clone())
            .wait(
                "提交全局索引和账本",
                index.commit_prepared(TAG, &plan.manifest),
            )
            .await?;
    }
    let Some((raw, actual)) = oci.manifests().get_with_digest(&plan.digest).await? else {
        return Err(invalid("无法确认原清单已提交，禁止重新发布"));
    };
    if actual != plan.digest || raw != plan.manifest {
        return Err(invalid("unexpected manifest"));
    }
    let committed = committed_at(oci, &plan.digest).await?;
    save(output, &to_vec(&Record { plan, committed })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_is_fixed_before_commit() {
        for reason in ["covered", "regular"] {
            assert!(!Verification::choose(reason, false).unwrap().full());
            assert_eq!(
                Verification::choose(reason, true).unwrap(),
                Verification::Bootstrap
            );
        }
        for reason in ["manual", "rollout", "history", "daily", "catchup"] {
            assert!(Verification::choose(reason, false).unwrap().full());
        }
        assert!(Verification::choose("skip", false).is_err());
    }

    #[test]
    fn recovery_does_not_reset_deadline() {
        let start = "2026-12-23T08:01:15Z";
        let t = timestamp::parse(start).unwrap();
        assert!(check_window(start, t + Duration::seconds(86_399)).is_ok());
        assert!(check_window(start, t + Duration::hours(24)).is_err());
        assert!(check_window(start, t - Duration::seconds(1)).is_err());
        assert!(check_window("invalid", t).is_err());
    }
}
