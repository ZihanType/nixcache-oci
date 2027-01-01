//! 本机控制命令仅接受结构化的安全字段，绝不把 HTTP 响应正文作为终端文本。
use std::{
    io::{self, Read},
    path::PathBuf,
};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{
    diagnostic,
    json::{JsonError, from_slice},
    local_notice, widen,
};
use nixcache_ghcr::ContentDigest;
use serde::Deserialize;

use super::{
    error::{ProxyError, proxy_error, proxy_index_error},
    health::{Failure, Reason},
};
use crate::diagnostic::render;

#[derive(Args, Debug)]
pub struct Check {
    /// 读取刷新失败的响应。完整性故障不能降级
    #[arg(long,conflicts_with_all=["snapshot_digest","interactive_success"])]
    pub(super) refresh_failure: bool,
    /// 普通交互命令已成功，不允许自动重放
    #[arg(long, conflicts_with = "snapshot_digest")]
    pub(super) interactive_success: bool,
    #[arg(long,value_parser=ContentDigest::parse)]
    pub(super) snapshot_digest: Option<ContentDigest>,
    /// 常驻代理显式指定的故障记录位置，只有报告读取故障时才向用户显示
    #[arg(long)]
    pub(super) failure_directory: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Report {
    remote_connected: Option<bool>,
    integrity_error: bool,
    snapshot_digest: Option<ContentDigest>,
    failure: Option<Failure>,
}

// 状态协议只包含短标识符、分类和计数，限制为 64 KiB，另读一字节判断超限。
pub(super) const MAX_STATUS: usize = 64 << 10;
impl Check {
    pub fn run(self) -> Result<(), ProxyError> {
        let mut bytes = Vec::new();
        io::stdin()
            .take(widen(MAX_STATUS).saturating_add(1))
            .read_to_end(&mut bytes)
            .context(proxy_error::Io2)?;
        self.inspect(&bytes).attach()
    }

    pub(super) fn inspect(&self, bytes: &[u8]) -> Result<(), ProxyError> {
        if bytes.len() > MAX_STATUS {
            return proxy_error::StatusTooLarge2.fail();
        }
        let report: Report = from_slice(bytes).map_err(|error| {
            let source = match &error {
                JsonError::Schema { source, .. }
                | JsonError::Syntax { source, .. }
                | JsonError::DuplicateKey { source, .. }
                | JsonError::Encode { source, .. } => source,
            };
            proxy_error::InvalidStatus2 {
                line: source.line(),
                column: source.column(),
            }
            .build()
        })?;
        if (report.failure.is_some()
            || report.integrity_error
            || report.remote_connected == Some(false))
            && let Some(path) = &self.failure_directory
        {
            local_notice!("常驻代理故障记录目录 {}", path.display());
        }
        if let Some(failure) = report.failure {
            diagnostic!("代理报告{failure}");
        }
        if report.integrity_error || report.failure.is_some_and(|f| f.reason.integrity()) {
            return Err(proxy_index_error::Integrity2
                .build()
                .context(proxy_error::Index2));
        }
        if let Some(expected) = &self.snapshot_digest
            && report.snapshot_digest.as_ref() != Some(expected)
        {
            diagnostic!("代理未使用指定的生产清单，已停止");
            return Err(proxy_index_error::Integrity2
                .build()
                .context(proxy_error::Index2));
        }
        if !self.refresh_failure
            && report.remote_connected == Some(true)
            && report.failure.is_none()
        {
            return Ok(());
        }
        let reason = report.failure.map_or(Reason::Unavailable, |f| f.reason);
        let unavailable = proxy_index_error::Remote2 { reason }
            .build()
            .context(proxy_error::Index2);
        if self.interactive_success && report.remote_connected == Some(false) {
            diagnostic!("{}", render(&unavailable));
            local_notice!("警告，命令已成功，但代理报告本次缓存读取失败。保留命令结果，不会重放。");
            return Ok(());
        }
        Err(unavailable)
    }
}
