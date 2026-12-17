use clap::Args;

use crate::env::Env;

/// 会话与 CI/CD 运行时上下文参数组
#[derive(Args, Debug, Clone, Default)]
pub struct SessionContextArgs {
    #[arg(long, help = "GitHub Actions Workflow Run ID [env: NIXCACHE_RUN_ID]")]
    pub run_id: Option<u64>,

    #[arg(long, help = "GitHub Actions Job Identifier [env: NIXCACHE_JOB_ID]")]
    pub job_id: Option<String>,

    #[arg(
        long,
        help = "Target platform system architecture [env: NIXCACHE_SYSTEM]"
    )]
    pub system: Option<String>,
}

impl SessionContextArgs {
    /// 解析 Workflow Run ID（支持 NIXCACHE_RUN_ID 与 GITHUB_RUN_ID 级联回退）
    pub fn resolve_run_id(&self) -> Option<u64> {
        self.run_id
            .or_else(|| Env::parse_first(&["NIXCACHE_RUN_ID", "GITHUB_RUN_ID"]))
    }

    pub fn resolve_job_id(&self, default_job: &str) -> String {
        self.job_id
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get_first(&["NIXCACHE_JOB_ID", "GITHUB_JOB"]))
            .unwrap_or_else(|| default_job.to_string())
    }

    /// 解析 System 架构名称
    pub fn resolve_system(&self) -> Option<String> {
        self.system
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_SYSTEM"))
    }
}
