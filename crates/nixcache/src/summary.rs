use std::env;

use nixcache_ghcr::PackageDeletionPreview;
use tokio::fs;

use crate::list::{CacheListSummaryReport, ListItemDto, format_bytes};

async fn append_summary(content: String, target_file_opt: Option<&str>) {
    let path = match target_file_opt {
        Some(p) => Some(p.to_string()),
        None => env::var("GITHUB_STEP_SUMMARY")
            .ok()
            .filter(|s| !s.trim().is_empty()),
    };

    if let Some(file_path) = path {
        let _ = fs::write(&file_path, content).await;
    }
}

/// 只统计第三方候选。整批超时后，未发出请求的候选也计入回退。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OfficialChecks {
    pub queried: usize,
    pub skipped: usize,
    pub fallback: usize,
}

/// 为 Session Capture 步骤生成并写入 GitHub Actions Step Summary
pub async fn write_session_capture_summary(
    job_id: &str,
    system: &str,
    candidate_paths: usize,
    uploaded_blobs: usize,
    checks: OfficialChecks,
) {
    write_session_capture_summary_to(
        job_id,
        system,
        candidate_paths,
        uploaded_blobs,
        checks,
        None,
    )
    .await;
}

pub async fn write_session_capture_summary_to(
    job_id: &str,
    system: &str,
    candidate_paths: usize,
    uploaded_blobs: usize,
    checks: OfficialChecks,
    file_opt: Option<&str>,
) {
    let content = format!(
        "### 📦 NixCache Session Captured\n\n- **Job:** `{job_id}`\n- **System:** `{system}`\n- **Candidate Paths:** `{candidate_paths}`\n- **Uploaded Blobs:** `{uploaded_blobs}`\n- **官方缓存查询** `{}` 次，免上传 `{}` 条，回退上传 `{}` 条\n",
        checks.queried, checks.skipped, checks.fallback
    );
    append_summary(content, file_opt).await;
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
        "- **Target Repository:** `{}/{}`\n- **Target Tag:** `{}`\n- **Selector Scope:** `{}`\n\n",
        report.registry, report.repo, report.target_tag, selector_desc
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
                i + 1,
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
