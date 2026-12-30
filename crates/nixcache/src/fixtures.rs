//! 仅在隔离测试二进制中编译。每个子进程启动时注入一次，缺少端口时拒绝连接。
use std::{num::NonZeroU16, path::PathBuf, sync::OnceLock};

use clap::Args;

#[derive(Args, Default, Debug)]
pub struct Fixtures {
    #[arg(long, global = true)]
    pub test_ghcr_port: Option<NonZeroU16>,
    #[arg(long, global = true)]
    pub test_vault: Option<PathBuf>,
    #[arg(long, global = true)]
    pub test_dialog: Option<PathBuf>,
    #[arg(long, global = true)]
    pub test_time: Option<i64>,
    #[arg(long, global = true)]
    pub test_verify_at: Option<i64>,
    #[arg(long, global = true)]
    pub test_fast_zstd: bool,
}

static FIXTURES: OnceLock<Fixtures> = OnceLock::new();

pub fn install(value: Fixtures) {
    FIXTURES.set(value).expect("测试依赖只注入一次");
}

pub(crate) fn get() -> &'static Fixtures {
    FIXTURES.get_or_init(Fixtures::default)
}
