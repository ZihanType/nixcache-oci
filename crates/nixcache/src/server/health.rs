//! 个人代理保留一次读取过程中的故障，防止并行请求的成功掩盖失败。
use std::{
    error::Error,
    io, iter,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use axum::{
    Extension, Router,
    body::Body,
    extract::Request,
    middleware::{self, Next},
    response::Response,
};
use futures_util::TryStreamExt;
use nixcache_core::{NarInfo, validate_store_path};
use nixcache_ghcr::OciError;

use crate::receipt::{OFFICIAL_KEY, fingerprint, nix32, verify_signature};

// 只允许显式刷新成功后恢复。校验错误优先于普通断连，不能转为回源提示。
const HEALTHY: u8 = 0;
const UNAVAILABLE: u8 = 1;
const CORRUPT: u8 = 2;

#[derive(Clone, Default)]
pub(super) struct ReadHealth {
    fault: Arc<AtomicU8>,
    private_key: Arc<str>,
}

impl ReadHealth {
    pub(super) fn monitor(router: Router, key: String) -> Router {
        router
            .layer(middleware::from_fn(observe))
            .layer(Extension(Self {
                private_key: key.into(),
                ..Self::default()
            }))
    }

    pub(super) fn status(&self) -> (bool, bool) {
        let value = self.fault.load(Ordering::Relaxed);
        (value == HEALTHY, value == CORRUPT)
    }

    pub(super) fn refreshed(&self) {
        self.fault.store(HEALTHY, Ordering::Relaxed);
    }

    // Nix 可能把无效签名当作没有替代品。提前将它记为不可降级的故障。
    pub(super) fn verify(&self, hash: &str, body: &str, private: bool) -> Option<String> {
        let key = if private {
            self.private_key.as_ref()
        } else {
            OFFICIAL_KEY
        };
        let verified = NarInfo::parse(body).ok().and_then(|mut info| {
            if validate_store_path(&info.store_path).ok()?.as_str() != hash {
                return None;
            }
            let message = fingerprint(
                &info.store_path,
                &info.nar_hash,
                info.nar_size,
                &info.references,
            )
            .ok()?;
            verify_signature(key, &message, &info.signatures).ok()?;
            if !private {
                // 官方 URL 可使用未压缩的 NarHash。把压缩摘要和大小放入本地 URL，
                // 即使 Nix 缓存了 narinfo、代理已重启，后续下载仍能使用同一份元数据。
                let digest = nix32(info.file_hash.as_deref()?).ok()?;
                let size = info.file_size.filter(|n| *n > 0)?;
                info.nar_basename = format!("{size}/{digest}/{}", info.nar_basename);
            }
            Some(info.to_narinfo_string())
        });
        if verified.is_none() {
            self.fault.store(CORRUPT, Ordering::Relaxed);
        }
        verified
    }

    fn observe(&self, response: Response) -> Response {
        if response.status().is_server_error() {
            self.fault.fetch_max(UNAVAILABLE, Ordering::Relaxed);
        }
        if !response.status().is_success() {
            return response;
        }
        // 响应头可能已经交付。只观察流的错误，不缓冲整份归档。
        let health = self.clone();
        let (parts, body) = response.into_parts();
        let stream = body.into_data_stream().inspect_err(move |err| {
            // axum 的不同数据流适配器可能再包一层错误。
            let corrupt = iter::successors(err.source(), |&e| e.source()).any(|source| {
                source
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::InvalidData)
                    || matches!(
                        source.downcast_ref::<OciError>(),
                        Some(
                            OciError::DigestMismatch { .. } | OciError::HeaderDigestMismatch { .. }
                        )
                    )
            });
            health.fault.fetch_max(
                if corrupt { CORRUPT } else { UNAVAILABLE },
                Ordering::Relaxed,
            );
        });
        Response::from_parts(parts, Body::from_stream(stream))
    }
}

async fn observe(
    Extension(health): Extension<ReadHealth>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let reading = path.ends_with(".narinfo") || path.contains("/nar/");
    let response = next.run(request).await;
    if reading {
        health.observe(response)
    } else {
        response
    }
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};
    use futures_util::stream;
    use http_body_util::BodyExt;

    use super::*;

    #[test]
    fn official_metadata_pins_compressed_hash_and_rejects_bad_signatures() {
        let body = include_str!("../nix/bun.narinfo");
        let hash = "rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql";
        let health = ReadHealth::default();
        let verified = health.verify(hash, body, false).unwrap();
        let info = NarInfo::parse(body).unwrap();
        let file = nix32(info.file_hash.as_deref().unwrap()).unwrap();
        assert!(verified.contains(&format!(
            "URL: nar/{}/{file}/{}",
            info.file_size.unwrap(),
            info.nar_basename
        )));
        assert!(
            health
                .verify(
                    hash,
                    &body.replace("NarSize: 107519848", "NarSize: 100"),
                    false
                )
                .is_none()
        );
        assert_eq!(health.status(), (false, true));
        assert!(health.verify(hash, body, true).is_none());
    }

    #[tokio::test]
    async fn errors_survive_parallel_success_until_refresh() {
        let health = ReadHealth::default();
        let _ = health.observe(StatusCode::NOT_FOUND.into_response());
        assert_eq!(health.status(), (true, false));
        let _ = health.observe(StatusCode::BAD_GATEWAY.into_response());
        let _ = health.observe(StatusCode::OK.into_response());
        assert_eq!(health.status(), (false, false));
        health.refreshed();
        assert_eq!(health.status(), (true, false));
        for kind in [io::ErrorKind::ConnectionReset, io::ErrorKind::InvalidData] {
            let body = Body::from_stream(stream::iter([Err::<String, _>(io::Error::from(kind))]));
            let response = health.observe(Response::new(body));
            assert!(response.into_body().collect().await.is_err());
            assert_eq!(health.status(), (false, kind == io::ErrorKind::InvalidData));
        }
        let _ = health.observe(StatusCode::BAD_GATEWAY.into_response());
        assert_eq!(health.status(), (false, true));
    }
}
