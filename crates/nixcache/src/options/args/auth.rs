use crate::options::error::cli_error;
use error2::prelude::*;
use std::{
    fs,
    io::{self, IsTerminal},
    path::PathBuf,
    process::Command,
};

use clap::{Args, Error, error::ErrorKind};
use nixcache_ghcr::RegistryCredentials;
use zeroize::Zeroizing;

use crate::options::CliError;

#[derive(Args)]
struct TokenFields {
    /// GHCR 令牌交换使用的用户名
    #[arg(long)]
    pub registry_username: Option<String>,
    /// 包含一行 GitHub 令牌的受限文件或已打开的文件描述符路径
    #[arg(long, conflicts_with = "github_token_stdin")]
    pub github_token_file: Option<PathBuf>,
    /// 从匿名管道读取一行令牌
    #[arg(long)]
    pub github_token_stdin: bool,
}

#[derive(Clone, Debug)]
enum TokenSource {
    File(PathBuf),
    Pipe,
}

#[derive(Clone, Debug, Default)]
pub struct AuthTokenArgs {
    source: Option<TokenSource>,
    registry_username: Option<String>,
}

parsed_args!(AuthTokenArgs, TokenFields);

impl TryFrom<TokenFields> for AuthTokenArgs {
    type Error = Error;
    fn try_from(raw: TokenFields) -> Result<Self, Error> {
        let source = match (raw.github_token_file, raw.github_token_stdin) {
            (Some(path), false) => Some(TokenSource::File(path)),
            (None, true) => Some(TokenSource::Pipe),
            (None, false) => None,
            (Some(_), true) => {
                return Err(Error::raw(
                    ErrorKind::ArgumentConflict,
                    "只能选择一种 GitHub 令牌来源",
                ));
            }
        };
        if raw.registry_username.as_deref().is_some_and(|name| {
            name.is_empty()
                || name.contains([':', '\r', '\n'])
                || name.contains(char::is_whitespace)
                || name.contains(char::is_control)
        }) {
            return Err(Error::raw(ErrorKind::InvalidValue, "无效的仓库用户名"));
        }
        Ok(Self {
            source,
            registry_username: raw.registry_username,
        })
    }
}

#[derive(Args)]
struct ReadTokenFields {
    #[command(flatten)]
    auth: AuthTokenArgs,
    /// 从系统凭据库读取个人 GHCR 令牌。代理需同时指定 --personal
    #[arg(long, conflicts_with_all = ["github_token_file", "github_token_stdin", "registry_username"])]
    github_token_stored: bool,
}

#[derive(Clone, Debug)]
pub enum ReadTokenArgs {
    Explicit(AuthTokenArgs),
    Stored,
}

parsed_args!(ReadTokenArgs, ReadTokenFields);

impl TryFrom<ReadTokenFields> for ReadTokenArgs {
    type Error = Error;

    fn try_from(fields: ReadTokenFields) -> Result<Self, Error> {
        if !fields.github_token_stored {
            return Ok(Self::Explicit(fields.auth));
        }
        if fields.auth.source.is_some() || fields.auth.registry_username.is_some() {
            return Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "读取系统凭据时不能另传令牌或仓库用户名",
            ));
        }
        Ok(Self::Stored)
    }
}

impl AuthTokenArgs {
    pub(crate) fn pipe(&self) -> bool {
        matches!(self.source, Some(TokenSource::Pipe))
    }

    pub fn resolve_token(&self) -> Result<Zeroizing<String>, CliError> {
        let raw = match &self.source {
            Some(TokenSource::File(path)) => {
                Zeroizing::new(fs::read_to_string(path).context(cli_error::TokenFile2)?)
            }
            Some(TokenSource::Pipe) if !io::stdin().is_terminal() => {
                let mut line = Zeroizing::new(String::new());
                io::stdin().read_line(&mut line).context(cli_error::Io2)?;
                line
            }
            Some(TokenSource::Pipe) | None => {
                return cli_error::MissingToken2.fail();
            }
        };
        let token = raw.trim();
        if token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || token.starts_with("nco1_")
        {
            return cli_error::TokenSyntax2.fail();
        }
        Ok(Zeroizing::new(token.to_owned()))
    }

    pub fn resolve_credentials(&self) -> Result<RegistryCredentials, CliError> {
        let secret = self.resolve_token().attach()?;
        self.credentials(&secret).attach()
    }

    pub(crate) fn credentials(&self, secret: &str) -> Result<RegistryCredentials, CliError> {
        match self.registry_username.as_deref() {
            Some(username) => RegistryCredentials::with_username(username, secret).attach(),
            None => RegistryCredentials::new(secret).attach(),
        }
        .context(cli_error::RegistryCredentials2)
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
