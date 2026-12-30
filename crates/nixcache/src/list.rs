use crate::display::{Unit, capacity};
use crate::error::builder_error;
use error2::prelude::*;
use nixcache_core::Repository;
use nixcache_core::Timestamp;
use nixcache_core::cli_result;
use nixcache_core::error::core_error;
use nixcache_core::error::index_error;
use nixcache_core::json::json_error;
use std::{collections::HashMap, env};

use nixcache_core::{CacheQueryResult, SortBy, SortOrder, evaluate_cache_query};
use serde::Serialize;
use tokio::{fs::OpenOptions, io::AsyncWriteExt};
use tracing::info;

use crate::{
    error::BuilderError,
    inputs::Inputs,
    nix::resolve_flake_output_hashes,
    options::{ListArgs, OutputFormat},
    server::list_index,
    summary::write_list_step_summary,
};

pub fn format_bytes(bytes: u128) -> String {
    match bytes {
        n if n >= 1 << 40 => capacity(n, Unit::TiB, "TiB"),
        n if n >= 1 << 30 => capacity(n, Unit::GiB, "GiB"),
        n if n >= 1 << 20 => capacity(n, Unit::MiB, "MiB"),
        n if n >= 1 << 10 => capacity(n, Unit::KiB, "KiB"),
        _ => format!("{bytes} B"),
    }
}

/// 架构统计明细
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchStat {
    pub count: usize,
    pub bytes: u128,
}

/// 单个列表条目传输对象
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListItemDto {
    pub hash: String,
    pub name: String,
    pub system: String,
    pub store_path: String,
    pub nar_basename: String,
    pub nar_size: u64,
    pub nar_size_human: String,
    pub added: Timestamp,
    pub reason: String,
    pub references: Vec<String>,
    pub nar_digest: String,
}

/// 综合列表查询摘要报告
#[derive(Debug, Clone, Serialize)]
pub struct CacheListSummaryReport {
    pub registry: String,
    pub repo: Repository,
    pub total_entries: usize,
    pub total_bytes: u128,
    pub matched_entries: usize,
    pub matched_bytes: u128,
    pub arch_breakdown: HashMap<String, ArchStat>,
    pub items: Vec<ListItemDto>,
}

pub fn format_table(
    report: &CacheListSummaryReport,
    displayed_items: &[ListItemDto],
    details: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n📦 NixCache Build Cache Inspector: {}/{}\n",
        report.registry, report.repo
    ));
    out.push_str(&format!(
        "📊 Total: {} entries ({}) | Matched: {} entries ({})\n",
        report.total_entries,
        format_bytes(report.total_bytes),
        report.matched_entries,
        format_bytes(report.matched_bytes)
    ));
    out.push_str("─".repeat(88).as_str());
    out.push('\n');

    if displayed_items.is_empty() {
        out.push_str("  No matching cache entries found.\n");
    } else {
        out.push_str(&format!(
            "{:<4} {:<34} {:<16} {:<10} {:<20} {}\n",
            "#", "Store Hash / Name", "Arch", "Size", "Added At", "Match Reason"
        ));
        out.push_str("─".repeat(88).as_str());
        out.push('\n');

        for (idx, item) in displayed_items.iter().enumerate() {
            let name_display = if item.name.chars().count() > 32 {
                format!("{:.29}...", item.name)
            } else if item.name.is_empty() {
                item.hash.clone()
            } else {
                item.name.clone()
            };

            let added_display = item.added.get(..19).unwrap_or(&item.added);

            out.push_str(&format!(
                "{:<4} {:<34} {:<16} {:<10} {:<20} {}\n",
                idx.saturating_add(1),
                name_display,
                item.system,
                item.nar_size_human,
                added_display,
                item.reason
            ));

            if details {
                out.push_str(&format!("     └─ Path:   {}\n", item.store_path));
                out.push_str(&format!("     └─ Digest: {}\n", item.nar_digest));
                if !item.references.is_empty() {
                    out.push_str(&format!(
                        "     └─ References ({}): {}\n",
                        item.references.len(),
                        item.references.join(", ")
                    ));
                }
            }
        }
    }

    out.push_str("─".repeat(88).as_str());
    out.push('\n');

    if !report.arch_breakdown.is_empty() {
        out.push_str("🖥️  Architecture Breakdown:\n");
        let mut sorted_arch: Vec<_> = report.arch_breakdown.iter().collect();
        sorted_arch.sort_by_key(|(k, _)| (*k).clone());
        for (arch, stat) in sorted_arch {
            out.push_str(&format!(
                "   • {:<16}: {:>4} entries | {:>10}\n",
                arch,
                stat.count,
                format_bytes(stat.bytes),
            ));
        }
    }

    out
}

pub fn format_summary(report: &CacheListSummaryReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Cache Summary [{}]:\n", report.repo));
    out.push_str(&format!("- Total Entries: {}\n", report.total_entries));
    out.push_str(&format!(
        "- Total Volume: {} ({} bytes)\n",
        format_bytes(report.total_bytes),
        report.total_bytes
    ));
    out.push_str(&format!("- Matched Entries: {}\n", report.matched_entries));
    out.push_str(&format!(
        "- Matched Volume: {} ({} bytes)\n",
        format_bytes(report.matched_bytes),
        report.matched_bytes
    ));

    if !report.arch_breakdown.is_empty() {
        out.push_str("- Architectures:\n");
        let mut sorted_arch: Vec<_> = report.arch_breakdown.iter().collect();
        sorted_arch.sort_by_key(|(k, _)| (*k).clone());
        for (arch, stat) in sorted_arch {
            out.push_str(&format!(
                "  • {}: {} items, {}\n",
                arch,
                stat.count,
                format_bytes(stat.bytes),
            ));
        }
    }

    out
}

async fn append_github_output(key: &str, value: &str) {
    if let Ok(file_path) = env::var("GITHUB_OUTPUT")
        && !file_path.trim().is_empty()
        && let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(file_path)
            .await
    {
        let line = format!("{key}={value}\n");
        let _ = file.write_all(line.as_bytes()).await;
    }
}

/// 执行构建缓存查询、列表与统计工作流
pub async fn run_list(
    args: &ListArgs,
    repo: &Repository,
    registry: &str,
    ctx: &Inputs,
) -> Result<(), BuilderError> {
    let mut predicates = args
        .selector
        .resolve_predicates(&[])
        .context(builder_error::Cli2)?;
    let ci = env::var_os("GITHUB_ACTIONS").is_some();
    let format = if ci {
        OutputFormat::Summary
    } else {
        args.format
    };
    let sort_by = args.sort_by;
    let sort_order = args.sort_order;
    let limit = args.limit;
    let details = args.details;

    // 动态解析 Flake 输出 StoreHash (若有指定)
    if let Some(ref flake_path) = args.selector.resolve_flake_path() {
        let attrs = args.selector.resolve_attributes();
        info!("Evaluating flake outputs for listing from: {}", flake_path);
        let flake_hashes = resolve_flake_output_hashes(flake_path, &attrs)
            .await
            .attach()?;
        info!(
            "Resolved {} store hashes from flake outputs",
            flake_hashes.len()
        );
        predicates.store_hashes.extend(flake_hashes);
    }

    let selector = args.selector.selector(predicates);
    let all_entries = list_index(repo, registry, args.non_interactive, &args.auth, ctx)
        .await
        .attach()?;

    let query_res: CacheQueryResult =
        evaluate_cache_query(&all_entries, &selector).context(builder_error::Core2)?;

    let total_entries = all_entries.len();
    let overflow = || {
        index_error::QueryBytesOverflow2
            .build()
            .context(core_error::InvalidIndex2)
    };
    let total_bytes = query_res
        .matched_bytes()
        .checked_add(query_res.unmatched_bytes())
        .ok_or_else(overflow)
        .context(builder_error::Core2)?;
    let matched_entries = query_res.matched_entries().len();
    let matched_bytes = query_res.matched_bytes();

    // 统计架构分布
    let mut arch_breakdown: HashMap<String, ArchStat> = HashMap::new();
    for entry in all_entries.values() {
        let sys_name = entry
            .system
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let stat = arch_breakdown
            .entry(sys_name)
            .or_insert(ArchStat { count: 0, bytes: 0 });
        stat.count = stat
            .count
            .checked_add(1)
            .ok_or_else(overflow)
            .context(builder_error::Core2)?;
        stat.bytes = stat
            .bytes
            .checked_add(u128::from(entry.nar_size.get()))
            .ok_or_else(overflow)
            .context(builder_error::Core2)?;
    }

    // 构造条目 DTO 列表
    let mut items: Vec<ListItemDto> = query_res
        .matched_entries()
        .iter()
        .map(|(hash, entry)| {
            let reason = query_res.reason_map()[hash].to_string();
            ListItemDto {
                hash: hash.to_string(),
                name: entry.name.clone(),
                system: entry
                    .system
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                store_path: entry.narinfo_meta.store_path.to_string(),
                nar_basename: entry.narinfo_meta.nar_basename.clone(),
                nar_size: entry.nar_size.get(),
                nar_size_human: format_bytes(u128::from(entry.nar_size.get())),
                added: entry.added.clone(),
                reason,
                references: entry
                    .narinfo_meta
                    .references
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                nar_digest: entry.nar_digest.to_string(),
            }
        })
        .collect();

    // 排序
    items.sort_by(|a, b| {
        let ord = match sort_by {
            SortBy::AddedDate => a.added.cmp(&b.added),
            SortBy::NarSize => a.nar_size.cmp(&b.nar_size),
            SortBy::Name => a.name.cmp(&b.name),
            SortBy::StoreHash => a.hash.cmp(&b.hash),
        };
        match sort_order {
            SortOrder::Asc => ord,
            SortOrder::Desc => ord.reverse(),
        }
    });

    let displayed_items: Vec<ListItemDto> = if let Some(n) = limit {
        items.iter().take(n).cloned().collect()
    } else {
        items.clone()
    };

    let report = CacheListSummaryReport {
        registry: registry.to_string(),
        repo: repo.clone(),
        total_entries,
        total_bytes,
        matched_entries,
        matched_bytes,
        arch_breakdown,
        items: items.clone(),
    };

    // 格式化输出到标准输出
    match format {
        OutputFormat::Table => {
            let table_str = format_table(&report, &displayed_items, details);
            cli_result!("{}", table_str);
        }
        OutputFormat::Json => {
            let json_str = serde_json::to_string_pretty(&report)
                .context(json_error::Encode2)
                .context(builder_error::Json2)?;
            cli_result!("{}", json_str);
        }
        OutputFormat::Ndjson => {
            for item in &displayed_items {
                let json_line = serde_json::to_string(item)
                    .context(json_error::Encode2)
                    .context(builder_error::Json2)?;
                cli_result!("{}", json_line);
            }
        }
        OutputFormat::Paths => {
            for item in &displayed_items {
                cli_result!("{}", item.store_path);
            }
        }
        OutputFormat::Summary => {
            let summary_str = format_summary(&report);
            cli_result!("{}", summary_str);
        }
    }

    // 写入 GitHub Actions Output
    append_github_output("total_count", &total_entries.to_string()).await;
    append_github_output("total_size_bytes", &total_bytes.to_string()).await;
    append_github_output("matched_count", &matched_entries.to_string()).await;
    append_github_output("matched_size_bytes", &matched_bytes.to_string()).await;
    if ci {
        write_list_step_summary(&report, "已隐藏", &[]).await;
        return Ok(());
    }
    if let Ok(entries_json) = serde_json::to_string(&displayed_items) {
        append_github_output("entries_json", &entries_json).await;
    }

    // 写入 GitHub Step Summary
    let selector_desc = selector.describe();
    write_list_step_summary(&report, &selector_desc, &displayed_items).await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use nixcache_core::StoreHash;

    use super::*;

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert_eq!(format_bytes(50 << 20), "50.00 MiB");
        assert_eq!(format_bytes(2 << 30), "2.00 GiB");
    }

    #[test]
    fn test_table_formatting() {
        let hash1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let mut arch_breakdown = HashMap::new();
        arch_breakdown.insert(
            "x86_64-linux".to_string(),
            ArchStat {
                count: 1,
                bytes: 1024,
            },
        );

        let mut report = CacheListSummaryReport {
            registry: "ghcr.io".to_string(),
            repo: "owner/repo".parse().unwrap(),
            total_entries: 1,
            total_bytes: 1024,
            matched_entries: 1,
            matched_bytes: 1024,
            arch_breakdown,
            items: vec![ListItemDto {
                hash: hash1.to_string(),
                name: "test-pkg".to_string(),
                system: "x86_64-linux".to_string(),
                store_path: format!("/nix/store/{}-test-pkg", hash1),
                nar_basename: "test-pkg.nar.xz".to_string(),
                nar_size: 1024,
                nar_size_human: "1.00 KiB".to_string(),
                added: "2026-08-30T10:00:00Z".parse().unwrap(),
                reason: "Explicit Match".to_string(),
                references: vec![],
                nar_digest: "sha256:blob1".to_string(),
            }],
        };

        let formatted = format_table(&report, &report.items, false);
        assert!(formatted.contains("test-pkg"));
        assert!(formatted.contains("1.00 KiB"));
        assert!(formatted.contains("x86_64-linux"));

        let summary = format_summary(&report);
        assert!(summary.contains("Total Entries: 1"));
        report.items[0].name = "测".repeat(33);
        assert!(
            format_table(&report, &report.items, false)
                .contains(&format!("{}...", "测".repeat(29)))
        );
    }
}
