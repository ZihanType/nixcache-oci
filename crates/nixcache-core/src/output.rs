//! 三个成员共用文本输出约定。业务代码按用途选择宏，CLI 订阅器负责实际写入。
//! 格式字符串和参数仅生成 message 字段，禁止附带外部程序原文或凭据。

#[doc(hidden)]
pub use tracing::{info, warn};

pub const RESULT: &str = "nixcache::result";
pub const PUBLIC: &str = "nixcache::public";
pub const TERMINAL: &str = "nixcache::terminal";
pub const DIAGNOSTIC: &str = "nixcache::diagnostic";
pub const PRIVATE: &str = "nixcache::private";

/// 命令文本结果。原样写入标准输出并换行，供命令行用户或下游程序读取。
#[macro_export]
macro_rules! cli_result {
    ($($arg:tt)+) => {
        $crate::output::info!(target: $crate::output::RESULT, "{}", format_args!($($arg)+))
    };
}

/// 公开进度和提示。只允许公开 CI 可见的内容。
#[macro_export]
macro_rules! public_notice {
    ($($arg:tt)+) => {
        $crate::output::info!(target: $crate::output::PUBLIC, "{}", format_args!($($arg)+))
    };
}

/// 公开告警。不得包含原始错误、私有路径或第三方返回内容。
#[macro_export]
macro_rules! public_warning {
    ($($arg:tt)+) => {
        $crate::output::warn!(target: $crate::output::PUBLIC, "{}", format_args!($($arg)+))
    };
}

/// 仅在本机终端显示，不写入诊断文件。
#[macro_export]
macro_rules! local_notice {
    ($($arg:tt)+) => {
        $crate::output::info!(target: $crate::output::TERMINAL, "{}", format_args!($($arg)+))
    };
}

/// 在本机终端和私有诊断文件中记录故障详情。
#[macro_export]
macro_rules! diagnostic {
    ($($arg:tt)+) => {
        $crate::output::warn!(target: $crate::output::DIAGNOSTIC, "{}", format_args!($($arg)+))
    };
}

/// 仅追加到显式指定的私有诊断文件，不在终端重复显示。
#[macro_export]
macro_rules! private_diagnostic {
    ($($arg:tt)+) => {
        $crate::output::warn!(target: $crate::output::PRIVATE, "{}", format_args!($($arg)+))
    };
}
