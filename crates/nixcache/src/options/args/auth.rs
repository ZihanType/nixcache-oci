use std::{
    fs,
    io::{self, IsTerminal},
    path::PathBuf,
    process::Command,
};

use clap::Args;
use nixcache_ghcr::RegistryCredentials;
use zeroize::Zeroizing;

use crate::options::CliError;

#[derive(Args, Clone, Debug, Default)]
pub struct AuthTokenArgs {
    /// GHCR 令牌交换使用的用户名
    #[arg(long)]
    pub registry_username: Option<String>,
    /// 包含一行 GitHub 令牌的受限文件或已打开的文件描述符路径
    #[arg(long, conflicts_with_all=["github_token_stdin","github_token_stored"])]
    pub github_token_file: Option<PathBuf>,
    /// 从匿名管道读取一行令牌
    #[arg(long, conflicts_with = "github_token_stored")]
    pub github_token_stdin: bool,
    /// 仅个人设备读取操作可以选择系统凭据库
    #[arg(long)]
    pub github_token_stored: bool,
}

impl AuthTokenArgs {
    pub fn resolve_token(&self) -> Result<Zeroizing<String>, CliError> {
        let raw = if let Some(path) = &self.github_token_file {
            Zeroizing::new(
                fs::read_to_string(path)
                    .map_err(|_| CliError::InvalidInput("无法读取 GitHub 令牌文件"))?,
            )
        } else if self.github_token_stdin && !io::stdin().is_terminal() {
            let mut line = Zeroizing::new(String::new());
            io::stdin().read_line(&mut line)?;
            line
        } else {
            return Err(CliError::InvalidInput(
                "请显式指定 --github-token-file 或通过管道使用 --github-token-stdin",
            ));
        };
        let token = raw.trim();
        if token.is_empty() || token.contains(char::is_whitespace) || token.starts_with("nco1_") {
            return Err(CliError::InvalidInput("GitHub 令牌格式无效"));
        }
        Ok(Zeroizing::new(token.to_owned()))
    }

    pub fn resolve_credentials(&self) -> Result<RegistryCredentials, CliError> {
        let secret = self.resolve_token()?;
        Ok(match self.registry_username.as_deref() {
            Some(username) => RegistryCredentials::with_username(username, secret.as_str()),
            None => RegistryCredentials::new(secret.as_str()),
        })
    }
}

/// gh 的原生认证协议仅在这个子进程中使用，外部登录态不能补齐令牌。
pub(crate) fn github(token: &str) -> Command {
    let mut command = Command::new("gh");
    command
        .env_remove("GITHUB_TOKEN")
        .env("GH_TOKEN", token)
        .env("GH_HOST", "github.com")
        .env("GH_PROMPT_DISABLED", "1");
    command
}
