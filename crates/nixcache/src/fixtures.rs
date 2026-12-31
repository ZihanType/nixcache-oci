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
    pub test_time: Option<i64>,
    #[arg(long, global = true)]
    pub test_verify_at: Option<i64>,
    #[arg(long, global = true)]
    pub test_fast_zstd: bool,
    #[arg(long, global = true)]
    pub test_compressions: Option<PathBuf>,
}

/// 压测仅按原始内容统计压缩启动次数，避免误用已去重的上传次数。
pub(crate) fn record_compression(hash: &str, size: u64) {
    use std::{fs::OpenOptions, io::Write};
    if let Some(path) = &get().test_compressions {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("打开压测记录");
        file.write_all(format!("{hash} {size}\n").as_bytes())
            .expect("写入压测记录");
    }
}

static FIXTURES: OnceLock<Fixtures> = OnceLock::new();

pub fn install(value: Fixtures) {
    FIXTURES.set(value).expect("测试依赖只注入一次");
}

pub(crate) fn get() -> &'static Fixtures {
    FIXTURES.get_or_init(Fixtures::default)
}
