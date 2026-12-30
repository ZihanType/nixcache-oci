//! 单文件和目录模式的输入输出参数互斥。
use std::path::PathBuf;

use clap::{Args, Error, error::ErrorKind};

use crate::options::args::parsed_args;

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
