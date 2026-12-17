use std::{fmt::Display, io::Error as IoError, time::Duration};

use bytes::Bytes;
use futures_util::{StreamExt, stream::LocalBoxStream};
use http::{
    HeaderMap, StatusCode,
    header::{HeaderName, HeaderValue},
};
use nixcache_ghcr::{OciTransport, TransportError, check_content_length, collect_limited};
use worker::{Delay, Fetch, Headers, Method, Request, RequestInit, wasm_bindgen::JsValue};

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

pub(crate) fn is_redirect_status(code: u16) -> bool {
    matches!(code, 301 | 302 | 303 | 307 | 308)
}

fn resolve_redirect_url(base_url: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        location.to_string()
    } else if let Ok(base) = worker::Url::parse(base_url)
        && let Ok(joined) = base.join(location)
    {
        joined.to_string()
    } else {
        location.to_string()
    }
}

impl OciTransport for WorkerFetchTransport {
    type BodyStream = LocalBoxStream<'static, Result<Bytes, TransportError>>;

    async fn head_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        let mut current_url = url.to_string();
        let mut current_headers = headers;
        let mut redirect_count = 0;

        loop {
            let worker_headers = convert_to_worker_headers(&current_headers)?;
            let mut req_init = RequestInit::new();
            req_init.with_method(Method::Head);
            req_init.with_headers(worker_headers);
            req_init.with_redirect(worker::RequestRedirect::Manual);

            let req = Request::new_with_init(&current_url, &req_init)
                .map_err(|e| map_worker_error(&current_url, e))?;
            let resp = Fetch::Request(req)
                .send()
                .await
                .map_err(|e| map_worker_error(&current_url, e))?;

            let status_code = resp.status_code();
            if is_redirect_status(status_code)
                && redirect_count < MAX_REDIRECTS
                && let Ok(Some(location)) = resp.headers().get("Location")
            {
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(http::header::AUTHORIZATION);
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
            req_init.with_redirect(worker::RequestRedirect::Manual);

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
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(http::header::AUTHORIZATION);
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
            req_init.with_redirect(worker::RequestRedirect::Manual);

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
                current_url = resolve_redirect_url(&current_url, &location);
                current_headers.remove(http::header::AUTHORIZATION);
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
