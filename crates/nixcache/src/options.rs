pub mod args;
pub mod error;

pub use args::{
    AuthTokenArgs, CachePolicyArgs, CacheSelectorArgs, DEFAULT_BASELINE_TTL, DEFAULT_SERVER_LISTEN,
    DEFAULT_SERVER_PORT, DEFAULT_UPSTREAM_CACHE, ListArgs, OciTargetArgs, OutputFormat,
    ServerBindArgs, SessionContextArgs, SigningKeyArgs,
};
pub use error::CliError;

/// 一个标签同时选择所有平台的根索引、非空分片及上传时间账本。
pub(crate) const DEFAULT_BASELINE_TAG: &str = "cache-index";

/// 本地脚本通过版本标记识别测试工具，防止旧版工具忽略测试端口后访问真实 GHCR。
pub const fn tool_version(version: &'static str) -> &'static str {
    if cfg!(feature = "test-ghcr") {
        "test-ghcr"
    } else {
        version
    }
}
