//! GC 的机器事件、人类日志和 Summary 共用同一份记录；数量与实际删除请求分开核算。
use std::{
    collections::HashMap,
    env,
    fs::{File, OpenOptions},
    io::{self, Write, stdout},
    path::Path,
};

use serde_json::Value;

use crate::cli::GcReportFormat;

// 摘要保留前 200 条明细，完整事件写入附件，避免超过 Actions 每步 Summary 的容量。
const SUMMARY_ROWS: usize = 200;

pub(crate) struct GcReport {
    human: bool,
    file: Option<File>,
    events: Vec<Value>,
    audit_failed: bool,
}

impl GcReport {
    pub(crate) fn new(format: GcReportFormat, path: Option<&Path>) -> io::Result<Self> {
        let file = path.map(File::create).transpose()?;
        Ok(Self {
            human: format == GcReportFormat::Human,
            file,
            events: Vec::new(),
            audit_failed: false,
        })
    }

    pub(crate) fn emit(&mut self, event: Value) {
        if let Some(file) = &mut self.file
            && writeln!(file, "{event}")
                .and_then(|()| file.flush())
                .is_err()
        {
            self.audit_failed = true;
        }
        if self.human {
            for line in human_lines(&event) {
                let _ = writeln!(stdout().lock(), "{line}");
            }
        } else {
            let _ = writeln!(stdout().lock(), "{event}");
        }
        self.events.push(event);
    }

    pub(crate) fn finish(&self, success: bool) {
        if self.audit_failed {
            eprintln!("GC 审计文件写入不完整，请以已确认的日志和结果为准。");
        }
        if !self.human {
            return;
        }
        if !success {
            let _ = writeln!(
                stdout().lock(),
                "[GC] 本轮未完成，已发出的成功删除请求见上文；最终待处理数量尚未确认。"
            );
        }
        if let Some(path) = env::var_os("GITHUB_STEP_SUMMARY") {
            let summary = render_summary(&self.events, success && !self.audit_failed);
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = file.write_all(summary.as_bytes());
            }
        }
    }
}

pub(crate) fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 KB".into();
    }
    let units = ["KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let mut precision = if value < 1.0 { 3 } else { 2 };
    if (value * 100.0).round() >= 102400.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
        precision = 2;
    }
    format!("{value:.precision$} {}", units[unit])
}

fn count(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}
fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("未知")
}
fn rows<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value[key].as_array().into_iter().flatten()
}
fn size(value: &Value, key: &str) -> String {
    value[key]
        .as_u64()
        .map(format_size)
        .unwrap_or_else(|| "未知".into())
}
fn safe(value: &str) -> String {
    value.replace(['\n', '\r', '\t'], " ")
}
fn markdown(value: &str) -> String {
    safe(value)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
        .replace('`', "&#96;")
}

fn unique_size<'a>(items: impl Iterator<Item = &'a Value>) -> String {
    let mut sizes = HashMap::new();
    for item in items {
        sizes.insert(text(item, "narDigest"), item["storedBytes"].as_u64());
    }
    let known = sizes.values().flatten().copied().sum();
    if sizes.values().any(Option::is_none) {
        format!("至少 {}（部分未知）", format_size(known))
    } else {
        format_size(known)
    }
}

fn human_lines(event: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    match event["event"].as_str() {
        Some("started") => lines.push(format!(
            "[GC] 保留期限：{} 天，{}",
            count(event, "retentionDays"),
            if event["dryRun"] == true {
                "试运行"
            } else {
                "正式执行"
            }
        )),
        None if event["policy"] == "last-uploaded" => {
            lines.push(format!(
                "[GC] 计划退出索引：{} 条路径，涉及去重归档 {}",
                count(event, "expiredEntries"),
                unique_size(rows(event, "expiredPaths"))
            ));
            for row in rows(event, "expiredPaths") {
                lines.push(format!(
                    "  {} | 关联归档 {} | {} | {}",
                    safe(text(row, "storePath")),
                    size(row, "storedBytes"),
                    safe(text(row, "narDigest")),
                    if row["shared"] == true {
                        "仍被保留条目共享"
                    } else {
                        "退出索引后待删除"
                    }
                ));
            }
            if count(event, "expiredEntries") == 0 {
                lines.push("[GC] 无过期路径。".into());
            }
            lines.push(format!(
                "[GC] 候选无引用 NAR：{} 个，记录的归档大小 {}；本轮上限 {} 个",
                count(event, "candidateNarVersions"),
                size(event, "eligibleCompressedBytes"),
                count(event, "maxDeletions")
            ));
        }
        Some("indexCommitted") => lines.push(format!(
            "[GC] 索引提交完成：{} 条路径已退出。",
            count(event, "expiredEntries")
        )),
        Some("narResult") => {
            let status = match text(event, "status") {
                "deleted" => "版本删除请求成功",
                "already-absent" => "版本此前已不存在，本次不重复计算删除量",
                "protected" => "有额外标签保护，保留",
                _ => "结果未知",
            };
            lines.push(format!(
                "[GC] {} | {} | 记录的归档大小 {}",
                safe(text(event, "narDigest")),
                status,
                size(event, "storedBytes")
            ));
            let mut found = false;
            for path in rows(event, "storePaths").filter_map(Value::as_str) {
                found = true;
                lines.push(format!("  关联路径：{}", safe(path)));
            }
            if !found {
                lines.push("  路径关联未知：旧待删记录或未发布孤立归档未记录路径。".into());
            }
        }
        None if event.get("deletedNarVersions").is_some() => {
            lines.push(format!(
                "[GC] 已确认删除 NAR 版本：{} 个，对应归档 {}",
                count(event, "deletedNarVersions"),
                size(event, "deletedStoredBytes")
            ));
            lines.push(format!(
                "[GC] 此前已不存在：{} 个；额外标签保护：{} 个；待后续处理：{} 个",
                count(event, "alreadyAbsentNarVersions"),
                count(event, "protectedVersions"),
                count(event, "pendingNarVersions")
            ));
            lines.push("[GC] 归档按 GHCR 保存形式计量并去重；版本删除成功不等于物理空间立即释放，不含清单及服务端后台保留。".into());
        }
        _ => {}
    }
    lines
}

fn render_summary(events: &[Value], success: bool) -> String {
    let plan = events
        .iter()
        .find(|event| event["policy"] == "last-uploaded");
    let result = events
        .iter()
        .find(|event| event.get("deletedNarVersions").is_some());
    let committed = events
        .iter()
        .any(|event| event["event"] == "indexCommitted");
    let dry = plan.is_some_and(|event| event["dryRun"] == true);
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
    let Some(plan) = plan else {
        out.push_str("尚未形成完整回收计划。\n");
        return out;
    };
    let deleted_requests: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "narResult" && event["status"] == "deleted")
        .collect();
    let shared: Vec<_> = rows(plan, "expiredPaths")
        .filter(|row| row["shared"] == true)
        .collect();
    out.push_str("|项目|结果|\n|---|---:|\n");
    out.push_str(&format!("|保留期限|{} 天|\n|{}路径|{} 条|\n|这些路径涉及的去重归档|{}|\n|其中仍被共享引用的归档|{}|\n", count(plan,"retentionDays"), if committed {"已退出索引的"} else {"计划退出索引的"}, count(plan,"expiredEntries"), unique_size(rows(plan,"expiredPaths")), unique_size(shared.into_iter())));
    if let Some(result) = result {
        out.push_str(&format!("|已确认删除 NAR 版本|{} 个|\n|对应归档存储大小|{}|\n|此前已不存在，本次不重复计算|{} 个|\n|额外标签保护|{} 个|\n|待后续批次处理|{} 个|\n", count(result,"deletedNarVersions"), size(result,"deletedStoredBytes"), count(result,"alreadyAbsentNarVersions"), count(result,"protectedVersions"), count(result,"pendingNarVersions")));
    } else if dry {
        out.push_str("|实际删除 NAR 版本|0 个|\n|本次归档删除量|0 KB|\n");
    } else {
        out.push_str(&format!(
            "|已成功发出删除请求|{} 个|\n|请求对应归档大小|{}|\n|最终删除及待处理数量|尚未确认|\n",
            deleted_requests.len(),
            unique_size(deleted_requests.iter().copied())
        ));
    }
    out.push_str("\n路径退出索引、NAR 版本删除和 GHCR 物理空间回收是三个不同结果。大小按 GHCR 保存形式、以内容摘要去重，KB/MB/GB 按 1024 进位；本报告不含清单及后台保留，不承诺即时释放空间。\n\n<details><summary>路径与归档明细（前 200 条，完整内容见 GC 报告附件及本步骤日志）</summary>\n\n|状态|路径或归档|归档存储大小|\n|---|---|---:|\n");
    let mut shown = 0;
    for row in rows(plan, "expiredPaths") {
        if shown >= SUMMARY_ROWS {
            break;
        }
        shown += 1;
        out.push_str(&format!(
            "|{}|`{}`|{}|\n",
            if committed {
                "已退出索引"
            } else {
                "计划退出索引"
            },
            markdown(text(row, "storePath")),
            size(row, "storedBytes")
        ));
    }
    for event in events.iter().filter(|event| event["event"] == "narResult") {
        let status = match text(event, "status") {
            "deleted" => "删除请求成功",
            "already-absent" => "此前已不存在",
            "protected" => "标签保护",
            _ => "未知",
        };
        let paths: Vec<_> = rows(event, "storePaths")
            .filter_map(Value::as_str)
            .collect();
        for path in if paths.is_empty() {
            vec![text(event, "narDigest")]
        } else {
            paths
        } {
            if shown >= SUMMARY_ROWS {
                break;
            }
            shown += 1;
            out.push_str(&format!(
                "|{}|`{}`|{}|\n",
                status,
                markdown(path),
                size(event, "storedBytes")
            ));
        }
    }
    out.push_str("\n</details>\n");
    out
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use serde_json::json;

    use super::{format_size, human_lines, render_summary};

    #[test]
    fn size_units_promote_after_rounding_and_never_use_raw_counts() {
        for (size, expected) in [
            (0, "0 KB"),
            (1, "0.001 KB"),
            (1024, "1.00 KB"),
            (1024 * 1024 - 1, "1.00 MB"),
            (1024 * 1024 * 1024, "1.00 GB"),
        ] {
            assert_eq!(format_size(size), expected);
        }
    }

    #[test]
    fn shared_paths_are_deduplicated_and_removed_paths_are_not_claimed_before_commit() {
        let plan = json!({"policy":"last-uploaded","retentionDays":3,"expiredEntries":2,"expiredPaths":[{"storePath":"/nix/store/a","narDigest":"one","storedBytes":1024,"shared":true},{"storePath":"/nix/store/b","narDigest":"one","storedBytes":1024,"shared":true}],"candidateNarVersions":0,"eligibleCompressedBytes":0,"maxDeletions":100,"dryRun":false});
        let summary = render_summary(from_ref(&plan), false);
        assert!(summary.contains("计划退出索引的"));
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
                json!({"event":"indexCommitted"}),
                json!({"deletedNarVersions":0,"deletedStoredBytes":0,"pendingNarVersions":0}),
            ],
            true,
        );
        assert!(summary.contains("已退出索引的"));
        assert!(summary.contains("|对应归档存储大小|0 KB|"));
    }

    #[test]
    fn absent_versions_and_partial_failures_never_fake_reclaimed_space() {
        let plan = json!({"policy":"last-uploaded","retentionDays":3,"expiredEntries":0,"expiredPaths":[],"candidateNarVersions":2,"dryRun":false});
        let summary = render_summary(
            &[
                plan,
                json!({"event":"narResult","status":"deleted","narDigest":"one","storedBytes":1024}),
                json!({"event":"narResult","status":"already-absent","narDigest":"two","storedBytes":4096}),
            ],
            false,
        );
        assert!(summary.contains("未完整结束"));
        assert!(summary.contains("|已成功发出删除请求|1 个|"));
        assert!(summary.contains("|请求对应归档大小|1.00 KB|"));
        assert!(!summary.contains("5.00 KB"));
    }
}
