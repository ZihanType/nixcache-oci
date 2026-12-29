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

    #[arg(
        long,
        default_value = "date",
        help = "Sort by field (date, size, name, hash)"
    )]
    pub sort_by: SortBy,

    #[arg(long, default_value = "desc", help = "Sort order (desc, asc)")]
    pub sort_order: SortOrder,

    #[arg(long, help = "Limit the number of displayed items")]
    pub limit: Option<usize>,

    #[arg(long, help = "Show verbose details including references and digests")]
    pub details: bool,
}

#[cfg(test)]
mod tests {
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn rejects_invalid_filters_before_reading_index() {
        for (flag, value) in [
            ("--sort-order", "ascending-invalid"),
            ("--sort-by", "bad"),
            ("--system", "unknown"),
            ("--cascade", "invalid"),
            ("--min-size", "12字"),
            ("--max-size", "18446744073709551615T"),
        ] {
            assert!(
                Cli::try_parse_from(["nixcache", "list", flag, value]).is_err(),
                "{flag}"
            );
        }
    }
}
