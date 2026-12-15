// Fetch 的正文始终保留为平台 ReadableStream。Wasm 只处理认证、范围和重定向。
use crate::{
    store::WorkerOciClient,
    transport::{
        MAX_REDIRECTS, convert_from_worker_headers, convert_to_worker_headers, is_redirect_status,
    },
};
use http::{HeaderMap, StatusCode};
use nixcache_oci::{
    RegistryKind,
    range::{range_headers, validate_partial},
};
use std::time::Duration;
use worker::{
    Delay, EncodeBody, Error, Fetch, Headers, Request, RequestInit, RequestRedirect, Response,
    Result, Url,
};

fn unavailable() -> Error {
    Error::from("NAR unavailable")
}

fn safe_link(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn trusted_cdn(url: &Url) -> bool {
    safe_link(url)
        && url.host_str() == Some("pkg-containers.githubusercontent.com")
        && url.port().is_none()
        && url.query().is_some_and(|q| !q.is_empty())
}

async fn fetch(url: &Url, headers: &HeaderMap) -> Result<Response> {
    // 仅在提交正文前重试两次，等待时间依次为 250ms 和 500ms。
    let mut delays = [250, 500].into_iter();
    loop {
        let mut init = RequestInit::new();
        init.with_redirect(RequestRedirect::Manual)
            .with_headers(convert_to_worker_headers(headers).map_err(|_| unavailable())?);
        let result = Fetch::Request(Request::new_with_init(url.as_str(), &init)?)
            .send()
            .await;
        if result
            .as_ref()
            .is_ok_and(|r| !matches!(r.status_code(), 502..=504 | 522 | 524))
        {
            return result;
        }
        let Some(ms) = delays.next() else {
            return result;
        };
        drop(result);
        Delay::from(Duration::from_millis(ms)).await;
    }
}

fn redirect_to(url: &Url) -> Result<Response> {
    if !trusted_cdn(url) {
        return Err(unavailable());
    }
    let headers = Headers::new();
    headers.set("location", url.as_str())?;
    headers.set("cache-control", "private, no-store")?;
    headers.set("vary", "Authorization")?;
    headers.set("referrer-policy", "no-referrer")?;
    Ok(Response::empty()?.with_status(307).with_headers(headers))
}

pub(crate) async fn download(
    req: &Request,
    client: Option<&WorkerOciClient>,
    url: &str,
    redirect: bool,
    content_type: &str,
) -> Result<Response> {
    let mut url = Url::parse(url).map_err(|_| unavailable())?;
    let ranges =
        range_headers(&convert_from_worker_headers(req.headers()).map_err(|_| unavailable())?);
    let mut registry = client;
    let mut refreshed = false;
    let mut headers = if let Some(oci) = client {
        if redirect
            && (oci.kind() != RegistryKind::Ghcr
                || url.host_str() != Some("ghcr.io")
                || !safe_link(&url))
        {
            return Err(Error::from("redirect requires GHCR"));
        }
        oci.get_auth_headers().await.map_err(|_| unavailable())?
    } else {
        HeaderMap::new()
    };
    headers.extend(ranges.clone());
    let mut hops = 0;
    loop {
        let response = fetch(&url, &headers).await?;
        let status = response.status_code();
        if status == 401
            && !refreshed
            && let Some(oci) = registry
        {
            let challenge =
                convert_from_worker_headers(response.headers()).map_err(|_| unavailable())?;
            (_, headers) = oci
                .request_challenge_for_response("native NAR", StatusCode::UNAUTHORIZED, &challenge)
                .await
                .map_err(|_| unavailable())?;
            headers.extend(ranges.clone());
            refreshed = true;
            continue;
        }
        if is_redirect_status(status) {
            if hops >= MAX_REDIRECTS {
                return Err(unavailable());
            }
            hops += 1;
            let next = url
                .join(
                    &response
                        .headers()
                        .get("location")?
                        .ok_or_else(unavailable)?,
                )
                .map_err(|_| unavailable())?;
            if !safe_link(&next) {
                return Err(unavailable());
            }
            if next.origin() != url.origin() {
                if redirect {
                    return redirect_to(&next);
                }
                headers = ranges.clone();
                registry = None;
            }
            url = next;
            continue;
        }
        if status == 416 {
            return Response::error("Range not satisfiable", 416);
        }
        if redirect || !matches!(status, 200 | 206) {
            return Err(unavailable());
        }
        if status == 206 {
            let meta =
                convert_from_worker_headers(response.headers()).map_err(|_| unavailable())?;
            validate_partial(&ranges, &meta).map_err(|_| unavailable())?;
        }
        let output = Headers::new();
        for name in [
            "content-length",
            "accept-ranges",
            "content-range",
            "etag",
            "last-modified",
            "content-encoding",
        ] {
            if let Some(value) = response.headers().get(name)? {
                output.set(name, &value)?;
            }
        }
        output.set("Content-Type", content_type)?;
        output.set("X-NixCache-Stream", "native")?;
        return Ok(response
            .with_headers(output)
            .with_encode_body(EncodeBody::Manual));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_download_target_is_restricted() {
        let cdn = "pkg-containers.githubusercontent.com";
        assert!(trusted_cdn(
            &Url::parse(&format!("https://{cdn}/blob?sig=s")).unwrap()
        ));
        for target in [
            format!("https://{cdn}/blob"),
            format!("http://{cdn}/blob?sig=s"),
            format!("https://user@{cdn}/blob?sig=s"),
            format!("https://{cdn}:8080/?a"),
            format!("https://{cdn}.invalid/?a"),
            format!("https://{cdn}/?a#frag"),
        ] {
            assert!(!trusted_cdn(&Url::parse(&target).unwrap()))
        }
    }
}
