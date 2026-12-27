//! 冻结后的验收来源是经过附件认证、D1 摘要和逐路径签名核对的原始回执。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fs,
    path::{Path, PathBuf},
    result,
    time::Instant,
};

pub(crate) mod archives;
pub(crate) mod cache;
mod checks;
mod repair;

use clap::{Subcommand, ValueEnum};
use nixcache_core::{
    NarDigest, NarInfo, StoreHash, SystemArch, metadata::BuildIdentity, validate_store_path,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_slice, from_str, json, to_vec};

use self::{
    archives::{Downloads, Selection},
    checks::{Evidence, ManagedArchive},
};
use crate::{
    artifact::{open_snapshot, seal_diagnostic, seal_snapshot},
    env::Env,
    init::check_private_package,
    metadata::{MaintenanceClient, MetadataClient},
    nix::CaptureMode,
    options::{AuthTokenArgs, OciTargetArgs},
    receipt::{Submission, check_content, content, fingerprint, official_signature, trust},
    round::Round,
};

type Result<T> = result::Result<T, Box<dyn Error>>;

#[derive(Debug, Subcommand)]
pub enum Operation {
    /// 冻结已续期的轮次，保存独立加密的验收附件
    Freeze {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        reason: Reason,
        /// 所有预期平台。无完整回执的仍算入整轮失败判定
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,
    },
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
    Retries,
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
    fn full(self) -> bool {
        !matches!(self, Self::Regular | Self::Covered)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Materials {
    round: Round,
    source_ref: Option<String>,
    expected: BTreeSet<String>,
    reason: Reason,
    // 完整验收还要固定官方路径的压缩归档身份，重试不能重新选择 narinfo。
    official: BTreeMap<StoreHash, String>,
}

struct Snapshot {
    key: String,
    full: bool,
    downloads: Downloads,
    archives: BTreeMap<NarDigest, ManagedArchive>,
    submissions: Vec<Submission>,
    official: HashMap<StoreHash, NarInfo>,
    stats: Value,
    evidence: Evidence,
}

impl Materials {
    async fn check(mut self, output: Option<&Path>, repair: Option<&Evidence>) -> Result<Snapshot> {
        let freeze = output.is_some();
        let round = &self.round;
        let metadata = MetadataClient::from_input(round.input.as_bytes(), self.source_ref.clone())?;
        let id = metadata.identity();
        if id.repo != round.repo
            || round.run == 0
            || round.run != repair.map_or(id.run_id.parse()?, |e| e.run)
            || round.attempt == 0
            || round.attempt > repair.map_or(id.run_attempt.parse()?, |e| e.round)
            || (freeze && round.attempt.to_string() != id.run_attempt)
            || round.renewed_at <= 0
            || round.receipts.is_empty()
            || round.receipts.keys().ne(round.attempts.keys())
            || self
                .expected
                .iter()
                .any(|s| !SystemArch::from(s.as_str()).is_known())
        {
            return Err("轮次、来源或平台不符".into());
        }
        let key = trust(None).await?;
        let mut entries = HashMap::new();
        let mut archives = BTreeMap::new();
        let mut private_paths = 0;
        let mut incoming = HashMap::new();
        let mut sources = HashMap::new();
        let mut probes = HashSet::new();
        let mut submissions = Vec::new();
        for (system, body) in &round.receipts {
            let submission: Submission = from_str(body)?;
            submission.validate(&key)?;
            let receipt = &submission.receipt;
            let capture = &submission.capture;
            let attempt = round.attempts[system];
            if !self.expected.contains(system)
                || attempt == 0
                || attempt > round.attempt
                || capture.attempt != Some(attempt)
                || capture.input.as_ref() != Some(&round.input)
                || receipt.origin.as_ref().and_then(|o| o.run_id) != Some(round.run)
                || receipt.origin.as_ref().and_then(|o| o.run_attempt) != Some(attempt)
                || receipt.system.as_str() != system
                || receipt.repo != round.repo
                || capture.build_json_mode != Some(CaptureMode::BuildClosure)
                || !probes.insert(capture.probe.clone().ok_or("缺少验收探针")?)
            {
                return Err("回执来源或探针不符".into());
            }
            for item in &capture.paths {
                let hash = validate_store_path(&item.path)?;
                check_content(&mut incoming, &hash, &content(item)?)?;
                let private = capture.private.contains_key(&hash);
                if sources
                    .insert(hash, private)
                    .is_some_and(|was| was != private)
                {
                    return Err("不同平台对同一路径指定了不同来源".into());
                }
            }
            private_paths += capture.private.len();
            for (hash, stored) in &capture.private {
                // 同一路径在不同平台的回执可能有不同保留时间，受控清单却必须完全一致。
                let archive = ManagedArchive {
                    compressed_size: stored.entry.narinfo_meta.file_size.ok_or("缺少压缩大小")?,
                    manifest_digest: stored.manifest_digest.clone(),
                };
                let digest = &stored.entry.nar_digest;
                if archives.get(digest).is_some_and(|prior| prior != &archive) {
                    return Err("共享归档大小或受控清单不一致".into());
                }
                archives.insert(digest.clone(), archive);
                if stored.retained_at > round.renewed_at
                    || entries
                        .insert(hash.clone(), stored.entry.clone())
                        .is_some_and(|old| old != stored.entry)
                {
                    return Err("原始私有归档或保留依据不一致".into());
                }
            }
            submissions.push(submission);
        }
        let mut selection = Selection::default();
        for submission in &submissions {
            selection.include(submission)?;
        }
        let full = self.reason.full();
        let downloads = selection.select(&entries, full)?;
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
        if freeze {
            self.official = cache::official_archives(&required).await?;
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
        // 原回执保存完整字节，其他映射使用固定的排序，重交相同材料具有相同摘要。
        let raw = to_vec(&self)?;
        if let Some(output) = output {
            seal_snapshot(output, &raw)?;
        }
        let snapshot_digest = BuildIdentity::input_hash(&raw);
        // 修复身份不申请构建令牌。Worker 在处理修复请求时独立核实原轮次、摘要和窗口。
        let frozen_at = if let Some(evidence) = repair {
            if evidence.snapshot_digest != snapshot_digest || evidence.round != round.attempt {
                return Err("诊断与快照不符".into());
            }
            evidence.frozen_at
        } else {
            metadata
                .snapshot(
                    round.attempt,
                    round.renewed_at,
                    snapshot_digest.clone(),
                    freeze,
                )
                .await?
        };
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
        let level = if full { "full" } else { "light" };
        let stats = json!({
            "reason": self.reason,
            "level": level,
            "round": round.attempt,
            "frozenAt": frozen_at,
            "attempts": round.attempts,
            "platforms": submissions.len(),
            "partialPlatforms": partial,
            "failed": round.failed,
            "peakBytes": peak_bytes,
            "archives": downloads.count(),
            "privatePaths": private_paths,
            "privateCount": archives.len(),
            "dependencyOnly": dependency_only,
            "complete": !round.failed && partial == 0 && submissions.len() == self.expected.len(),
        });
        Ok(Snapshot {
            key,
            full,
            downloads,
            archives,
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
    async fn verify(mut self, auth: AuthTokenArgs, start: Instant) -> Result<Value> {
        let target = OciTargetArgs {
            repo: Env::get("NIXCACHE_REPO"),
        };
        let (repo, registry, credentials) = target.authenticated(&auth).await?;
        let oci =
            create_tokio_reqwest_client(&registry, &repo, credentials, false, Default::default())?;
        check_private_package(&oci).await?;
        self.stats["snapshotMs"] = json!(start.elapsed().as_millis());
        let head = Instant::now();
        self.evidence
            .inspect(&oci, &self.archives, &mut self.stats)
            .await;
        self.stats["headsMs"] = json!(head.elapsed().as_millis());
        self.stats["streamBytes"] = json!(0);
        self.stats["proxyBytes"] = json!(0);
        self.evidence.ensure_clean(&mut self.stats)?;
        let download = Instant::now();
        let bytes = self
            .downloads
            .verify(&oci, |digest, error| {
                self.evidence
                    .download_error(digest, &self.archives[digest], error);
            })
            .await?;
        self.stats["streamBytes"] = json!(bytes);
        self.stats["streamMs"] = json!(download.elapsed().as_millis());
        self.evidence.ensure_clean(&mut self.stats)?;
        let result = cache::recover(
            &self.key,
            &self.submissions,
            self.full,
            self.official,
            oci,
            &mut self.stats,
            |digest, status| {
                self.evidence
                    .blob_error(digest, &self.archives[digest], status)
            },
        )
        .await;
        self.evidence.ensure_clean(&mut self.stats)?;
        result?;
        Ok(self.stats)
    }
}

async fn restore(input: &Path, round: u64) -> Result<Snapshot> {
    let raw = open_snapshot(input, round)?;
    let materials: Materials = from_slice(&raw)?;
    if materials.round.attempt != round {
        return Err("快照轮次不符".into());
    }
    materials.check(None, None).await
}

async fn execute(operation: Operation) -> Result<()> {
    match operation {
        Operation::Freeze {
            input,
            output,
            reason,
            systems,
        } => {
            let expected = systems.iter().cloned().collect::<BTreeSet<_>>();
            if expected.len() != systems.len() {
                return Err("重复平台".into());
            }
            let materials = Materials {
                round: from_slice(&fs::read(input)?)?,
                expected,
                source_ref: Env::get("NIXCACHE_SOURCE_REF"),
                reason,
                official: BTreeMap::new(),
            };
            materials.check(Some(&output), None).await?;
        }
        Operation::Verify {
            input, round, auth, ..
        } => {
            let start = Instant::now();
            let snapshot = restore(&input, round).await?;
            let stats = snapshot.verify(auth, start).await?;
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
                &input,
                &diagnostics,
                source_run,
                source_attempt,
                claim_retry,
                auth,
            )
            .await?;
        }
        Operation::Retries => {
            let repo = Env::get("NIXCACHE_REPO").ok_or("缺少目标仓库")?;
            let retries = MaintenanceClient::new(&repo)?.retries().await?;
            println!("{}", json!(retries));
        }
        Operation::RepairRecovered { auth } => repair::recovered(auth).await?,
        Operation::Restore { input, round } => {
            let snapshot = restore(&input, round).await?;
            println!("{}", snapshot.stats);
        }
    }
    Ok(())
}

pub async fn run(operation: Operation) -> Result<()> {
    let diagnostics = match &operation {
        Operation::Verify { diagnostics, .. } => diagnostics.clone(),
        _ => None,
    };
    if let Err(error) = execute(operation).await {
        if let Some(path) = diagnostics {
            let body = match error.downcast_ref::<Evidence>() {
                Some(evidence) => to_vec(evidence)?,
                None => error.to_string().into_bytes(),
            };
            seal_diagnostic(&path, &body).map_err(|_| "验收失败，无法保存加密诊断")?;
        }
        return Err("无法核实原验收快照、归档或 24 小时窗口，材料不可恢复时请重新构建".into());
    }
    Ok(())
}
