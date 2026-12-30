//! 只在 path-info 无法取得属性时尝试求值，任何未解析的属性都不能扩大筛选范围。
use error2::prelude::*;
use std::{
    fmt, io,
    process::ExitStatus,
    str::{self, Utf8Error},
};

use nixcache_core::{StoreHash, TypeError, validate_store_path};
use thiserror::Error;
use tokio::{fs::canonicalize, process::Command};

use super::driver::path_hashes;
use crate::{BuilderError, error::CommandStderr, validation::ExportError};

#[derive(Debug, Error)]
pub enum ResolutionError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    #[error(transparent)]
    Path(#[from] TypeError),
    #[error("Nix 退出 {status}")]
    Exit {
        status: ExitStatus,
        stderr: CommandStderr,
    },
    #[error("返回空路径集合")]
    Empty,
    #[error(transparent)]
    Metadata(#[from] Box<BuilderError>),
}

#[derive(Debug, Error)]
#[error("{attribute}，path-info 失败 {info}，eval 失败 {eval}")]
pub struct AttributeError {
    attribute: String,
    info: ResolutionError,
    eval: ResolutionError,
}

#[derive(Debug, Error)]
pub struct FlakeErrors {
    first: Box<AttributeError>,
    rest: Vec<AttributeError>,
}
impl fmt::Display for FlakeErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "无法解析 Flake 属性 {}", self.first)?;
        for failure in &self.rest {
            write!(f, "\n{failure}")?;
        }
        Ok(())
    }
}

async fn query(args: &[&str]) -> Result<Vec<u8>, ResolutionError> {
    let output = Command::new("nix").args(args).output().await?;
    if !output.status.success() {
        return Err(ResolutionError::Exit {
            status: output.status,
            stderr: output.stderr.into(),
        });
    }
    Ok(output.stdout)
}
async fn info(target: &str) -> Result<Vec<StoreHash>, ResolutionError> {
    let body = query(&["path-info", "--accept-flake-config", "--json", target]).await?;
    let hashes = path_hashes(str::from_utf8(&body)?).map_err(Box::new)?;
    if hashes.is_empty() {
        return Err(ResolutionError::Empty);
    }
    Ok(hashes)
}
async fn eval(target: &str) -> Result<StoreHash, ResolutionError> {
    let body = query(&[
        "eval",
        "--accept-flake-config",
        "--raw",
        &format!("{target}.outPath"),
    ])
    .await?;
    Ok(validate_store_path(str::from_utf8(&body)?.trim()).attach()?)
}

pub async fn resolve_flake_output_hashes(
    flake_path: &str,
    attributes: &[String],
) -> Result<Vec<StoreHash>, BuilderError> {
    if attributes.is_empty() {
        return Err(BuilderError::Export(ExportError::MissingAttributes));
    }
    let path = canonicalize(flake_path).await?;
    let mut hashes = Vec::new();
    let mut errors: Option<FlakeErrors> = None;
    for attribute in attributes {
        let target = format!("path:{}#{attribute}", path.display());
        match info(&target).await {
            Ok(known) => hashes.extend(known),
            Err(info) => match eval(&target).await {
                Ok(hash) => hashes.push(hash),
                Err(eval) => {
                    let failure = AttributeError {
                        attribute: attribute.clone(),
                        info,
                        eval,
                    };
                    if let Some(errors) = &mut errors {
                        errors.rest.push(failure);
                    } else {
                        errors = Some(FlakeErrors {
                            first: Box::new(failure),
                            rest: vec![],
                        });
                    }
                }
            },
        }
    }
    match errors {
        Some(e) => Err(e.into()),
        None => Ok(hashes),
    }
}
