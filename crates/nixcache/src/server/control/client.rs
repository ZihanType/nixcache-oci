//! 只访问本机回环地址。授权仅从该仓库当前端口的 netrc 取得，不跟随重定向或系统代理。
use std::{
    fs,
    num::NonZeroU16,
    path::{Path, PathBuf},
    time::Duration,
};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{PublicKey, diagnostic, local_notice};
use nixcache_ghcr::ContentDigest;
use reqwest::{Client, Method, StatusCode, redirect::Policy};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

use super::{ControlError, control_error};
use crate::{
    diagnostic::render,
    server::{
        Check,
        error::{proxy_error, session_error},
        status::MAX_STATUS,
    },
};

#[derive(Debug, Args)]
pub struct BeforeBuild {
    #[arg(long)]
    port: NonZeroU16,
    #[arg(long,value_parser=invocation)]
    invocation: String,
    #[arg(long)]
    netrc_file: PathBuf,
}

fn invocation(raw: &str) -> Result<String, ControlError> {
    // 与代理 /_runs 协议一致，只能是一个路径段。
    if raw.is_empty() || raw.len() > 64 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return control_error::Invalid2 {
            field: "本次代理调用编号",
        }
        .fail();
    }
    Ok(raw.to_owned())
}

impl BeforeBuild {
    pub(crate) async fn run(self) -> Result<(), ControlError> {
        Endpoint::open(
            self.netrc_file,
            self.port,
            Some(self.invocation),
            Duration::from_secs(3),
        )
        .attach()?
        .status(None, None, false)
        .await
        .attach()
    }
}

pub(super) struct Endpoint {
    client: Client,
    pub(super) netrc: PathBuf,
    pub(super) base: String,
    pub(super) port: NonZeroU16,
}

struct Reply {
    status: StatusCode,
    bytes: Vec<u8>,
}

impl Reply {
    fn body(self, action: &'static str) -> Result<Vec<u8>, ControlError> {
        if self.status.is_success() {
            Ok(self.bytes)
        } else {
            control_error::Http2 {
                action,
                status: self.status,
            }
            .fail()
        }
    }
}

impl Endpoint {
    pub(super) fn new(index: &Path, port: NonZeroU16, scoped: bool) -> Result<Self, ControlError> {
        let id = if scoped {
            // 每次尝试使用独立的 128 位标识，同一常驻服务上的并行调用互不清除状态。
            let mut bytes = [0; 16];
            SystemRandom::new()
                .fill(&mut bytes)
                .context(session_error::Random2)
                .context(proxy_error::SessionFile2)
                .context(control_error::Proxy2)?;
            Some(format!("{:032x}", u128::from_be_bytes(bytes)))
        } else {
            None
        };
        Self::open(
            index.join(format!("local-{port}.netrc")),
            port,
            id,
            Duration::from_secs(30),
        )
        .attach()
    }

    fn open(
        netrc: PathBuf,
        port: NonZeroU16,
        id: Option<String>,
        budget: Duration,
    ) -> Result<Self, ControlError> {
        let mut base = format!("http://127.0.0.1:{port}");
        if let Some(id) = id {
            base.push_str("/_runs/");
            base.push_str(&id);
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(budget)
            .build()
            .map_err(reqwest::Error::without_url)
            .context(control_error::Request2 {
                action: "初始化"
            })?;
        Ok(Self {
            client,
            netrc,
            base,
            port,
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &'static str,
        action: &'static str,
    ) -> Result<Reply, ControlError> {
        let login =
            Zeroizing::new(fs::read_to_string(&self.netrc).context(control_error::ReadNetrc2)?);
        let mut fields = login.split_ascii_whitespace();
        let (
            Some("machine"),
            Some("127.0.0.1"),
            Some("login"),
            Some(user),
            Some("password"),
            Some(password),
            None,
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            return control_error::Netrc2.fail();
        };
        let mut response = self
            .client
            .request(method, format!("{}/{path}", self.base))
            .basic_auth(user, Some(password))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context(control_error::Request2 { action })?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context(control_error::Request2 { action })?
        {
            if chunk.len() > MAX_STATUS.saturating_sub(bytes.len()) {
                return Err(proxy_error::StatusTooLarge2
                    .build()
                    .context(control_error::Proxy2));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply { status, bytes })
    }

    pub(super) async fn close(&self) {
        let result = self
            .request(Method::DELETE, "_close", "释放调用")
            .await
            .attach()
            .and_then(|reply| reply.body("释放调用").attach());
        if let Err(error) = result {
            diagnostic!("未能释放本地代理调用，{}", render(&error));
        }
    }

    pub(super) async fn status(
        &self,
        pin: Option<&ContentDigest>,
        failure_dir: Option<&Path>,
        interactive: bool,
    ) -> Result<(), ControlError> {
        let state = self
            .request(Method::GET, "_status", "查询状态")
            .await
            .attach()
            .and_then(|reply| reply.body("查询状态").attach());
        let bytes = match state {
            Ok(bytes) => bytes,
            Err(error) if interactive && error.can_retry() => {
                diagnostic!("{}", render(&error));
                local_notice!(
                    "警告，命令已成功，旧代理已退出或不可达，无法核实本次读取。不会重放。"
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        Check {
            snapshot_digest: pin.cloned(),
            failure_directory: failure_dir.map(Path::to_path_buf),
            interactive_success: interactive,
            refresh_failure: false,
        }
        .inspect(&bytes)
        .context(control_error::Proxy2)
    }

    pub(super) async fn verify(
        &self,
        key: &PublicKey,
        pin: Option<&ContentDigest>,
        failure_dir: Option<&Path>,
    ) -> Result<(), ControlError> {
        let refresh = self
            .request(Method::POST, "_refresh", "刷新索引")
            .await
            .attach()?;
        if !refresh.status.is_success() {
            // 先检查已取得的响应。即使此时代理退出，也不能遗失完整性故障。
            let status = refresh.status;
            let error = control_error::Http2 {
                action: "刷新索引",
                status,
            }
            .build();
            diagnostic!("{}", render(&error));
            if refresh.bytes.is_empty() {
                self.status(pin, failure_dir, false).await.attach()?;
            } else {
                Check {
                    refresh_failure: true,
                    interactive_success: false,
                    snapshot_digest: None,
                    failure_directory: failure_dir.map(Path::to_path_buf),
                }
                .inspect(&refresh.bytes)
                .context(control_error::Proxy2)?;
            }
            return Err(error);
        }
        let remote = self
            .request(Method::GET, "public-key", "读取公钥")
            .await
            .attach()
            .and_then(|reply| reply.body("读取公钥").attach());
        let bytes = match remote {
            Ok(bytes) => bytes,
            Err(error) => {
                diagnostic!("{}", render(&error));
                self.status(pin, failure_dir, false).await.attach()?;
                return Err(error);
            }
        };
        if bytes.strip_suffix(b"\n").unwrap_or(&bytes) != key.as_str().as_bytes() {
            return control_error::PublicKey2.fail();
        }
        if pin.is_some() {
            self.status(pin, failure_dir, false).await.attach()?;
        }
        Ok(())
    }
}
