use clap::Args;
use nixcache_core::{CacheSelector, StoreHash};
use nixcache_utils::Env;

use crate::args::{auth::AuthTokenArgs, oci::OciTargetArgs, selector::CacheSelectorArgs};

/// 构建缓存主动清理与失效参数组
#[derive(Args, Debug, Clone, Default)]
pub struct PurgeArgs {
    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[command(flatten)]
    pub selector: CacheSelectorArgs,

    #[arg(
        long,
        help = "Dry run mode (preview deletions without applying) [env: NIXCACHE_DRY_RUN]"
    )]
    pub dry_run: bool,
}

impl PurgeArgs {
    pub fn resolve_dry_run(&self) -> bool {
        if self.dry_run {
            return true;
        }
        Env::get_bool("NIXCACHE_DRY_RUN").unwrap_or(false)
    }

    /// 转换为 nixcache-core 的 CacheSelector 结构体 (Purge 默认采用 Dependents 级联及 RequireExplicit 策略)
    pub fn to_purge_filter(
        &self,
        extra_hashes: &[StoreHash],
    ) -> Result<CacheSelector, crate::error::CliError> {
        self.selector.to_purge_selector(extra_hashes)
    }
}

#[cfg(test)]
mod tests {
    use nixcache_core::{CascadeMode, SelectionScope, SizeFilter, SystemArch};

    use super::*;

    #[test]
    fn test_purge_args_resolution_and_parsing() {
        let args = PurgeArgs {
            selector: CacheSelectorArgs {
                all: false,
                hashes: Some(
                    "s66mzxpvicwk07gjbjfw9izjfa797vsw,00000000000000000000000000000001".to_string(),
                ),
                patterns: vec!["*chromium*".to_string()],
                system: vec!["x86_64-linux".to_string()],
                older_than: Some("30d".to_string()),
                cascade: Some("transitive".to_string()),
                min_size: Some("500M".to_string()),
                origin_job: vec!["job1".to_string()],
                origin_run: vec![12345],
                protect_gc_roots: true,
                ..Default::default()
            },
            dry_run: true,
            ..Default::default()
        };

        assert!(!args.selector.resolve_all());
        assert_eq!(args.selector.resolve_hashes().unwrap().len(), 2);
        assert_eq!(args.selector.resolve_patterns(), vec!["*chromium*"]);
        assert_eq!(
            args.selector.resolve_systems(),
            vec![SystemArch::X86_64Linux]
        );
        assert!(args.selector.resolve_time_filter().unwrap().is_some());
        assert_eq!(
            args.selector.resolve_cascade(CascadeMode::Dependents),
            CascadeMode::Transitive
        );
        assert_eq!(args.selector.resolve_min_size(), Some(500 * 1024 * 1024));
        assert!(args.selector.resolve_origin_jobs().contains("job1"));
        assert!(args.selector.resolve_origin_runs().contains(&12345));
        assert!(args.selector.resolve_protect_gc_roots());
        assert!(args.resolve_dry_run());

        let selector = args.to_purge_filter(&[]).unwrap();
        assert_eq!(selector.cascade_mode, CascadeMode::Transitive);
        assert!(selector.protect_gc_roots);
        if let SelectionScope::Filtered(predicates) = &selector.scope {
            assert_eq!(predicates.store_hashes.len(), 2);
            assert_eq!(
                predicates.size_filter,
                Some(SizeFilter::MinBytes(500 * 1024 * 1024))
            );
        } else {
            panic!("Expected SelectionScope::Filtered");
        }
    }

    #[test]
    fn rejects_removed_cleanup_flags() {
        use clap::Parser;

        #[derive(Parser, Debug)]
        struct TestPurgeCli {
            #[command(flatten)]
            purge: PurgeArgs,
        }

        for arg in ["--strict", "--no-strict", "--delete-blobs"] {
            assert!(TestPurgeCli::try_parse_from(["test-purge", arg]).is_err());
        }
    }
}
