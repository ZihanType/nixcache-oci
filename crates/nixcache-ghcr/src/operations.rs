//! 仅在受信工作流显式启用时，按发出的 HTTP 请求记录远端成本。日志留在 Runner 私有目录。
use nixcache_core::public_warning;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::Method;
use reqwest::{Error, RequestBuilder, Response};
use serde::Serialize;
use serde_json::to_vec;
use sha2::{Digest, Sha256};
use tokio::time::sleep;

/// `None` 表示系统时间早于纪元，观测记录省略时间戳但仍记录独立计时的耗时。
fn timestamp() -> Option<u128> {
    #[expect(
        clippy::disallowed_methods,
        reason = "仅供请求统计使用，时钟早于纪元时省略时间戳，耗时由单调时钟提供"
    )]
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(elapsed.as_millis())
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum RequestKind {
    Manifest,
    Head,
    Download,
    Write,
}

#[derive(Serialize)]
struct RequestEvent {
    at: Option<u128>,
    ms: u128,
    kind: RequestKind,
    key: Option<String>,
    status: Option<u16>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename = "wait")]
struct WaitEvent {
    at: Option<u128>,
    ms: u128,
    retry: bool,
}

/// 克隆客户端时共用同一条日志，独立创建的客户端分别记录。
#[derive(Clone, Debug, Default)]
pub(super) struct Operations(Option<Arc<Mutex<File>>>);

impl Operations {
    pub(super) fn open(path: &Path) -> Self {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(file) => Self(Some(Arc::new(Mutex::new(file)))),
            Err(_) => {
                public_warning!("警告：无法创建远端计量日志");
                Self::default()
            }
        }
    }

    pub(super) async fn registry(&self, builder: RequestBuilder) -> Result<Response, Error> {
        let Some(file) = &self.0 else {
            return builder.send().await;
        };
        let (client, request) = builder.build_split();
        let request = request?;
        // 仅以 OCI 资源名的散列去重。不得记录 URL、认证参数、仓库名或原始摘要。
        let path = request.url().path();
        let (kind, resource) = if matches!(*request.method(), Method::GET | Method::HEAD) {
            if let Some((_, name)) = path.rsplit_once("/manifests/") {
                (RequestKind::Manifest, Some(name))
            } else if let Some((_, name)) = path.rsplit_once("/blobs/") {
                let kind = if request.method() == Method::HEAD {
                    RequestKind::Head
                } else {
                    RequestKind::Download
                };
                (kind, Some(name))
            } else {
                return client.execute(request).await;
            }
        } else {
            (RequestKind::Write, None)
        };
        let key = resource.map(|s| URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes())));
        let started = timestamp();
        let clock = Instant::now();
        let result = client.execute(request).await;
        #[expect(
            clippy::disallowed_methods,
            reason = "只为统计提取 HTTP 状态码，原始请求结果完整返回给调用方"
        )]
        let status = result.as_ref().ok().map(|r| r.status().as_u16());
        let event = RequestEvent {
            at: started,
            ms: clock.elapsed().as_millis(),
            kind,
            key,
            status,
        };
        write(file, event);
        result
    }

    // 只有真正等待后才计入退避，区分重试和等待已提交标签可见等其他显式等待。
    pub(super) async fn pause(&self, delay: Duration, retry: bool) {
        let at = timestamp();
        let clock = Instant::now();
        sleep(delay).await;
        if let Some(file) = &self.0 {
            write(
                file,
                WaitEvent {
                    at,
                    ms: clock.elapsed().as_millis(),
                    retry,
                },
            );
        }
    }
}

fn write(file: &Mutex<File>, event: impl Serialize) {
    if let Ok(mut bytes) = to_vec(&event) {
        bytes.push(b'\n');
        if !file
            .lock()
            .is_ok_and(|mut file| file.write_all(&bytes).is_ok())
        {
            public_warning!("警告：远端计量不完整");
        }
    }
}
