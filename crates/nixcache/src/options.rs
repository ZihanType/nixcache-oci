pub mod args;
pub mod error;
pub mod resolve;

pub use args::{
    AuthTokenArgs, CachePolicyArgs, CacheSelectorArgs, DEFAULT_BASELINE_TAG, DEFAULT_BASELINE_TTL,
    DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT, DEFAULT_UPSTREAM_CACHE, ListArgs, OciTargetArgs,
    OutputFormat, ServerBindArgs, SessionContextArgs, SigningKeyArgs,
};
pub use error::CliError;
pub use resolve::{AsyncResolve, Resolve};

/// 本地脚本通过版本标记识别测试工具，防止旧版工具忽略测试端口后访问真实 GHCR。
pub const fn tool_version(version: &'static str) -> &'static str {
    if cfg!(feature = "test-ghcr") {
        "test-ghcr"
    } else {
        version
    }
}
