//! 只在 path-info 无法取得属性时尝试求值，任何未解析的属性都不能扩大筛选范围。
use std::{
    fmt, io,
    process::ExitStatus,
    str::{self, Utf8Error},
};

use error2::prelude::*;
use nixcache_core::{StoreHash, TypeError, parse_store_hash_from_path};
use tokio::{fs::canonicalize, process::Command};

use super::driver::path_hashes;
use crate::{
    BuilderError,
    error::{CommandStderr, builder_error},
    validation::export_error,
};

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ResolutionError {
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Utf8 {
        source: Utf8Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Path { source: TypeError },
    #[error2(display("Nix 退出 {status}"))]
    Exit {
        status: ExitStatus,
        stderr: CommandStderr,
        backtrace: Backtrace,
    },
    #[error2(display("返回空路径集合"))]
    Empty { backtrace: Backtrace },
    #[error2(display("{source}"))]
    Metadata { source: Box<BuilderError> },
}

#[derive(Debug)]
pub struct AttributeError {
    attribute: String,
    info: ResolutionError,
    eval: ResolutionError,
}
impl std::fmt::Display for AttributeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            attribute,
            info,
            eval,
            ..
        } = self;
        write!(
            f,
            "{attribute}，path-info 失败 {}，eval 失败 {}",
            info.backtrace().error_message(),
            eval.backtrace().error_message()
        )
    }
}

#[derive(Debug)]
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
    let output = Command::new("nix")
        .args(args)
        .output()
        .await
        .context(resolution_error::Io2)?;
    if !output.status.success() {
        return resolution_error::Exit2 {
            status: output.status,
            stderr: output.stderr,
        }
        .fail();
    }
    Ok(output.stdout)
}
async fn info(target: &str) -> Result<Vec<StoreHash>, ResolutionError> {
    let body = query(&["path-info", "--accept-flake-config", "--json", target])
        .await
        .attach()?;
    let hashes = path_hashes(str::from_utf8(&body).context(resolution_error::Utf82)?)
        .map_err(Box::new)
        .context(resolution_error::Metadata2)?;
    if hashes.is_empty() {
        return resolution_error::Empty2.fail();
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
    .await
    .attach()?;
    parse_store_hash_from_path(
        str::from_utf8(&body)
            .context(resolution_error::Utf82)?
            .trim(),
    )
    .context(resolution_error::Path2)
}

pub async fn resolve_flake_output_hashes(
    flake_path: &str,
    attributes: &[String],
) -> Result<Vec<StoreHash>, BuilderError> {
    if attributes.is_empty() {
        return Err(export_error::MissingAttributes2
            .build()
            .context(builder_error::Export2));
    }
    let path = canonicalize(flake_path).await.context(builder_error::Io2)?;
    let mut hashes = Vec::new();
    let mut errors: Option<FlakeErrors> = None;
    for attribute in attributes {
        let target = format!("path:{}#{attribute}", path.display());
        match info(&target).await.attach() {
            Ok(known) => hashes.extend(known),
            Err(info) => match eval(&target).await.attach() {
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
        Some(e) => Err(e.context(builder_error::Flake2)),
        None => Ok(hashes),
    }
}

impl std::error::Error for FlakeErrors {}

impl std::error::Error for AttributeError {}
