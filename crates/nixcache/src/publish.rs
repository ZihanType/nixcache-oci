//! 原收尾命令仍需读取冲突诊断。构建代理不调用此协议。
use std::path::Path;

use serde::Serialize;
use serde_json::to_writer;
use thiserror::Error;

use crate::{
    artifact::private_file,
    metadata::{MetadataClient, MetadataError},
};

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("无法保存冲突诊断")]
    Configuration,
    #[error(transparent)]
    Metadata(#[from] MetadataError),
}
use PublishError::Configuration;

fn save_private(path: &Path, data: &impl Serialize) -> Result<(), PublishError> {
    let file = private_file(path).map_err(|_| Configuration)?;
    to_writer(file, data).map_err(|_| Configuration)
}

/// 即使发生冲突的 Runner 已退出，收尾任务仍能判定本轮失败。诊断文件只允许本人读取。
pub async fn check_round(input: &Path, diagnostics: Option<&Path>) -> Result<(), PublishError> {
    if save_conflicts(&MetadataClient::from_actions(input)?, diagnostics).await? {
        return Err(MetadataError::Conflict.into());
    }
    Ok(())
}

pub(crate) async fn save_conflicts(
    client: &MetadataClient,
    diagnostics: Option<&Path>,
) -> Result<bool, PublishError> {
    let conflicts = client.conflicts().await?;
    if !conflicts.is_empty()
        && let Some(path) = diagnostics
    {
        save_private(path, &conflicts)?;
    }
    Ok(!conflicts.is_empty())
}
