//! 冻结后的验收来源是经过附件认证、原生产清单摘要和逐路径签名核对的原始回执。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    path::{Path, PathBuf},
    result,
    time::Instant,
};

#[cfg(feature = "test-ghcr")]
use crate::fixtures;

pub(crate) mod archives;
pub(crate) mod cache;
mod checks;
mod repair;

use clap::{Subcommand, ValueEnum};
use nixcache_core::json::from_slice;
use nixcache_core::{NarInfo, StoreHash, SystemArch, metadata::BuildIdentity, validate_store_path};
use nixcache_ghcr::{ContentDigest, create_tokio_reqwest_client};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_vec};
use time::{Duration, UtcDateTime};

use self::{
    archives::{Downloads, Selection},
    checks::{Evidence, ManagedArchive},
};
use crate::{
    artifact::{Purpose, Run, open_round, seal_diagnostic},
    init::check_private_package,
    inputs::Inputs,
    options::{AuthTokenArgs, OciTargetArgs},
    production::Production,
    receipt::{
        PrivateCandidate, Submission, check_content, check_entry, content, fingerprint,
        official_signature,
    },
    round::{Plan as Materials, digest},
};

type Result<T> = result::Result<T, Box<dyn Error>>;

#[derive(Debug, Subcommand)]
pub enum Operation {
    /// 从原始快照只读验收，摘要仅输出统计值
    Verify {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: u64,
        /// 私有错误详情只可进入新建的加密诊断附件
        #[arg(long)]
        diagnostics: Option<PathBuf>,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 独立修复工作流复核验收缺失，补建原清单并按归档隔离仍失效的路径
    Repair {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        diagnostics: PathBuf,
        #[arg(long)]
        source_run: u64,
        #[arg(long)]
        source_attempt: u64,
        /// 仅核实所有原故障已消除并领取一次自动复验，不修改归档或隔离状态
        #[arg(long)]
        claim_retry: bool,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 以修复身份列出仍在窗口内、已解除隔离的原运行
    Retries {
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 手动复核灾备后的清单故障，不接受旧快照或任务
    RepairRecovered {
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 只读核对原始附件和首次冻结时间，输出可公开的验收范围
    Restore {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Manual,
    Bootstrap,
    Rollout,
    Daily,
    Catchup,
    History,
    Regular,
    Covered,
}

impl Reason {
    pub(crate) fn full(self) -> bool {
        !matches!(self, Self::Regular | Self::Covered)
    }
}

struct Snapshot {
    key: String,
    full: bool,
    downloads: Downloads,
    digest: ContentDigest,
    archives: BTreeMap<StoreHash, ManagedArchive>,
    submissions: Vec<Submission>,
    official: HashMap<StoreHash, NarInfo>,
    stats: Value,
    evidence: Evidence,
}

impl Materials {
    pub(crate) async fn validate(&self, session: &Run<'_>) -> Result<()> {
        self.check(session, None).await.map(drop)
    }

    async fn check(&self, session: &Run<'_>, repair: Option<&Evidence>) -> Result<Snapshot> {
        let round = &self.round;
        let frozen_at = self.prepared.frozen_at;
        let start = UtcDateTime::from_unix_timestamp(frozen_at)?;
        let now = UtcDateTime::now();
        // 仅回环测试可快进验收时钟，不能倒退或更改实际冻结时刻。
        #[cfg(feature = "test-ghcr")]
        let now = match fixtures::get().test_verify_at {
            Some(at) => now.max(UtcDateTime::from_unix_timestamp(at)?),
            None => now,
        };
        // 独立验收只在第一次冻结后的 24 小时内有效，补写记录不会更改这个时间。
        if now < start || now - start >= Duration::hours(24) {
            return Err("验收窗口已过期".into());
        }
        if session
            .target
            .as_ref()
            .is_none_or(|repo| !repo.eq_ignore_ascii_case(&round.repo))
            || round.run == 0
            || round.run != repair.map_or(session.id()?, |e| e.run)
            || round.attempt == 0
            || round.attempt > repair.map_or(session.attempt()?, |e| e.round)
            || round.input.is_empty()
            || !round.has_current_receipt()
            || self.prepared.digest != digest(&self.prepared.body)
            || self.prepared.digest == self.prepared.previous
            || self
                .expected
                .iter()
                .any(|s| !SystemArch::from(s.as_str()).is_known())
        {
            return Err("轮次、来源或平台不符".into());
        }
        let key = session.inputs.public_key()?.to_owned();
        let entries = &self.prepared.selected;
        let mut archives = BTreeMap::new();
        let mut incoming = HashMap::new();
        let mut probes = HashSet::new();
        let mut submissions = Vec::new();
        let mut attempts = BTreeMap::new();
        for (system, receipt) in &round.receipts {
            let attempt = receipt.attempt;
            if !self.expected.contains(system)
                || self.selection.get(system) != Some(&attempt)
                || receipt.digest != digest(&receipt.body)
            {
                return Err("回执摘要或选择范围不符".into());
            }
            let mut submission = round.submission(system, attempt, &receipt.body, &key)?;
            attempts.insert(system, attempt);
            let capture = &mut submission.capture;
            if !probes.insert(capture.probe.clone().ok_or("缺少验收探针")?) {
                return Err("验收探针重复".into());
            }
            // 加密原件保留各平台实际上传结果，验收只使用统一提交选中的路径和归档。
            for item in &capture.paths {
                let hash = validate_store_path(&item.path)?;
                let message = content(item)?;
                check_content(&mut incoming, &hash, &message)?;
                if let Some(entry) = entries.get(&hash) {
                    check_entry(entry, &message, &key, submission.receipt.system)?;
                    let proof = entry.manifest.as_ref().ok_or("缺少受控清单")?;
                    let archive = ManagedArchive {
                        compressed_size: entry.narinfo_meta.file_size.ok_or("缺少压缩大小")?,
                        manifest_digest: proof.digest.clone(),
                    };
                    archives.insert(hash.clone(), archive);
                    let staged = self.prepared.changed.contains(&hash);
                    capture.private.insert(
                        hash,
                        PrivateCandidate {
                            entry: entry.clone(),
                            manifest_digest: proof.digest.clone(),
                            staged,
                        },
                    );
                } else if capture.private.contains_key(&hash) {
                    return Err("原提交缺少私有路径".into());
                }
            }
            submissions.push(submission);
        }
        if entries.keys().any(|hash| !incoming.contains_key(hash))
            || self
                .prepared
                .changed
                .iter()
                .any(|hash| !entries.contains_key(hash))
        {
            return Err("选定归档超出捕获范围".into());
        }
        let mut selection = Selection::default();
        for submission in &submissions {
            selection.include(submission)?;
        }
        let full = self.reason.full();
        let changed = &self.prepared.changed;
        // 原快照仍逐路径核实选定版本；增量只为变化和各平台探针读取远端实物。
        if !full {
            archives.retain(|hash, _| changed.contains(hash) || selection.is_probe(hash));
        }
        let downloads = selection.select(entries, changed, full)?;
        let mut official = HashMap::new();
        let mut required = BTreeSet::new();
        if full {
            for submission in &submissions {
                for path in &submission.capture.runtime {
                    let hash = validate_store_path(path)?;
                    if !entries.contains_key(&hash) {
                        required.insert(hash);
                    }
                }
            }
        }
        if required.iter().ne(self.official.keys()) {
            return Err("官方归档范围不符".into());
        }
        for (hash, body) in &self.official {
            let info = NarInfo::parse(body)?;
            let message = fingerprint(
                &info.store_path,
                &info.nar_hash,
                info.nar_size,
                &info.references,
            )?;
            if incoming.get(hash) != Some(&message)
                || official_signature(&message, &info.signatures).is_none()
                || info.file_size.is_none()
                || info.file_hash.is_none()
            {
                return Err("官方归档身份或签名不符".into());
            }
            official.insert(hash.clone(), info);
        }
        let snapshot_digest = BuildIdentity::input_hash(&to_vec(self)?);
        if repair.is_some_and(|e| {
            e.snapshot_digest != snapshot_digest
                || e.round != round.attempt
                || e.frozen_at != frozen_at
        }) {
            return Err("诊断与快照不符".into());
        }
        let partial = submissions
            .iter()
            .filter(|s| s.capture.partial.is_some())
            .count();
        let dependency_only = submissions
            .iter()
            .filter(|s| s.capture.roots.is_empty())
            .map(|s| s.receipt.system.as_str())
            .collect::<Vec<_>>();
        let peak_bytes = selection
            .peak_bytes
            .checked_add(downloads.shared_bytes)
            .ok_or("验收空间估计溢出")?;
        let level = if full { "full" } else { "incremental" };
        let stats = json!({
            "reason": self.reason,
            "level": level,
            "round": round.attempt,
            "frozenAt": frozen_at,
            "attempts": attempts,
            "platforms": submissions.len(),
            "partialPlatforms": partial,
            "failed": round.failed,
            "peakBytes": peak_bytes,
            "archives": downloads.count(),
            "privatePaths": entries.len(),
            "changed": self.prepared.changed.len(),
            "privateCount": selection.archive_count(),
            "dependencyOnly": dependency_only,
            "complete": !round.failed && partial == 0 && submissions.len() == self.expected.len(),
        });
        Ok(Snapshot {
            key,
            full,
            downloads,
            archives,
            digest: ContentDigest::parse(&self.prepared.digest)?,
            evidence: Evidence::new(
                round.repo.clone(),
                round.run,
                round.attempt,
                snapshot_digest,
                frozen_at,
                level,
            ),
            submissions,
            official,
            stats,
        })
    }
}

impl Snapshot {
    async fn verify(
        mut self,
        session: &Run<'_>,
        auth: AuthTokenArgs,
        start: Instant,
    ) -> Result<Value> {
        let target = OciTargetArgs {
            repo: session.target.clone(),
        };
        let (repo, registry, credentials) = target.authenticated(&auth)?;
        let oci = create_tokio_reqwest_client(
            &registry,
            &repo,
            credentials,
            false,
            session.inputs.transport(),
        )?;
        check_private_package(&oci).await?;
        // 即使生产标签已切换，也只读取首次冻结的生产清单，核实全部分片、账本及捕获路径。
        let published = Production::load(&oci, &self.key, Some(&self.digest)).await?;
        if published.digest() != self.digest.as_str() {
            return Err("生产快照摘要不符".into());
        }
        for submission in &self.submissions {
            let capture = &submission.capture;
            for item in &capture.paths {
                let hash = validate_store_path(&item.path)?;
                let selected = capture.private.get(&hash).map(|stored| &stored.entry);
                if published.is_isolated(&hash)
                    || published.entries.get(&hash).map(AsRef::as_ref) != selected
                {
                    return Err("原生产快照路径已隔离或选定归档不符".into());
                }
            }
        }
        self.stats["snapshotMs"] = json!(start.elapsed().as_millis());
        let head = Instant::now();
        self.evidence
            .inspect(
                &oci,
                &self.key,
                &self.archives,
                &published.entries,
                &mut self.stats,
            )
            .await;
        self.stats["headsMs"] = json!(head.elapsed().as_millis());
        self.stats["streamBytes"] = json!(0);
        self.stats["proxyBytes"] = json!(0);
        self.evidence
            .ensure_clean(&published.entries, &mut self.stats)?;
        let download = Instant::now();
        let bytes = self
            .downloads
            .verify(&oci, |digest, error| {
                self.evidence
                    .download_error(digest, &self.archives, &published.entries, error);
            })
            .await?;
        self.stats["streamBytes"] = json!(bytes);
        self.stats["streamMs"] = json!(download.elapsed().as_millis());
        self.evidence
            .ensure_clean(&published.entries, &mut self.stats)?;
        let result = cache::recover(
            &self.key,
            &self.submissions,
            self.full,
            self.official,
            oci,
            &mut self.stats,
            |digest, status| {
                self.evidence
                    .blob_error(digest, &self.archives, &published.entries, status)
            },
        )
        .await;
        self.evidence
            .ensure_clean(&published.entries, &mut self.stats)?;
        result?;
        Ok(self.stats)
    }
}

async fn restore(session: &Run<'_>, input: &Path, round: u64) -> Result<Snapshot> {
    let raw = open_round(session, input, Purpose::Snapshot, round)?;
    let materials: Materials = from_slice(&raw)?;
    if materials.round.attempt != round {
        return Err("快照轮次不符".into());
    }
    materials.check(session, None).await
}

async fn execute(operation: Operation, session: &Run<'_>) -> Result<()> {
    match operation {
        Operation::Verify {
            input, round, auth, ..
        } => {
            let start = Instant::now();
            let snapshot = restore(session, &input, round).await?;
            let stats = snapshot.verify(session, auth, start).await?;
            println!("{stats}");
        }
        Operation::Repair {
            input,
            diagnostics,
            source_run,
            source_attempt,
            claim_retry,
            auth,
        } => {
            repair::confirm(
                session,
                &input,
                &diagnostics,
                source_run,
                source_attempt,
                claim_retry,
                auth,
            )
            .await?;
        }
        Operation::Retries { auth } => repair::retries(session, auth).await?,
        Operation::RepairRecovered { auth } => repair::recovered(session, auth).await?,
        Operation::Restore { input, round } => {
            let snapshot = restore(session, &input, round).await?;
            println!("{}", snapshot.stats);
        }
    }
    Ok(())
}

pub async fn run(operation: Operation, ctx: &Inputs, repo: String) -> Result<()> {
    let session = &Run::new(ctx, Some(repo), None)?;
    if !matches!(
        operation,
        Operation::Retries { .. } | Operation::RepairRecovered { .. }
    ) {
        session.key()?;
    }
    ctx.public_key()?;
    let diagnostics = match &operation {
        Operation::Verify { diagnostics, .. } => diagnostics.clone(),
        _ => None,
    };
    if let Err(error) = execute(operation, session).await {
        if let Some(path) = diagnostics {
            let body = match error.downcast_ref::<Evidence>() {
                Some(evidence) => to_vec(evidence)?,
                None => error.to_string().into_bytes(),
            };
            seal_diagnostic(session, &path, &body).map_err(|_| "验收失败，无法保存加密诊断")?;
        }
        return Err("无法核实原验收快照、归档或 24 小时窗口，材料不可恢复时请重新构建".into());
    }
    Ok(())
}
