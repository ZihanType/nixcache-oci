pub mod closure;
pub(crate) mod diagnostic;
pub mod discovery;
pub mod driver;
pub mod exporter;
pub mod filter;
pub(crate) mod official;
pub(crate) mod signing;

pub use closure::{CaptureMode, ClosureEngine};
pub use discovery::resolve_flake_output_hashes;
pub use driver::NixCli;
pub use exporter::{ParallelExportConfig, ParallelExporter};

// 延续 Nix 路径查询和签名每批 128 条的上限，给命令行中的环境变量和其他参数留出空间。
pub(crate) const STORE_PATH_BATCH_SIZE: usize = 128;
