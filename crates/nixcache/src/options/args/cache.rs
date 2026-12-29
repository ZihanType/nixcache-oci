use clap::Args;

pub const DEFAULT_UPSTREAM_CACHE: &str = "https://cache.nixos.org";
pub const DEFAULT_BASELINE_TTL: u64 = 300;

/// 缓存与代理策略参数组
#[derive(Args, Debug, Clone, Default)]
pub struct CachePolicyArgs {
    #[arg(long, help = "Upstream cache URLs")]
    pub upstream: Option<String>,

    #[arg(long, help = "Baseline index TTL in seconds")]
    pub baseline_ttl: Option<u64>,
}

impl CachePolicyArgs {
    /// 解析上游缓存地址
    pub fn resolve_upstream(&self) -> String {
        self.upstream
            .clone()
            .unwrap_or_else(|| DEFAULT_UPSTREAM_CACHE.to_string())
    }

    /// 解析上游缓存 URL 列表（以空格切分）
    pub fn resolve_upstream_list(&self) -> Vec<String> {
        self.resolve_upstream()
            .split_whitespace()
            .map(|s| s.to_string())
            .collect()
    }

    /// 解析 Baseline Index TTL（秒）
    pub fn resolve_baseline_ttl(&self) -> u64 {
        self.baseline_ttl.unwrap_or(DEFAULT_BASELINE_TTL)
    }
}

#[cfg(test)]
mod tests {

    use super::{CachePolicyArgs, DEFAULT_BASELINE_TTL, DEFAULT_UPSTREAM_CACHE};

    #[test]
    fn explicit_empty_upstream_disables_fallback() {
        let empty = CachePolicyArgs::default();
        assert_eq!(empty.resolve_upstream(), DEFAULT_UPSTREAM_CACHE);
        assert_eq!(empty.resolve_baseline_ttl(), DEFAULT_BASELINE_TTL);
        let policy = CachePolicyArgs {
            upstream: Some(String::new()),
            baseline_ttl: Some(600),
        };
        assert!(policy.resolve_upstream_list().is_empty());
        assert_eq!(policy.resolve_baseline_ttl(), 600);
    }
}
