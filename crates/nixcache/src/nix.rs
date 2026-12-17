use crate::error::BuilderError;

pub mod closure;
pub mod discovery;
pub mod driver;
pub mod exporter;
pub mod filter;
pub(crate) mod official;

pub use closure::{CaptureMode, ClosureEngine};
pub use discovery::resolve_flake_output_hashes;
pub use driver::NixCli;
pub use exporter::{ParallelExportConfig, ParallelExporter};

/// 便捷函数：获取当前系统架构
pub async fn get_system() -> Result<String, BuilderError> {
    NixCli.current_system().await
}
