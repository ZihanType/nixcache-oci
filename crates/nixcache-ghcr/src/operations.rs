//! 仅在受信工作流显式启用时，按发出的 HTTP 请求记录远端成本。日志留在 Runner 私有目录。
use std::{
    env,
    fs::{File, OpenOptions},
    io::Write,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::Method;
use nixcache_core::metadata::{D1_HEADER, D1Cost, Route};
use reqwest::{Error, RequestBuilder, Response};
use serde_json::{Value, from_slice, json, to_vec};
use sha2::{Digest, Sha256};
use tokio::time::sleep;

fn journal() -> Option<&'static Mutex<File>> {
    static JOURNAL: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    JOURNAL
        .get_or_init(|| {
            let path = env::var_os("NIXCACHE_OPERATIONS").filter(|p| !p.is_empty())?;
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path) {
                Ok(file) => Some(Mutex::new(file)),
                Err(_) => {
                    eprintln!("警告：无法创建远端计量日志");
                    None
                }
            }
        })
        .as_ref()
}

pub async fn worker(request: RequestBuilder, route: Route, retry: bool) -> Result<Response, Error> {
    send(request, Some(route.into()), retry).await
}

pub(super) async fn registry(request: RequestBuilder) -> Result<Response, Error> {
    send(request, None, false).await
}

async fn send(
    builder: RequestBuilder,
    route: Option<&str>,
    retry: bool,
) -> Result<Response, Error> {
    let Some(file) = journal() else {
        return builder.send().await;
    };
    let (client, request) = builder.build_split();
    let request = request?;
    // 仅以 OCI 资源名的散列去重。不得记录 URL、认证参数、仓库名或原始摘要。
    let path = request.url().path();
    let (kind, resource) = if route.is_some() {
        ("worker", None)
    } else if matches!(*request.method(), Method::GET | Method::HEAD) {
        if let Some((_, name)) = path.rsplit_once("/manifests/") {
            ("manifest", Some(name))
        } else if let Some((_, name)) = path.rsplit_once("/blobs/") {
            let kind = if request.method() == Method::HEAD {
                "head"
            } else {
                "download"
            };
            (kind, Some(name))
        } else {
            return client.execute(request).await;
        }
    } else {
        ("write", None)
    };
    let key = resource.map(|s| URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes())));
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|t| t.as_millis());
    let clock = Instant::now();
    let result = client.execute(request).await;
    let status = result.as_ref().ok().map(|r| r.status().as_u16());
    let d1 = route.and_then(|_| {
        let header = result.as_ref().ok()?.headers().get(D1_HEADER)?;
        from_slice::<D1Cost>(header.as_bytes()).ok()
    });
    let event = json!({"at":started, "ms":clock.elapsed().as_millis(), "kind":kind, "route":route, "retry":retry, "key":key, "status":status, "d1":d1});
    write(file, event);
    result
}

// 只有真正等待后才计入退避，区分重试和等待已提交标签可见等其他显式等待。
pub async fn pause(delay: Duration, retry: bool) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|t| t.as_millis());
    let clock = Instant::now();
    sleep(delay).await;
    if let Some(file) = journal() {
        write(
            file,
            json!({"at":at, "ms":clock.elapsed().as_millis(), "kind":"wait", "retry":retry}),
        );
    }
}

fn write(file: &Mutex<File>, event: Value) {
    if let Ok(mut bytes) = to_vec(&event) {
        bytes.push(b'\n');
        if !file
            .lock()
            .is_ok_and(|mut file| file.write_all(&bytes).is_ok())
        {
            eprintln!("警告：远端计量不完整");
        }
    }
}
