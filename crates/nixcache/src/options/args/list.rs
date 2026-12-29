use clap::{Args, ValueEnum};
use nixcache_core::{SortBy, SortOrder};
use serde::{Deserialize, Serialize};

use crate::options::{AuthTokenArgs, CacheSelectorArgs, OciTargetArgs};

/// 输出格式枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
    Ndjson,
    Paths,
    Summary,
}

/// 构建缓存查询与列表参数组
#[derive(Args, Debug, Clone, Default)]
pub struct ListArgs {
    #[command(flatten)]
    pub oci: OciTargetArgs,
    #[command(flatten)]
    pub auth: AuthTokenArgs,

    /// 仅在可保证无交互时读取系统凭据
    #[arg(long)]
    pub non_interactive: bool,

    #[command(flatten)]
    pub selector: CacheSelectorArgs,

    #[arg(
        long,
        value_enum,
        default_value_t = OutputFormat::Table,
        help = "Output format"
    )]
    pub format: OutputFormat,

    #[arg(long, help = "Sort by field (date, size, name, hash)")]
    pub sort_by: Option<String>,

    #[arg(long, help = "Sort order (desc, asc)")]
    pub sort_order: Option<String>,

    #[arg(long, help = "Limit the number of displayed items")]
    pub limit: Option<usize>,

    #[arg(long, help = "Show verbose details including references and digests")]
    pub details: bool,
}

impl ListArgs {
    pub fn resolve_format(&self) -> OutputFormat {
        self.format
    }

    pub fn resolve_sort_by(&self) -> SortBy {
        let field_str = self
            .sort_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "date".to_string());

        match field_str.as_str() {
            "size" | "narsize" | "bytes" => SortBy::NarSize,
            "name" | "package" | "pkg" => SortBy::Name,
            "hash" | "storehash" => SortBy::StoreHash,
            _ => SortBy::AddedDate,
        }
    }

    pub fn resolve_sort_order(&self) -> SortOrder {
        let order_str = self
            .sort_order
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "desc".to_string());

        match order_str.as_str() {
            "asc" | "ascending" => SortOrder::Asc,
            _ => SortOrder::Desc,
        }
    }

    pub fn resolve_limit(&self) -> Option<usize> {
        self.limit
    }

    pub fn resolve_details(&self) -> bool {
        self.details
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_args_resolution() {
        let args = ListArgs {
            format: OutputFormat::Json,
            sort_by: Some("size".to_string()),
            sort_order: Some("asc".to_string()),
            limit: Some(25),
            details: true,
            ..Default::default()
        };

        assert_eq!(args.resolve_format(), OutputFormat::Json);
        assert_eq!(args.resolve_sort_by(), SortBy::NarSize);
        assert_eq!(args.resolve_sort_order(), SortOrder::Asc);
        assert_eq!(args.resolve_limit(), Some(25));
        assert!(args.resolve_details());
    }
}
