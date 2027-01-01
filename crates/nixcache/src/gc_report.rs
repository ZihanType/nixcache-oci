//! GC 的机器事件、人类日志和 Summary 共用同一份记录；数量与实际删除请求分开核算。
use std::{
    collections::HashMap,
    env,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use error2::prelude::*;
use nixcache_core::{NarDigest, cli_result, json::json_error, public_warning};
use serde::Serialize;
use serde_json::to_string;

use crate::{
    artifact::{Purpose, Run, deliver_as},
    cli::{GcDelivery, GcReportFormat},
    display::{Unit, capacity},
    error::{BuilderError, builder_error},
    stage::append,
};

pub(crate) struct GcReport {
    human: bool,
    sealed: bool,
    file: Option<File>,
    events: Vec<Event>,
    audit_failed: bool,
}

impl GcReport {
    pub(crate) fn new(format: GcReportFormat, path: Option<&Path>) -> io::Result<Self> {
        let file = path.map(File::create).transpose()?;
        Ok(Self {
            human: format == GcReportFormat::Human,
            sealed: false,
            file,
            events: Vec::new(),
            audit_failed: false,
        })
    }

    pub(crate) fn encrypted() -> Self {
        Self {
            human: false,
            sealed: true,
            file: None,
            events: Vec::new(),
            audit_failed: false,
        }
    }

    pub(crate) fn emit(&mut self, event: Event) {
        if self.sealed {
            self.events.push(event);
            return;
        }
        let line = event.line();
        if line.is_err() {
            self.audit_failed = true;
        }
        if let Some(file) = &mut self.file
            && let Ok(line) = &line
            && writeln!(file, "{line}")
                .and_then(|()| file.flush())
                .is_err()
        {
            self.audit_failed = true;
        }
        if self.human {
            for line in human_lines(&event) {
                cli_result!("{line}");
            }
        } else if let Ok(line) = line {
            cli_result!("{line}");
        }
        self.events.push(event);
    }

    pub(crate) fn deliver(
        &self,
        session: &Run<'_>,
        destination: &GcDelivery,
    ) -> Result<(), BuilderError> {
        let mut body = String::new();
        for event in &self.events {
            body.push_str(
                &event
                    .line()
                    .context(json_error::Encode2)
                    .context(builder_error::Json2)?,
            );
            body.push('\n');
        }
        deliver_as(session, Purpose::Gc, &destination.report, body.as_bytes())
            .context(builder_error::Artifact2)?;
        append(
            &destination.output,
            &format!("report-file={}\n", destination.report.display()),
        )
        .attach()?;
        append(&destination.summary, &self.public_summary()).attach()
    }

    fn public_summary(&self) -> String {
        match self.events.last() {
            Some(Event::Plan {
                dry_run: true,
                expired_paths,
                candidate_nar_versions,
                candidate_snapshots,
                ..
            }) => format!(
                "试运行，计划移除 {} 条路径，候选清单 {candidate_nar_versions} 个，历史快照 {candidate_snapshots} 个\n",
                expired_paths.len()
            ),
            Some(Event::Finished {
                deleted_snapshots,
                deleted_nar_versions,
                already_absent_nar_versions,
                pending_nar_versions,
                deleted_stored_bytes,
                ..
            }) => format!(
                "删除历史快照 {deleted_snapshots}，路径清单 {deleted_nar_versions}，此前已不存在 {already_absent_nar_versions}，待回收 {pending_nar_versions}，涉及去重归档字节 {deleted_stored_bytes}\n"
            ),
            _ => "回收尚未完成，最终删除数量和待处理数量未确认。\n".into(),
        }
    }

    pub(crate) fn finish(&self, success: bool) {
        if self.audit_failed {
            public_warning!("GC 审计文件写入不完整，请以已确认的日志和结果为准。");
        }
        if !self.human {
            return;
        }
        if !success {
            cli_result!("[GC] 本轮未完成，已发出的成功删除请求见上文；最终待处理数量尚未确认。");
        }
        if let Some(path) = env::var_os("GITHUB_STEP_SUMMARY") {
            let summary = render_summary(&self.events, success && !self.audit_failed);
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = file.write_all(summary.as_bytes());
            }
        }
    }
}

pub(crate) fn format_size(bytes: u128) -> String {
    if bytes == 0 {
        return "0 KB".into();
    }
    if bytes < 1024 {
        return capacity(bytes, Unit::SubKiB, "KB");
    }
    for (unit, label) in [
        (Unit::KiB, "KB"),
        (Unit::MiB, "MB"),
        (Unit::GiB, "GB"),
        (Unit::TiB, "TB"),
    ] {
        if unit.fits(bytes) {
            return capacity(bytes, unit, label);
        }
    }
    capacity(bytes, Unit::PiB, "PB")
}

fn safe(value: &str) -> String {
    value.replace(['\n', '\r', '\t'], " ")
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExpiredPath {
    pub store_path: String,
    pub nar_digest: NarDigest,
    pub stored_bytes: Option<u64>,
    pub shared: bool,
}

#[derive(Clone, Copy, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Status {
    AlreadyAbsent,
    Deleted,
}

#[derive(Serialize)]
#[serde(
    tag = "event",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Event {
    Started {
        retention_days: u64,
        snapshot_retention_days: u64,
        dry_run: bool,
    },
    IndexCommitted {
        expired_entries: usize,
    },
    NarResult {
        status: Status,
        nar_digest: NarDigest,
        manifest_digest: NarDigest,
        stored_bytes: u64,
        store_paths: Vec<String>,
    },
    SnapshotResult {
        status: Status,
        manifest_digest: NarDigest,
    },
    #[serde(untagged)]
    Plan {
        retention_days: u64,
        snapshot_retention_days: u64,
        dry_run: bool,
        expired_paths: Vec<ExpiredPath>,
        candidate_nar_versions: usize,
        eligible_compressed_bytes: u128,
        candidate_snapshots: usize,
        max_deletions: usize,
    },
    #[serde(untagged)]
    Finished {
        deleted_nar_versions: usize,
        already_absent_nar_versions: usize,
        pending_nar_versions: usize,
        deleted_stored_bytes: u128,
        deleted_snapshots: usize,
        pending_snapshots: usize,
    },
}

impl Event {
    fn line(&self) -> Result<String, serde_json::Error> {
        // 计划数量从明细派生，避免审计附件和终端显示不同的条数。
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Plan<'a> {
            #[serde(flatten)]
            event: &'a Event,
            policy: &'static str,
            expired_entries: usize,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Finished<'a> {
            #[serde(flatten)]
            event: &'a Event,
            physical_space_reclamation: &'static str,
        }
        match self {
            Self::Plan { expired_paths, .. } => to_string(&Plan {
                event: self,
                policy: "last-uploaded",
                expired_entries: expired_paths.len(),
            }),
            Self::Finished { .. } => to_string(&Finished {
                event: self,
                physical_space_reclamation: "registry-controlled",
            }),
            Self::Started { .. }
            | Self::IndexCommitted { .. }
            | Self::NarResult { .. }
            | Self::SnapshotResult { .. } => to_string(self),
        }
    }
}

fn size(value: Option<u64>) -> String {
    value
        .map(u128::from)
        .map(format_size)
        .unwrap_or_else(|| "未知".into())
}

fn unique_size<'a>(items: impl Iterator<Item = (&'a NarDigest, Option<u64>)>) -> String {
    let sizes: HashMap<_, _> = items.collect();
    let Some(known) = sizes
        .values()
        .flatten()
        .copied()
        .map(u128::from)
        .try_fold(0u128, u128::checked_add)
    else {
        return "归档大小合计溢出".into();
    };
    if sizes.values().any(Option::is_none) {
        format!("至少 {}（部分未知）", format_size(known))
    } else {
        format_size(known)
    }
}

fn archive(row: &ExpiredPath) -> (&NarDigest, Option<u64>) {
    (&row.nar_digest, row.stored_bytes)
}

fn human_lines(event: &Event) -> Vec<String> {
    let mut lines = Vec::new();
    match event {
        Event::Started {
            retention_days,
            snapshot_retention_days,
            dry_run,
        } => lines.push(format!(
            "[GC] 产物保留 {retention_days} 天，历史快照保留 {snapshot_retention_days} 天，{}",
            if *dry_run {
                "试运行"
            } else {
                "正式执行"
            }
        )),
        Event::Plan {
            expired_paths,
            candidate_nar_versions,
            eligible_compressed_bytes,
            max_deletions,
            ..
        } => {
            lines.push(format!(
                "[GC] 计划退出索引：{} 条路径，涉及去重归档 {}",
                expired_paths.len(),
                unique_size(expired_paths.iter().map(archive))
            ));
            for row in expired_paths {
                lines.push(format!(
                    "  {} | 关联归档 {} | {} | {}",
                    safe(&row.store_path),
                    size(row.stored_bytes),
                    row.nar_digest,
                    if row.shared {
                        "仍被保留条目共享"
                    } else {
                        "退出索引后待删除"
                    }
                ));
            }
            if expired_paths.is_empty() {
                lines.push("[GC] 无过期路径。".into());
            }
            lines.push(format!(
                "[GC] 候选无引用 NAR：{candidate_nar_versions} 个，记录的归档大小 {}，本轮上限 {max_deletions} 个",
                format_size(*eligible_compressed_bytes)
            ));
        }
        Event::IndexCommitted { expired_entries } => lines.push(format!(
            "[GC] 索引提交完成：{expired_entries} 条路径已退出。"
        )),
        Event::NarResult {
            status,
            nar_digest,
            stored_bytes,
            store_paths,
            ..
        } => {
            let status = match status {
                Status::Deleted => "版本删除请求成功",
                Status::AlreadyAbsent => "版本此前已不存在，本次不重复计算删除量",
            };
            lines.push(format!(
                "[GC] {nar_digest} | {status} | 记录的归档大小 {}",
                format_size(u128::from(*stored_bytes))
            ));
            for path in store_paths {
                lines.push(format!("  关联路径：{}", safe(path)));
            }
        }
        Event::SnapshotResult { .. } => {}
        Event::Finished {
            deleted_nar_versions,
            deleted_stored_bytes,
            already_absent_nar_versions,
            pending_nar_versions,
            ..
        } => {
            lines.push(format!(
                "[GC] 已确认删除 NAR 版本：{deleted_nar_versions} 个，对应归档 {}",
                format_size(*deleted_stored_bytes)
            ));
            lines.push(format!(
                "[GC] 此前已不存在：{already_absent_nar_versions} 个，待后续处理：{pending_nar_versions} 个"
            ));
            lines.push("[GC] 归档按 GHCR 保存形式计量并去重，版本删除成功不等于物理空间立即释放，不含清单及服务端后台保留。".into());
        }
    }
    lines
}

fn render_summary(events: &[Event], success: bool) -> String {
    let plan = events
        .iter()
        .find(|event| matches!(event, Event::Plan { .. }));
    let result = events
        .iter()
        .find(|event| matches!(event, Event::Finished { .. }));
    let committed = events
        .iter()
        .any(|event| matches!(event, Event::IndexCommitted { .. }));
    let dry = matches!(plan, Some(Event::Plan { dry_run: true, .. }));
    let mut out = format!(
        "\n## GC 路径与归档回收\n\n状态：**{}**。\n\n",
        if !success {
            "未完整结束"
        } else if dry {
            "试运行，未执行删除"
        } else {
            "完成"
        }
    );
    let Some(Event::Plan {
        retention_days,
        snapshot_retention_days,
        expired_paths,
        ..
    }) = plan
    else {
        out.push_str("尚未形成完整回收计划。\n");
        return out;
    };
    let deleted_requests: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let Event::NarResult {
                status: Status::Deleted,
                nar_digest,
                stored_bytes,
                ..
            } = event
            {
                Some((nar_digest, Some(*stored_bytes)))
            } else {
                None
            }
        })
        .collect();
    let shared = expired_paths.iter().filter(|row| row.shared);
    out.push_str("|项目|结果|\n|---|---:|\n");
    out.push_str(&format!("|产物保留期限|{} 天|\n|历史快照保留期限|{} 天|\n|{}路径|{} 条|\n|这些路径涉及的去重归档|{}|\n|其中仍被共享引用的归档|{}|\n", retention_days,snapshot_retention_days, if committed {"已退出索引的"} else {"计划退出索引的"}, expired_paths.len(), unique_size(expired_paths.iter().map(archive)), unique_size(shared.map(archive))));
    if let Some(Event::Finished {
        deleted_nar_versions,
        deleted_stored_bytes,
        already_absent_nar_versions,
        pending_nar_versions,
        ..
    }) = result
    {
        out.push_str(&format!("|已确认删除 NAR 版本|{} 个|\n|对应归档存储大小|{}|\n|此前已不存在，本次不重复计算|{} 个|\n|待后续批次处理|{} 个|\n", deleted_nar_versions, format_size(*deleted_stored_bytes), already_absent_nar_versions,pending_nar_versions));
    } else if dry {
        out.push_str("|实际删除 NAR 版本|0 个|\n|本次归档删除量|0 KB|\n");
    } else {
        out.push_str(&format!(
            "|已成功发出删除请求|{} 个|\n|请求对应归档大小|{}|\n|最终删除及待处理数量|尚未确认|\n",
            deleted_requests.len(),
            unique_size(deleted_requests.iter().copied())
        ));
    }
    // GitHub 步骤摘要只展示汇总。路径、归档摘要和清单摘要只写本地输出及审计附件。
    out.push_str("\n路径退出索引、NAR 版本删除和 GHCR 物理空间回收是三个不同结果。大小按 GHCR 保存形式、以内容摘要去重，KB/MB/GB 按 1024 进位。本报告不含清单及后台保留，不承诺即时释放空间。\n");
    out
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use nixcache_core::json::from_str;
    use serde::Deserialize;

    use super::*;

    fn digest(n: u64) -> NarDigest {
        NarDigest::new_sha256(&format!("{n:064x}")).unwrap()
    }

    fn plan(expired_paths: Vec<ExpiredPath>, candidates: usize) -> Event {
        Event::Plan {
            retention_days: 3,
            snapshot_retention_days: 7,
            expired_paths,
            candidate_nar_versions: candidates,
            eligible_compressed_bytes: 0,
            max_deletions: 100,
            dry_run: false,
            candidate_snapshots: 0,
        }
    }

    #[test]
    fn public_summary_keeps_exact_bytes_and_never_contains_private_paths() {
        let mut report = GcReport::new(GcReportFormat::Human, None).unwrap();
        report.events.push(plan(
            vec![ExpiredPath {
                store_path: "/nix/store/private".into(),
                nar_digest: digest(1),
                stored_bytes: Some(42),
                shared: false,
            }],
            1,
        ));
        assert!(report.public_summary().contains("未确认"));
        if let Some(Event::Plan { dry_run, .. }) = report.events.last_mut() {
            *dry_run = true;
        }
        let text = report.public_summary();
        assert!(
            text.contains("计划移除 1 条路径")
                && !text.contains("private")
                && !text.contains("sha256")
        );
        report.events.push(Event::Finished {
            deleted_nar_versions: 1,
            already_absent_nar_versions: 2,
            pending_nar_versions: 3,
            deleted_stored_bytes: u128::MAX,
            deleted_snapshots: 4,
            pending_snapshots: 0,
        });
        assert!(report.public_summary().contains(&u128::MAX.to_string()));
    }

    #[test]
    fn unique_bytes_can_exceed_one_archive_length() {
        let a = digest(1);
        let b = digest(2);
        let sizes = [(&a, Some(u64::MAX)), (&b, Some(1)), (&b, Some(1))];
        assert_eq!(unique_size(sizes.into_iter()), "16384.00 PB");
    }

    #[test]
    fn size_units_promote_after_rounding_and_never_use_raw_counts() {
        for (size, expected) in [
            (0, "0 KB"),
            (1, "0.001 KB"),
            (1024, "1.00 KB"),
            (1_048_576u128.checked_sub(1).unwrap(), "1.00 MB"),
            ((1 << 30), "1.00 GB"),
        ] {
            assert_eq!(format_size(size), expected);
        }
    }

    #[test]
    fn shared_paths_are_deduplicated_and_removed_paths_are_not_claimed_before_commit() {
        let plan = plan(
            ["/nix/store/a", "/nix/store/b"]
                .into_iter()
                .map(|path| ExpiredPath {
                    store_path: path.into(),
                    nar_digest: digest(1),
                    stored_bytes: Some(1024),
                    shared: true,
                })
                .collect(),
            0,
        );
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Audit {
            expired_entries: usize,
            candidate_nar_versions: usize,
        }
        let audit: Audit = from_str(&plan.line().unwrap()).unwrap();
        assert_eq!(
            (audit.expired_entries, audit.candidate_nar_versions),
            (2, 0)
        );
        let summary = render_summary(from_ref(&plan), false);
        assert!(summary.contains("计划退出索引的"));
        assert!(!summary.contains("/nix/store/"));
        assert!(!summary.contains("sha256:"));
        assert!(plan.line().unwrap().contains("/nix/store/"));
        assert!(summary.contains("|这些路径涉及的去重归档|1.00 KB|"));
        assert!(summary.contains("尚未确认"));
        assert!(!summary.contains("已退出索引的"));
        assert!(
            human_lines(&plan)
                .iter()
                .any(|line| line.contains("仍被保留条目共享"))
        );
        let summary = render_summary(
            &[
                plan,
                Event::IndexCommitted { expired_entries: 2 },
                Event::Finished {
                    deleted_nar_versions: 0,
                    deleted_stored_bytes: 0,
                    pending_nar_versions: 0,
                    deleted_snapshots: 0,
                    pending_snapshots: 0,
                    already_absent_nar_versions: 0,
                },
            ],
            true,
        );
        assert!(summary.contains("已退出索引的"));
        assert!(summary.contains("|对应归档存储大小|0 KB|"));
    }

    #[test]
    fn absent_versions_and_partial_failures_never_fake_reclaimed_space() {
        let result = |id, status, stored_bytes| Event::NarResult {
            status,
            nar_digest: digest(id),
            manifest_digest: digest(id.checked_add(2).unwrap()),
            stored_bytes,
            store_paths: vec![format!("/nix/store/{id}")],
        };
        let summary = render_summary(
            &[
                plan(Vec::new(), 2),
                result(1, Status::Deleted, 1024),
                result(2, Status::AlreadyAbsent, 4096),
            ],
            false,
        );
        assert!(summary.contains("未完整结束"));
        assert!(!summary.contains("/nix/store/"));
        assert!(!summary.contains("sha256:"));
        assert!(summary.contains("|已成功发出删除请求|1 个|"));
        assert!(summary.contains("|请求对应归档大小|1.00 KB|"));
        assert!(!summary.contains("5.00 KB"));
    }
}
