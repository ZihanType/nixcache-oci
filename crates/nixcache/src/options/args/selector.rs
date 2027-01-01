use crate::options::error::cli_error;
use error2::prelude::*;
use std::collections::HashSet;

use clap::Args;
use nixcache_core::{
    CacheSelector, CascadeMode, FilterPredicates, JobId, Pattern, RunId, SizeFilter, StoreHash,
    SystemArch, TimeFilter, timestamp,
};
use time::{SignedDuration, UtcDateTime};

use crate::options::error::CliError;

/// 统一构建缓存过滤与选择器参数组
#[derive(Args, Debug, Clone, Default)]
pub struct CacheSelectorArgs {
    #[arg(long, help = "Match all cache entries")]
    pub all: bool,

    #[arg(long, help = "Specific store hashes (comma/space separated)")]
    pub hashes: Option<String>,

    #[arg(long, help = "Name/Path glob or substring patterns")]
    pub patterns: Vec<Pattern>,

    #[arg(long,value_parser=SystemArch::parse_strict, help = "Filter by target system architecture(s)")]
    pub system: Vec<SystemArch>,

    #[arg(long, help = "Path to flake directory to evaluate outputs")]
    pub flake_path: Option<String>,

    #[arg(
        long,
        help = "Flake attributes to evaluate and match (comma/space separated)"
    )]
    pub attributes: Option<String>,

    #[arg(
        long,
        help = "Entries added before duration/timestamp (e.g., 30d, 12h, 2026-01-01T00:00:00Z)"
    )]
    pub older_than: Option<String>,

    #[arg(
        long,
        help = "Entries added after duration/timestamp (e.g., 7d, 2h, 2026-01-01T00:00:00Z)"
    )]
    pub newer_than: Option<String>,

    #[arg(long,value_parser=size, help = "Minimum NAR size threshold (e.g., 500M, 1G, 1048576)")]
    pub min_size: Option<u64>,

    #[arg(long,value_parser=size, help = "Maximum NAR size threshold (e.g., 100M, 2G, 5242880)")]
    pub max_size: Option<u64>,

    #[arg(long, help = "Filter by origin CI Job ID(s)")]
    pub origin_job: Vec<JobId>,

    #[arg(long, help = "Filter by origin CI Run ID(s)")]
    pub origin_run: Vec<RunId>,

    #[arg(long, help = "Cascade mode: exact, dependents, transitive, full")]
    pub cascade: Option<CascadeMode>,
}

/// `None` 表示不能按指定单位表示这个字节数，参数入口将其作为无效大小报告。
pub fn parse_size_str(s: &str) -> Option<u64> {
    let text = s.trim();
    let (digits, unit) = text.split_at(text.bytes().take_while(u8::is_ascii_digit).count());
    let exponent = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 0,
        "K" => 1,
        "M" => 2,
        "G" => 3,
        "T" => 4,
        _ => return None,
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "数字缺失与超出容量范围均由参数解析器报告为无效字节数"
    )]
    let amount = digits.parse::<u64>().ok()?;
    amount.checked_mul(1024_u64.checked_pow(exponent)?)
}
fn size(s: &str) -> Result<u64, InvalidSize> {
    parse_size_str(s).context(InvalidSize2)
}
#[derive(Error2, Debug)]
#[error2(display("需要不溢出的字节数，可选单位 B、K、M、G、T"))]
struct InvalidSize {
    backtrace: Backtrace,
}

/// `None` 表示没有识别出有效时间，参数入口负责指出对应选项。
pub fn parse_duration_or_datetime(s: &str) -> Option<UtcDateTime> {
    parse_time_at(s, UtcDateTime::now())
}

/// `None` 表示绝对时间和相对时长都不适用，调用方统一指明无效的时间参数。
fn parse_time_at(s: &str, now: UtcDateTime) -> Option<UtcDateTime> {
    let value = s.trim();
    if let Some(at) = timestamp::parse(value) {
        return Some(at);
    }

    let unit = value.chars().next_back()?;
    let digits = value.strip_suffix(unit)?.trim();
    let unit = match unit.to_ascii_lowercase() {
        'd' => SignedDuration::DAY,
        'h' => SignedDuration::HOUR,
        'm' => SignedDuration::MINUTE,
        's' => SignedDuration::SECOND,
        _ => return None,
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "数值超出范围与格式错误都由上层连同时间参数名和输入一起报告"
    )]
    let count = digits.parse::<i64>().ok()?;
    if count < 0 || digits.starts_with('-') {
        return None;
    }
    let seconds = count.checked_mul(unit.whole_seconds())?;
    now.checked_sub(SignedDuration::seconds(seconds))
}

fn resolve_time(
    value: Option<&str>,
    flag: &'static str,
    now: UtcDateTime,
) -> Result<Option<UtcDateTime>, CliError> {
    let value = value.map(str::to_owned);
    value
        .map(|value| parse_time_at(&value, now).context(cli_error::InvalidTime2 { flag, value }))
        .transpose()
}

impl CacheSelectorArgs {
    pub fn resolve_all(&self) -> bool {
        self.all
    }

    pub fn resolve_hashes(&self) -> Result<Vec<StoreHash>, CliError> {
        let hash_str = self
            .hashes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_default();

        hash_str
            .split([',', ' '])
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|value| {
                StoreHash::parse(value).context(cli_error::InvalidStoreHash2 {
                    value: value.to_string(),
                })
            })
            .collect()
    }

    pub fn resolve_patterns(&self) -> Vec<Pattern> {
        self.patterns.clone()
    }

    pub fn resolve_systems(&self) -> Vec<SystemArch> {
        self.system.clone()
    }

    /// `None` 表示未提供可用的 Flake 路径，调用方按操作决定是否必需。
    pub fn resolve_flake_path(&self) -> Option<String> {
        self.flake_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    pub fn resolve_attributes(&self) -> Vec<String> {
        let attr_str = self
            .attributes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_default();

        attr_str
            .split([',', ' '])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn resolve_time_filter(&self) -> Result<Option<TimeFilter>, CliError> {
        // 两个相对时长以同一时刻为准，零时长也能形成精确边界。
        let now = UtcDateTime::now();
        let older = resolve_time(self.older_than.as_deref(), "--older-than", now).attach()?;
        let newer = resolve_time(self.newer_than.as_deref(), "--newer-than", now).attach()?;
        Ok(match (older, newer) {
            (Some(o), Some(n)) => Some(TimeFilter::between(n, o).context(cli_error::TimeRange2)?),
            (Some(o), None) => Some(TimeFilter::Before(o)),
            (None, Some(n)) => Some(TimeFilter::After(n)),
            (None, None) => None,
        })
    }

    pub fn resolve_size_filter(&self) -> Result<Option<SizeFilter>, CliError> {
        Ok(match (self.min_size, self.max_size) {
            (Some(min), Some(max)) => {
                Some(SizeFilter::range(min, max).context(cli_error::SizeRange2)?)
            }
            (Some(min), None) => Some(SizeFilter::MinBytes(min)),
            (None, Some(max)) => Some(SizeFilter::MaxBytes(max)),
            (None, None) => None,
        })
    }
    pub fn resolve_cascade(&self, default_mode: CascadeMode) -> CascadeMode {
        self.cascade.unwrap_or(default_mode)
    }
    pub fn resolve_origin_jobs(&self) -> HashSet<JobId> {
        self.origin_job.iter().cloned().collect()
    }
    pub fn resolve_origin_runs(&self) -> HashSet<RunId> {
        self.origin_run.iter().copied().collect()
    }

    /// 提取解析后的纯过滤谓词集合
    pub fn resolve_predicates(
        &self,
        extra_hashes: &[StoreHash],
    ) -> Result<FilterPredicates, CliError> {
        let mut store_hashes: HashSet<StoreHash> =
            self.resolve_hashes().attach()?.into_iter().collect();
        if self.hashes.is_some() && store_hashes.is_empty() {
            return cli_error::EmptySelection2.fail();
        }
        let has_flake = self.flake_path.is_some() || self.attributes.is_some();
        if has_flake
            && (self.resolve_flake_path().is_none() || self.resolve_attributes().is_empty())
        {
            return cli_error::FlakeSelection2.fail();
        }
        store_hashes.extend(extra_hashes.iter().cloned());

        let predicates = FilterPredicates {
            store_hashes,
            patterns: self.resolve_patterns(),
            systems: self.resolve_systems().into_iter().collect(),
            time_filter: self.resolve_time_filter().attach()?,
            size_filter: self.resolve_size_filter().attach()?,
            origin_jobs: self.resolve_origin_jobs(),
            origin_runs: self.resolve_origin_runs(),
        };
        if self.all && (has_flake || predicates.has_item_filters()) {
            return cli_error::AllConflict2.fail();
        }
        Ok(predicates)
    }

    /// 转换为专用于 list 只读查询的选择器（默认策略：SelectAll）
    pub fn to_list_selector(&self, extra_hashes: &[StoreHash]) -> Result<CacheSelector, CliError> {
        let predicates = self.resolve_predicates(extra_hashes).attach()?;
        if self.flake_path.is_some() && extra_hashes.is_empty() {
            return cli_error::FlakeSelection2.fail();
        }
        Ok(self.selector(predicates))
    }
    pub(crate) fn selector(&self, predicates: FilterPredicates) -> CacheSelector {
        let selector = if self.all || predicates.is_empty() {
            CacheSelector::all(predicates.systems)
        } else {
            CacheSelector::filtered(predicates)
        };
        selector.with_cascade(self.resolve_cascade(CascadeMode::Exact))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixcache_core::SelectionScope;

    #[test]
    fn explicit_bounds_cannot_widen_a_query() {
        for invalid in ["10字", "12µ", "18446744073709551615K", "", "-8", "1.5G"] {
            assert_eq!(parse_size_str(invalid), None);
        }
        assert_eq!(parse_size_str("18446744073709551615"), Some(u64::MAX));
        for unit in ["B", "K", "M", "G", "T"] {
            for n in 0..64u64 {
                assert_eq!(
                    parse_size_str(&format!("{n}{unit}")),
                    parse_size_str(&format!("{n}{}", unit.to_lowercase()))
                );
            }
        }
        let mut args = CacheSelectorArgs {
            older_than: Some("7d".into()),
            newer_than: Some("30d".into()),
            ..Default::default()
        };
        assert!(args.to_list_selector(&[]).is_ok());
        args.older_than = Some("31d".into());
        assert!(matches!(
            args.to_list_selector(&[]),
            Err(CliError::TimeRange { .. })
        ));
        args.older_than = Some("30d".into());
        assert!(args.to_list_selector(&[]).is_err());
        let mut args = CacheSelectorArgs {
            min_size: Some(2),
            max_size: Some(1),
            ..Default::default()
        };
        assert!(matches!(
            args.to_list_selector(&[]),
            Err(CliError::SizeRange { .. })
        ));
        args.max_size = Some(2);
        assert!(args.to_list_selector(&[]).is_ok());
        args.all = true;
        assert!(matches!(
            args.to_list_selector(&[]),
            Err(CliError::AllConflict { .. })
        ));
    }

    #[test]
    fn time_filters_preserve_valid_boundaries() {
        let now = timestamp::parse("2026-12-07T00:00:00Z").unwrap();
        for value in ["0d", "0s", "2026-12-07T08:00:00+08:00"] {
            assert_eq!(parse_time_at(value, now), Some(now));
        }
        for value in ["1d", "24H", "1440m", "86400s"] {
            assert_eq!(
                parse_time_at(value, now),
                now.checked_sub(SignedDuration::DAY)
            );
        }
    }

    #[test]
    fn invalid_time_never_removes_a_filter_silently() {
        for value in [
            "-7d",
            "30x",
            "1天",
            "18446744073709551615h",
            "9223372036854775807s",
            "2026-02-29T00:00:00Z",
        ] {
            for older in [false, true] {
                let args = CacheSelectorArgs {
                    older_than: older.then(|| value.into()),
                    newer_than: (!older).then(|| value.into()),
                    system: vec![SystemArch::X86_64Linux],
                    ..Default::default()
                };
                assert!(args.to_list_selector(&[]).is_err(), "{value}");
            }
        }
    }

    #[test]
    fn test_selector_args_resolution() {
        let args = CacheSelectorArgs {
            all: false,
            hashes: Some(
                "s66mzxpvicwk07gjbjfw9izjfa797vsw,00000000000000000000000000000001".to_string(),
            ),
            patterns: vec!["*chromium*".parse().unwrap()],
            system: vec![SystemArch::X86_64Linux],
            older_than: Some("7d".to_string()),
            newer_than: Some("30d".to_string()),
            cascade: Some(CascadeMode::Transitive),
            min_size: parse_size_str("500M"),
            max_size: parse_size_str("2G"),
            origin_job: vec!["job1".parse().unwrap()],
            origin_run: vec![12345.try_into().unwrap()],
            ..Default::default()
        };

        assert!(!args.resolve_all());
        assert_eq!(args.resolve_hashes().unwrap().len(), 2);
        assert_eq!(args.resolve_patterns()[0].as_str(), "*chromium*");
        assert_eq!(args.resolve_systems(), vec![SystemArch::X86_64Linux]);
        assert!(args.resolve_time_filter().unwrap().is_some());
        assert_eq!(
            args.resolve_cascade(CascadeMode::Exact),
            CascadeMode::Transitive
        );
        assert_eq!(
            args.resolve_size_filter().unwrap(),
            SizeFilter::range(500 << 20, 2 << 30)
        );
        assert!(
            args.resolve_origin_jobs()
                .contains(&"job1".parse().unwrap())
        );
        assert!(
            args.resolve_origin_runs()
                .contains(&12345.try_into().unwrap())
        );

        let selector = args.to_list_selector(&[]).unwrap();
        assert_eq!(selector.cascade_mode, CascadeMode::Transitive);
        if let SelectionScope::Filtered(predicates) = &selector.scope {
            assert_eq!(predicates.store_hashes.len(), 2);
            assert_eq!(
                predicates.size_filter,
                SizeFilter::range(500 << 20, 2 << 30)
            );
        } else {
            panic!("Expected SelectionScope::Filtered");
        }
    }

    #[test]
    fn test_selector_args_policies() {
        let empty_args = CacheSelectorArgs::default();

        // list selector defaults to All
        let list_sel = empty_args.to_list_selector(&[]).unwrap();
        assert_eq!(list_sel.cascade_mode, CascadeMode::Exact);
        assert!(matches!(list_sel.scope, SelectionScope::All { .. }));
    }
}
