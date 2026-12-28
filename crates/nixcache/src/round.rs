//! 先验证各平台的独立回执，再对全部有效路径作一次不可拆分的合并。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fs::read_to_string,
    path::{Path, PathBuf},
    result,
};

use clap::Subcommand;
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{StoreHash, SystemArch, retention::Isolation, timestamp, validate_store_path};
use nixcache_ghcr::{ContentDigest, OciClient, ReqwestTransport, create_tokio_reqwest_client};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, from_str, to_vec};
use time::{Duration, UtcDateTime};

use crate::{
    artifact::{Purpose, open_receipt, open_round, seal_round},
    cli::ReadArgs,
    env::Env,
    init::check_scheduling,
    nix::{CaptureMode, exporter::ExportedStorePath, official},
    production::{Prepared, Production, isolated},
    receipt::{Submission, check_content, content, trust},
    snapshot::{Reason, cache::official_archives},
};

type Result<T> = result::Result<T, Box<dyn Error>>;
type Registry = OciClient<ReqwestTransport>;
// 核实归档只取默认 16 路 OCI 缓冲读取预算的一半，预留同量余地给并发读取与核对。
pub(crate) const VERIFY_CONCURRENCY: usize = 8;

#[derive(Debug, Subcommand)]
pub enum Publication {
    /// 在不可变层全部就绪后生成加密计划，不切换生产入口
    Prepare {
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
        #[arg(long)]
        receipts_dir: PathBuf,
        #[arg(long)]
        round: u64,
        #[arg(long)]
        reason: Reason,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 只在本次准备计划的尝试提交
    Commit {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: u64,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 按原生产清单摘要只读核实提交，补齐发布记录
    Recover {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: u64,
        #[command(flatten)]
        target: ReadArgs,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenReceipt {
    pub(crate) attempt: u64,
    pub(crate) body: String,
    pub(crate) digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Round {
    pub(crate) repo: String,
    pub(crate) run: u64,
    pub(crate) attempt: u64,
    pub(crate) input: String,
    pub(crate) receipts: BTreeMap<String, FrozenReceipt>,
    pub(crate) failed: bool,
}

/// 计划和发布记录使用不同的认证用途，正文逐字节相同。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pub(crate) round: Round,
    pub(crate) prepared: Prepared,
    pub(crate) expected: BTreeSet<String>,
    pub(crate) selection: BTreeMap<String, u64>,
    pub(crate) source_ref: Option<String>,
    pub(crate) reason: Reason,
    pub(crate) official: BTreeMap<StoreHash, String>,
    publisher: u64,
}

pub(crate) fn digest(body: &str) -> String {
    ContentDigest::from_bytes(body.as_bytes()).to_string()
}

fn selection(round: u64) -> Result<(BTreeSet<String>, BTreeMap<String, u64>)> {
    let systems = Env::get("NIXCACHE_EXPECT_SYSTEMS").ok_or("缺少预期平台")?;
    let mut expected = BTreeSet::new();
    for system in systems.split(',') {
        if SystemArch::parse_strict(system)?.as_str() != system
            || !expected.insert(system.to_owned())
        {
            return Err("无效或重复平台".into());
        }
    }
    let attempts: BTreeMap<String, u64> =
        from_str(&Env::get("NIXCACHE_RECEIPT_ATTEMPTS").ok_or("缺少回执来源")?)?;
    if attempts.is_empty()
        || attempts
            .iter()
            .any(|(name, n)| !expected.contains(name) || *n == 0 || *n > round)
    {
        return Err("缺少有效回执来源".into());
    }
    Ok((expected, attempts))
}

impl Round {
    pub(crate) fn has_current_receipt(&self) -> bool {
        self.receipts
            .values()
            .any(|receipt| receipt.attempt == self.attempt)
    }

    pub(crate) fn submission(
        &self,
        system: &str,
        attempt: u64,
        body: &str,
        key: &str,
    ) -> Result<Submission> {
        let submission: Submission = from_str(body)?;
        submission.validate(key)?;
        let capture = &submission.capture;
        let receipt = &submission.receipt;
        let origin = receipt.origin.as_ref().ok_or("缺少来源")?;
        if receipt.repo != self.repo
            || receipt.system.as_str() != system
            || capture.input.as_ref() != Some(&self.input)
            || capture.attempt != Some(attempt)
            || origin.run_attempt != Some(attempt)
            || origin.run_id != Some(self.run)
            || attempt == 0
            || attempt > self.attempt
            || capture.build_json_mode != Some(CaptureMode::BuildClosure)
            || capture.probe.is_none()
            || capture.private.values().any(|candidate| {
                candidate.staged
                    && (candidate.entry.system != Some(receipt.system)
                        || candidate.entry.origin != receipt.origin)
            })
        {
            return Err("回执来源、范围或平台不符".into());
        }
        Ok(submission)
    }

    async fn receive(
        &self,
        dir: &Path,
        system: &str,
        attempt: u64,
        oci: &Registry,
        key: &str,
        production: &Production,
    ) -> Result<(String, Submission)> {
        let path = dir.join(format!("receipt-{system}.enc"));
        let body = open_receipt(&path, system, attempt, &self.input)?;
        let submission = self.submission(system, attempt, &body, key)?;
        let issued = timestamp::parse(&submission.receipt.timestamp).ok_or("无效回执时间")?;
        let now = UtcDateTime::now();
        if now < issued || now - issued >= Duration::days(2) {
            return Err("回执已过期".into());
        }
        let private = &submission.capture.private;
        for (hash, candidate) in private {
            if oci.paths().verify(&candidate.entry, key)? != *hash
                || (!candidate.staged && !production.entries.contains_key(hash))
            {
                return Err("受控清单不符".into());
            }
        }
        if attempt != Env::parse::<u64, _>("GITHUB_RUN_ATTEMPT").ok_or("缺少发布尝试")? {
            // 跨尝试重新核对每条路径的原始清单，按压缩摘要去重查询正文。
            let mut blobs = HashMap::new();
            for candidate in private.values() {
                let entry = &candidate.entry;
                let size = entry.narinfo_meta.file_size.ok_or("缺少压缩大小")?;
                if blobs
                    .insert(&entry.nar_digest, size)
                    .is_some_and(|prior| prior != size)
                {
                    return Err("共享归档大小冲突".into());
                }
            }
            stream::iter(private)
                .map(|(hash, candidate)| async move {
                    if !oci
                        .paths()
                        .present(
                            hash,
                            &candidate.entry.nar_digest,
                            &candidate.manifest_digest,
                            key,
                        )
                        .await?
                    {
                        return Err("原回执受控清单缺失".into());
                    }
                    Ok::<_, Box<dyn Error>>(())
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .try_collect::<Vec<_>>()
                .await?;
            stream::iter(blobs)
                .map(|(digest, size)| async move {
                    if oci.blobs().head_size(digest.as_str()).await? != Some(size) {
                        return Err("原回执正文缺失或大小不符".into());
                    }
                    Ok::<_, Box<dyn Error>>(())
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .try_collect::<Vec<_>>()
                .await?;
        }
        Ok((body, submission))
    }
}

async fn prepare(
    oci: &Registry,
    input: &Path,
    dir: &Path,
    attempt: u64,
    reason: Reason,
    key: &str,
) -> Result<Plan> {
    let (expected, selection) = selection(attempt)?;
    let mut round = Round {
        run: Env::parse("GITHUB_RUN_ID").ok_or("缺少运行编号")?,
        repo: oci.repo().into(),
        attempt,
        input: read_to_string(input)?,
        receipts: BTreeMap::new(),
        failed: false,
    };
    if round.input.trim().is_empty() {
        return Err("构建输入为空".into());
    }
    let production = Production::load(oci, key, None).await?;
    let mut probes = HashSet::new();
    let mut incoming = HashMap::new();
    let mut uploads = BTreeMap::new();
    let mut observed = HashSet::new();
    let mut proofs = BTreeMap::new();
    let mut runtime = BTreeSet::new();
    let mut received = Vec::new();
    for (system, &source) in &selection {
        let Ok((body, submission)) = round
            .receive(dir, system, source, oci, key, &production)
            .await
        else {
            round.failed = true;
            eprintln!("{system} 回执缺失或核验失败，已排除此平台");
            continue;
        };
        // 先检查所有有效回执的内容。隔离不能掩盖同一路径的冲突。
        for item in &submission.capture.paths {
            let hash = validate_store_path(&item.path)?;
            let message = content(item)?;
            check_content(&mut incoming, &hash, &message)?;
            if production
                .entries
                .get(&hash)
                .is_some_and(|entry| entry.fingerprint().as_ref() != Some(&message))
                || production
                    .ledger
                    .missing_content
                    .get(&hash)
                    .is_some_and(|proof| proof.fingerprint != message)
            {
                return Err("生产内容与回执冲突".into());
            }
        }
        received.push((system, source, body, submission));
    }
    // 先采纳本轮修复候选。旧件只能跟随核实可恢复的路径，不能用隔离前的上传授权解除隔离。
    received.sort_by_key(|(_, source, _, _)| *source != attempt);
    let mut remaining = None;
    for (system, source, body, submission) in received {
        let capture = submission.capture;
        if source != attempt {
            if remaining.is_none() {
                remaining = Some(remaining_isolation(&production, &uploads)?);
            }
            if let Some(hidden) = &remaining
                && capture.paths.iter().any(|item| {
                    validate_store_path(&item.path).is_ok_and(|hash| hidden.contains(&hash))
                })
            {
                round.failed = true;
                eprintln!("{system} 原回执包含仍隔离的路径，已排除此平台");
                continue;
            }
        }
        if !probes.insert(capture.probe.ok_or("缺少探针")?) {
            return Err("验收探针重复".into());
        }
        for path in capture.runtime {
            runtime.insert(validate_store_path(&path)?);
        }
        for item in capture.paths {
            let hash = validate_store_path(&item.path)?;
            if production.entries.contains_key(&hash) {
                observed.insert(hash.clone());
            }
            if !capture.private.contains_key(&hash) {
                proofs.insert(
                    hash.clone(),
                    official::local(&item, &incoming[&hash]).ok_or("缺少官方证明")?,
                );
            }
        }
        for (hash, candidate) in capture.private {
            observed.insert(hash.clone());
            if candidate.staged {
                uploads.entry(hash.clone()).or_insert(ExportedStorePath {
                    store_hash: hash,
                    manifest_digest: candidate.manifest_digest,
                    file_size: candidate
                        .entry
                        .narinfo_meta
                        .file_size
                        .ok_or("缺少压缩大小")?,
                    index_entry: candidate.entry,
                });
            }
        }
        round.receipts.insert(
            system.clone(),
            FrozenReceipt {
                attempt: source,
                digest: digest(&body),
                body,
            },
        );
    }
    if !round.has_current_receipt() {
        return Err("本轮缺少有效新回执，保留原快照".into());
    }
    let reason = if production.entries.is_empty() && !reason.full() {
        Reason::Bootstrap
    } else {
        reason
    };
    let official = if reason.full() {
        runtime.retain(|hash| !observed.contains(hash));
        official_archives(&runtime).await?
    } else {
        BTreeMap::new()
    };
    let prepared = production
        .prepare(
            oci,
            uploads.into_values().collect(),
            &observed,
            proofs.into_values().collect(),
        )
        .await?;
    Ok(Plan {
        prepared,
        round,
        reason,
        official,
        expected,
        selection,
        publisher: Env::parse("GITHUB_RUN_ATTEMPT").ok_or("缺少发布尝试")?,
        source_ref: Env::get("NIXCACHE_SOURCE_REF"),
    })
}

// 仅预测旧回执能否参与。实际解除隔离仍须由 Production 复核清单、正文和完整引用图。
fn remaining_isolation(
    production: &Production,
    uploads: &BTreeMap<StoreHash, ExportedStorePath>,
) -> Result<HashSet<StoreHash>> {
    let mut ledger = production.ledger.clone();
    let mut restored = HashSet::new();
    for (hash, upload) in uploads {
        if ledger.unverified.remove(hash) {
            ledger
                .unresolved
                .remove(&upload.index_entry.narinfo_meta.store_path);
        }
        if matches!(
            ledger.isolated.get(hash),
            Some(Isolation::Archive | Isolation::Manifest)
        ) {
            ledger.isolated.remove(hash);
            restored.insert(&upload.index_entry.nar_digest);
        }
    }
    ledger.isolated.retain(|hash, reason| {
        *reason != Isolation::Archive || !restored.contains(&production.entries[hash].nar_digest)
    });
    Ok(isolated(&production.entries, &ledger)?)
}

async fn execute(operation: Publication) -> Result<()> {
    let (round, target) = match &operation {
        Publication::Prepare { round, target, .. }
        | Publication::Commit { round, target, .. }
        | Publication::Recover { round, target, .. } => (*round, target),
    };
    let current = Env::parse("GITHUB_RUN_ATTEMPT").ok_or("缺少当前尝试")?;
    if Env::get("GITHUB_ACTIONS").as_deref() != Some("true") || round == 0 || round > current {
        return Err("发布环境或构建轮次不符".into());
    }
    let (repo, registry, credentials) = target.oci.authenticated(&target.auth).await?;
    if Env::get("NIXCACHE_REPO").is_none_or(|r| !repo.eq_ignore_ascii_case(&r)) {
        return Err("目标仓库不符".into());
    }
    let recover = matches!(operation, Publication::Recover { .. });
    let oci =
        create_tokio_reqwest_client(&registry, &repo, credentials, !recover, Default::default())?;
    check_scheduling(&oci).await?;
    let key = trust(None).await?;
    match &operation {
        Publication::Prepare {
            input_id_file,
            receipts_dir,
            reason,
            ..
        } => {
            let plan = prepare(&oci, input_id_file, receipts_dir, round, *reason, &key).await?;
            plan.validate().await?;
            seal_round(&target.output, Purpose::Plan, round, &to_vec(&plan)?)?;
        }
        Publication::Commit { input, .. } | Publication::Recover { input, .. } => {
            let raw = open_round(input, Purpose::Plan, round)?;
            let plan: Plan = from_slice(&raw)?;
            if (!recover && plan.publisher != current)
                || plan.publisher > current
                || plan.round.attempt != round
                || plan.round.repo != repo
                || plan.prepared.digest != digest(&plan.prepared.body)
                || {
                    let (expected, selected) = selection(round)?;
                    expected != plan.expected || selected != plan.selection
                }
            {
                return Err("发布计划与本次运行不符".into());
            }
            plan.validate().await?;
            // 即使提交请求的响应丢失，也只允许按计划摘要读取原字节，绝不重放 PUT。
            if recover || plan.prepared.commit(&oci).await.is_err() {
                let prepared = &plan.prepared;
                let Some((body, actual)) =
                    oci.manifests().get_with_digest(&prepared.digest).await?
                else {
                    return Err("无法确认原清单已提交，禁止重新发布".into());
                };
                if actual != prepared.digest || body != prepared.body {
                    return Err("原清单内容不符".into());
                }
                let digest = ContentDigest::parse(&actual)?;
                let published = Production::load(&oci, &key, Some(&digest)).await?;
                for (hash, entry) in &prepared.selected {
                    if published.entries.get(hash).map(AsRef::as_ref) != Some(entry) {
                        return Err("原清单所选归档不符".into());
                    }
                }
            }
            seal_round(&target.output, Purpose::Snapshot, round, &raw)?;
        }
    }
    Ok(())
}

pub async fn run(operation: Publication) -> Result<()> {
    execute(operation)
        .await
        .map_err(|_| "无法核实发布计划、回执或生产快照，已停止发布".into())
}
