//! 管理员直接通过 cf 操作目标 D1，普通设备和 CI 身份均不能通过 Worker 切换。
use std::error::Error;

use clap::Args;

use crate::device::{query, valid_database};

#[derive(Args, Debug)]
pub struct ReuseMode {
    /// 指定要管理的 D1 数据库 UUID
    #[arg(long, env = "NIXCACHE_D1_ID", hide_env_values = true)]
    database: String,
    /// 切换到批量或逐项登记。省略时只读当前模式
    #[arg(value_parser = ["batch", "single"])]
    mode: Option<String>,
}

pub fn run(args: ReuseMode) -> Result<(), Box<dyn Error>> {
    let db = &args.database;
    if !valid_database(db) {
        return Err("请提供有效的 D1 数据库 UUID".into());
    }
    let rows = match args.mode.as_deref() {
        Some(mode) => query(
            db,
            "UPDATE reuse_policy SET mode = ? WHERE singleton = 1 RETURNING mode AS name",
            &[mode],
        )?,
        None => query(
            db,
            "SELECT mode AS name FROM reuse_policy WHERE singleton = 1",
            &[],
        )?,
    };
    let [row] = rows.as_slice() else {
        return Err("未能确认复用登记模式".into());
    };
    if !matches!(row.name.as_str(), "batch" | "single")
        || args.mode.is_some_and(|expected| expected != row.name)
    {
        return Err("未能确认复用登记模式".into());
    }
    println!("{}", row.name);
    Ok(())
}
