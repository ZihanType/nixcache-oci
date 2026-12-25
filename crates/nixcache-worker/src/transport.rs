use std::{fmt::Display, io::Error as IoError, time::Duration};

use bytes::Bytes;
use futures_util::{StreamExt, stream::LocalBoxStream};
use http::{
    HeaderMap, StatusCode,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use nixcache_ghcr::{OciTransport, TransportError, check_content_length, collect_limited};
use worker::{
    Delay, Fetch, Headers, Method, Request, RequestInit, RequestRedirect, Response, ResponseBody,
    Url, wasm_bindgen::JsValue, wasm_bindgen_futures::JsFuture,
};

#[derive(Clone, Default)]
pub struct WorkerFetchTransport;

fn map_worker_error(url: &str, err: impl Display) -> TransportError {
    TransportError::ConnectionFailed {
        endpoint: url.to_string(),
        source: IoError::other(err.to_string()),
    }
}

pub(crate) fn convert_to_worker_headers(headers: &HeaderMap) -> Result<Headers, TransportError> {
    let worker_headers = Headers::new();
    for (key, val) in headers {
        let val_str = val.to_str().map_err(|_| TransportError::HeaderParse {
            header: "worker_header_value",
        })?;
        worker_headers
            .set(key.as_str(), val_str)
            .map_err(|_| TransportError::HeaderParse {
                header: "worker_header_set",
            })?;
    }
    Ok(worker_headers)
}

pub(crate) fn convert_from_worker_headers(headers: &Headers) -> Result<HeaderMap, TransportError> {
    let mut http_headers = HeaderMap::new();
    for (key, val) in headers {
        let k =
            HeaderName::from_bytes(key.as_bytes()).map_err(|_| TransportError::HeaderParse {
                header: "worker_header_name",
            })?;
        let v = HeaderValue::from_str(&val).map_err(|_| TransportError::HeaderParse {
            header: "worker_header_value",
        })?;
        http_headers.insert(k, v);
    }
    Ok(http_headers)
}

pub(crate) const MAX_REDIRECTS: usize = 5;

/// 手动处理跳转及重试时主动取消未交给调用方的原生流，释放连接。
pub(crate) async fn cancel_body(response: &Response) {
    if let ResponseBody::Stream(stream) = response.body() {
        let _ = JsFuture::from(stream.cancel()).await;
    }
}

/// 用于没有外层重试的 HEAD、上游查询和原生下载，正文交给客户端后不重放。
pub(crate) async fn fetch_with_retry(
    url: &str,
    method: Method,
    headers: &HeaderMap,
) -> Result<Response, TransportError> {
    let mut init = RequestInit::new();
    init.with_method(method)
        .with_redirect(RequestRedirect::Manual)
        .with_headers(convert_to_worker_headers(headers)?);
    // 沿用 GHCR 元数据读取的两次退避，依次为 250ms 和 500ms。
    let mut delays = [250, 500].into_iter();
    loop {
        let req = Request::new_with_init(url, &init).map_err(|e| map_worker_error(url, e))?;
        let result = Fetch::Request(req)
            .send()
            .await
            .map_err(|e| map_worker_error(url, e));
        if result
            .as_ref()
            .is_ok_and(|r| !matches!(r.status_code(), 502..=504 | 522 | 524))
        {
            return result;
        }
        let Some(ms) = delays.next() else {
            return result;
        };
        if let Ok(response) = result {
            cancel_body(&response).await;
        }
        Delay::from(Duration::from_millis(ms)).await;
    }
}

pub(crate) fn is_redirect_status(code: u16) -> bool {
    matches!(code, 301 | 302 | 303 | 307 | 308)
}

fn resolve_redirect_url(base_url: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        location.to_string()
    } else if let Ok(base) = Url::parse(base_url)
        && let Ok(joined) = base.join(location)
    {
        joined.to_string()
    } else {
        location.to_string()
    }
}

impl OciTransport for WorkerFetchTransport {
    type BodyStream = LocalBoxStream<'static, Result<Bytes, TransportError>>;

    fn retries_head_internally(&self) -> bool {
        // HEAD 在每一跳调用 fetch_with_retry，元数据 GET 仍由客户端重试。
        true
    }

    async fn head_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        let mut current_url = url.to_string();
        let mut current_headers = headers;
        let mut redirect_count = 0;

        loop {
            let resp = fetch_with_retry(&current_url, Method::Head, &current_headers).await?;
            let status_code = resp.status_code();
            if is_redirect_status(status_code)
                && redirect_count < MAX_REDIRECTS
                && let Ok(Some(location)) = resp.headers().get("Location")
            {
                cancel_body(&resp).await;
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(AUTHORIZATION);
                redirect_count += 1;
                continue;
            }

            let status =
                StatusCode::from_u16(status_code).map_err(|_| TransportError::HttpStatus {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: Some(format!("Invalid status code {}", status_code)),
                })?;
            let resp_headers = convert_from_worker_headers(resp.headers())?;
            return Ok((status, resp_headers));
        }
    }

    async fn head(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        let (status, _) = self.head_with_headers(url, headers).await?;
        Ok(status)
    }

    async fn get(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, Bytes), TransportError> {
        let mut current_url = url.to_string();
        let mut current_headers = headers;
        let mut redirect_count = 0;

        loop {
            let worker_headers = convert_to_worker_headers(&current_headers)?;
            let mut req_init = RequestInit::new();
            req_init.with_method(Method::Get);
            req_init.with_headers(worker_headers);
            req_init.with_redirect(RequestRedirect::Manual);

            let req = Request::new_with_init(&current_url, &req_init)
                .map_err(|e| map_worker_error(&current_url, e))?;
            let mut resp = Fetch::Request(req)
                .send()
                .await
                .map_err(|e| map_worker_error(&current_url, e))?;

            let status_code = resp.status_code();
            if is_redirect_status(status_code)
                && redirect_count < MAX_REDIRECTS
                && let Ok(Some(location)) = resp.headers().get("Location")
            {
                cancel_body(&resp).await;
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(AUTHORIZATION);
                redirect_count += 1;
                continue;
            }

            let status =
                StatusCode::from_u16(status_code).map_err(|_| TransportError::HttpStatus {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: Some(format!("Invalid status code {}", status_code)),
                })?;
            let resp_headers = convert_from_worker_headers(resp.headers())?;
            check_content_length(&current_url, &resp_headers, max_bytes)?;
            let bytes = {
                let byte_stream = resp
                    .stream()
                    .map_err(|e| map_worker_error(&current_url, e))?
                    .map(|result| {
                        result
                            .map(Bytes::from)
                            .map_err(|e| map_worker_error(&current_url, e))
                    });
                collect_limited(&current_url, max_bytes, byte_stream).await?
            };

            return Ok((status, resp_headers, bytes));
        }
    }

    async fn stream(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, Self::BodyStream), TransportError> {
        let mut current_url = url.to_string();
        let mut current_headers = headers;
        let mut redirect_count = 0;

        loop {
            let worker_headers = convert_to_worker_headers(&current_headers)?;
            let mut req_init = RequestInit::new();
            req_init.with_method(Method::Get);
            req_init.with_headers(worker_headers);
            req_init.with_redirect(RequestRedirect::Manual);

            let req = Request::new_with_init(&current_url, &req_init)
                .map_err(|e| map_worker_error(&current_url, e))?;
            let mut resp = Fetch::Request(req)
                .send()
                .await
                .map_err(|e| map_worker_error(&current_url, e))?;

            let status_code = resp.status_code();
            if is_redirect_status(status_code)
                && redirect_count < MAX_REDIRECTS
                && let Ok(Some(location)) = resp.headers().get("Location")
            {
                cancel_body(&resp).await;
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(AUTHORIZATION);
                redirect_count += 1;
                continue;
            }

            let status =
                StatusCode::from_u16(status_code).map_err(|_| TransportError::HttpStatus {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: Some(format!("Invalid status code {}", status_code)),
                })?;
            let resp_headers = convert_from_worker_headers(resp.headers())?;
            check_content_length(&current_url, &resp_headers, max_bytes)?;
            let err_url = current_url.clone();
            let byte_stream = resp
                .stream()
                .map_err(|e| map_worker_error(&current_url, e))?;
            let mapped = byte_stream.map(move |res| {
                res.map(Bytes::from)
                    .map_err(|e| map_worker_error(&err_url, e))
            });
            let stream: Self::BodyStream = Box::pin(mapped);

            return Ok((status, resp_headers, stream));
        }
    }

    async fn post(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        let worker_headers = convert_to_worker_headers(&headers)?;
        let mut req_init = RequestInit::new();
        req_init.with_method(Method::Post);
        req_init.with_headers(worker_headers);

        let req = Request::new_with_init(url, &req_init).map_err(|e| map_worker_error(url, e))?;
        let resp = Fetch::Request(req)
            .send()
            .await
            .map_err(|e| map_worker_error(url, e))?;

        let status =
            StatusCode::from_u16(resp.status_code()).map_err(|_| TransportError::HttpStatus {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: Some(format!("Invalid status code {}", resp.status_code())),
            })?;
        let resp_headers = convert_from_worker_headers(resp.headers())?;
        Ok((status, resp_headers))
    }

    async fn put_bytes(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<StatusCode, TransportError> {
        let worker_headers = convert_to_worker_headers(&headers)?;
        let mut req_init = RequestInit::new();
        req_init.with_method(Method::Put);
        req_init.with_headers(worker_headers);
        req_init.with_body(Some(JsValue::from(body.to_vec())));

        let req = Request::new_with_init(url, &req_init).map_err(|e| map_worker_error(url, e))?;
        let resp = Fetch::Request(req)
            .send()
            .await
            .map_err(|e| map_worker_error(url, e))?;
        StatusCode::from_u16(resp.status_code()).map_err(|_| TransportError::HttpStatus {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: Some(format!("Invalid status code {}", resp.status_code())),
        })
    }

    async fn delete(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        let worker_headers = convert_to_worker_headers(&headers)?;
        let mut req_init = RequestInit::new();
        req_init.with_method(Method::Delete);
        req_init.with_headers(worker_headers);

        let req = Request::new_with_init(url, &req_init).map_err(|e| map_worker_error(url, e))?;
        let resp = Fetch::Request(req)
            .send()
            .await
            .map_err(|e| map_worker_error(url, e))?;
        StatusCode::from_u16(resp.status_code()).map_err(|_| TransportError::HttpStatus {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: Some(format!("Invalid status code {}", resp.status_code())),
        })
    }

    async fn sleep(&self, duration: Duration) {
        Delay::from(duration).await;
    }
}
