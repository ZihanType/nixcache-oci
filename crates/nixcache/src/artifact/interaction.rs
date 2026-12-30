//! 解密和报告共享交互选项。仅在真正读密钥时才执行外部操作。
use std::path::PathBuf;

use clap::{Args, Error, error::ErrorKind};

use crate::options::args::parsed_args;

#[derive(Args)]
struct Fields {
    #[arg(from_global)]
    artifact_key_file: Option<PathBuf>,
    #[arg(from_global)]
    artifact_key_stored: bool,
    /// 从加密备份读取本地附件密钥
    #[arg(long, conflicts_with_all = ["artifact_key_file", "artifact_key_stored"])]
    backup: Option<PathBuf>,
    /// 禁止询问密码或交互解锁凭据库
    #[arg(long, conflicts_with_all = ["backup", "allow_dialog"])]
    non_interactive: bool,
    /// 允许本机窗口询问备份密码或授权读取已保存的附件密钥
    #[arg(long, conflicts_with = "artifact_key_file")]
    allow_dialog: bool,
}

#[derive(Args)]
struct Paths {
    #[arg(required_unless_present = "input_dir", conflicts_with_all = ["input_dir", "output_dir"])]
    input: Option<PathBuf>,
    #[arg(long, requires = "input")]
    output: Option<PathBuf>,
    /// 递归解密目录内的普通 .enc 文件
    #[arg(long, requires = "output_dir", conflicts_with = "output")]
    input_dir: Option<PathBuf>,
    /// 在独立目录内保留相对路径，禁止覆盖
    #[arg(long, requires = "input_dir")]
    output_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Destination {
    Single {
        input: PathBuf,
        output: Option<PathBuf>,
    },
    Directory {
        input: PathBuf,
        output: PathBuf,
    },
}

parsed_args!(Destination, Paths);
impl TryFrom<Paths> for Destination {
    type Error = Error;
    fn try_from(raw: Paths) -> Result<Self, Error> {
        match (raw.input, raw.output, raw.input_dir, raw.output_dir) {
            (Some(input), output, None, None) => Ok(Self::Single { input, output }),
            (None, None, Some(input), Some(output)) => Ok(Self::Directory { input, output }),
            _ => Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "请指定单文件或一对独立的输入输出目录",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum PasswordInput {
    Terminal,
    Dialog,
}

#[derive(Debug)]
pub enum Access {
    Default,
    Silent,
    Authorize,
}

#[derive(Debug)]
pub enum KeyOptions {
    Unspecified,
    File(PathBuf),
    Stored(Access),
    Backup(PathBuf, PasswordInput),
}

parsed_args!(KeyOptions, Fields);
impl TryFrom<Fields> for KeyOptions {
    type Error = Error;

    fn try_from(raw: Fields) -> Result<Self, Error> {
        use Access::*;
        use PasswordInput::*;
        match (
            raw.artifact_key_file,
            raw.artifact_key_stored,
            raw.backup,
            raw.allow_dialog,
            raw.non_interactive,
        ) {
            (None, false, None, false, _) => Ok(Self::Unspecified),
            (Some(path), false, None, false, _) => Ok(Self::File(path)),
            (None, true, None, false, false) => Ok(Self::Stored(Default)),
            (None, true, None, false, true) => Ok(Self::Stored(Silent)),
            (None, true, None, true, false) => Ok(Self::Stored(Authorize)),
            (None, false, Some(path), false, false) => Ok(Self::Backup(path, Terminal)),
            (None, false, Some(path), true, false) => Ok(Self::Backup(path, Dialog)),
            _ => Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "密钥来源冲突或交互选项不适用，--allow-dialog 需要 --backup 或 --artifact-key-stored",
            )),
        }
    }
}
