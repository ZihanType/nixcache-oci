//! 仅管理员在本机调用 cf。令牌明文只在登记成功时输出一次。
use std::{error::Error, process::Command};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::{Args, Subcommand};
use nixcache_core::metadata::device_verifier;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::from_slice;
use zeroize::Zeroizing;

#[derive(Args, Debug)]
pub struct Device {
    /// 指定要管理的 D1 数据库 UUID
    #[arg(long, env = "NIXCACHE_D1_ID", hide_env_values = true)]
    database: String,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand, Debug)]
enum Operation {
    /// 登记新设备。标准输出仅包含本机生成的长期只读令牌
    Register { name: String },
    /// 列出仍有读取权限的设备
    List,
    /// 撤销指定设备的元数据读取权限
    Revoke { name: String },
}

#[derive(Deserialize)]
struct Query {
    success: bool,
    results: Vec<Row>,
}

#[derive(Deserialize)]
pub(crate) struct Row {
    pub(crate) name: String,
}

pub(crate) fn query(
    database: &str,
    sql: &str,
    params: &[&str],
) -> Result<Vec<Row>, Box<dyn Error>> {
    let mut command = Command::new("cf");
    command.args(["d1", "query", database, "--sql", sql]);
    if !params.is_empty() {
        command.arg("--params").args(params);
    }
    let output = command.output().map_err(|_| "无法启动 cf")?;
    let result = from_slice::<[Query; 1]>(&output.stdout);
    if output.status.success()
        && let Ok([query]) = result
        && query.success
    {
        return Ok(query.results);
    }
    Err("cf 未能确认操作，请核对 D1、管理员权限和操作参数".into())
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub(crate) fn valid_database(db: &str) -> bool {
    !db.is_empty() && !db.starts_with('-') && db.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

pub fn run(args: Device) -> Result<(), Box<dyn Error>> {
    let db = &args.database;
    if !valid_database(db) {
        return Err("请提供有效的 D1 数据库 UUID".into());
    }
    if let Operation::Register { name } | Operation::Revoke { name } = &args.command
        && !valid_name(name)
    {
        return Err("设备名仅允许字母、数字、点、连字符和下划线".into());
    }
    match args.command {
        Operation::Register { name } => {
            // 与本地会话口令同样采用 256 位系统随机数，前缀用于在发送前识别凭据种类。
            let mut random = Zeroizing::new([0u8; 32]);
            SystemRandom::new()
                .fill(random.as_mut())
                .map_err(|_| "无法生成随机令牌")?;
            let token = Zeroizing::new(format!("nco1_{}", URL_SAFE_NO_PAD.encode(random.as_ref())));
            let verifier = device_verifier(&token).ok_or("无法生成设备校验值")?;
            let rows = query(
                db,
                "INSERT INTO read_devices(name, verifier) VALUES (?, ?) RETURNING name",
                &[&name, &verifier],
            )?;
            if rows.len() != 1 || rows[0].name != name {
                return Err("设备登记未确认".into());
            }
            println!("{}", token.as_str());
        }
        Operation::List => {
            for row in query(db, "SELECT name FROM read_devices ORDER BY name", &[])? {
                println!("{}", row.name);
            }
        }
        Operation::Revoke { name } => {
            if query(
                db,
                "DELETE FROM read_devices WHERE name = ? RETURNING name",
                &[&name],
            )?
            .is_empty()
            {
                return Err("未找到已登记的设备".into());
            }
        }
    }
    Ok(())
}
