use nixcache_core::{diagnostic, public_warning};
use std::{env, path::PathBuf};

use nixcache_ghcr::PackageDeletionPreview;
use tokio::fs;

use crate::list::{CacheListSummaryReport, ListItemDto, format_bytes};

async fn append_summary(content: String, target_file_opt: Option<&str>) {
    let path = target_file_opt.map(PathBuf::from).or_else(|| {
        env::var_os("GITHUB_STEP_SUMMARY")
            .filter(|s| !s.as_encoded_bytes().trim_ascii().is_empty())
            .map(PathBuf::from)
    });
    if let Some(path) = path
        && let Err(error) = fs::write(path, content).await
    {
        public_warning!("无法写入步骤摘要");
        diagnostic!("步骤摘要写入失败，{error}");
    }
}

pub async fn write_package_deletion_summary(preview: Option<&PackageDeletionPreview>) {
    let content = if let Some(summary) = preview {
        format!("### GHCR Package Deletion Preview\n\n{summary}\n")
    } else {
        "### GHCR Package Deletion\n\nGitHub accepted the package deletion request.\n".into()
    };
    append_summary(content, None).await;
}

/// 为 List 步骤生成并写入 GitHub Actions Step Summary
pub async fn write_list_step_summary(
    report: &CacheListSummaryReport,
    selector_desc: &str,
    displayed_items: &[ListItemDto],
) {
    write_list_step_summary_to(report, selector_desc, displayed_items, None).await;
}

pub async fn write_list_step_summary_to(
    report: &CacheListSummaryReport,
    selector_desc: &str,
    displayed_items: &[ListItemDto],
    file_opt: Option<&str>,
) {
    let mut md = String::new();
    md.push_str("### 📋 NixCache Build Cache Inspection Report\n\n");
    md.push_str(&format!(
        "- **Target Repository:** `{}/{}`\n- **Selector Scope:** `{}`\n\n",
        report.registry, report.repo, selector_desc
    ));

    md.push_str("#### 📊 Cache Overview & Statistics\n\n");
    md.push_str("| Metric | Value |\n");
    md.push_str("| :--- | :--- |\n");
    md.push_str(&format!(
        "| Total Index Entries | `{}` |\n",
        report.total_entries
    ));
    md.push_str(&format!(
        "| Total Cache Volume | `{}` ({} bytes) |\n",
        format_bytes(report.total_bytes),
        report.total_bytes
    ));
    md.push_str(&format!(
        "| Matched Query Entries | `{}` |\n",
        report.matched_entries
    ));
    md.push_str(&format!(
        "| Matched Query Volume | `{}` ({} bytes) |\n",
        format_bytes(report.matched_bytes),
        report.matched_bytes
    ));

    if !report.arch_breakdown.is_empty() {
        md.push_str("#### 🖥️ System Architecture Breakdown\n\n");
        md.push_str("| Architecture | Total Entries | Total Size |\n");
        md.push_str("| :--- | :--- | :--- |\n");
        let mut sorted_arch: Vec<_> = report.arch_breakdown.iter().collect();
        sorted_arch.sort_by_key(|(k, _)| (*k).clone());
        for (arch, stat) in sorted_arch {
            md.push_str(&format!(
                "| `{}` | {} | {} |\n",
                arch,
                stat.count,
                format_bytes(stat.bytes),
            ));
        }
        md.push('\n');
    }

    if !displayed_items.is_empty() {
        md.push_str(&format!(
            "#### 🔍 Matched Entries Preview (Top {})\n\n",
            displayed_items.len()
        ));
        md.push_str("| # | Package / Store Path | Arch | NAR Size | Added At | Match Reason |\n");
        md.push_str("| :--- | :--- | :--- | :--- | :--- | :--- |\n");
        for (i, item) in displayed_items.iter().enumerate() {
            let pkg_display = if item.name.is_empty() {
                format!("`{}`", item.hash)
            } else {
                format!("**{}**<br>`{}`", item.name, item.store_path)
            };
            md.push_str(&format!(
                "| {} | {} | `{}` | `{}` | `{}` | {} |\n",
                i.saturating_add(1),
                pkg_display,
                item.system,
                item.nar_size_human,
                item.added,
                item.reason
            ));
        }
        md.push('\n');
    }

    append_summary(md, file_opt).await;
}
