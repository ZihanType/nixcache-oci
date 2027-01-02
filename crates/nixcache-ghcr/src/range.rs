use error2::prelude::*;
use http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{CONTENT_RANGE, HeaderName, IF_RANGE, RANGE, ToStrError},
};
use std::num::ParseIntError;

// 只转发单段范围和相关的条件请求头。认证头由注册表客户端重新生成。
use crate::error::descriptor_error;
use crate::{OciError, error::oci_error, transport::ResponseHeaders};

pub fn range_headers(request: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in [RANGE, IF_RANGE] {
        if let Some(value) = request.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    headers
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum RangeHeaderError {
    #[error2(display("缺少头字段"))]
    Missing { backtrace: Backtrace },
    #[error2(display("重复头字段"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("头字段不是可读文本"))]
    Unreadable {
        source: ToStrError,
        backtrace: Backtrace,
    },
    #[error2(display("仅支持单段无符号字节范围"))]
    Syntax { backtrace: Backtrace },
    #[error2(display("偏移量无效"))]
    Offset {
        source: ParseIntError,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum RangeError {
    #[error2(display("Range 无效：{source}"))]
    Request { source: RangeHeaderError },
    #[error2(display("Content-Range 无效：{source}"))]
    Response { source: RangeHeaderError },
    #[error2(display("Content-Range 超出范围，收到 {start}-{end}/{total}"))]
    Bounds {
        start: u64,
        end: u64,
        total: u64,
        backtrace: Backtrace,
    },
    #[error2(display("Content-Range 长度为 {expected}，收到 Content-Length {actual:?}"))]
    Length {
        expected: u64,
        actual: Option<u64>,
        backtrace: Backtrace,
    },
    #[error2(display(
        "Range 要求 {expected_start}-{expected_end}，收到 Content-Range {start}-{end}"
    ))]
    Window {
        expected_start: u64,
        expected_end: u64,
        start: u64,
        end: u64,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Clone, Copy)]
#[must_use]
pub enum ResponseSpan {
    Full,
    Partial(PartialRange),
}

impl ResponseSpan {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Full => StatusCode::OK,
            Self::Partial(_) => StatusCode::PARTIAL_CONTENT,
        }
    }
}

#[must_use]
#[derive(Debug, Clone, Copy)]
pub struct PartialRange {
    start: u64,
    end: u64,
    total: u64,
    length: u64,
}

impl PartialRange {
    pub fn content_range(self) -> HeaderValue {
        format!("bytes {}-{}/{}", self.start, self.end, self.total)
            .parse()
            .expect("十进制范围只含合法的 HTTP 头字符")
    }

    pub fn total(&self) -> u64 {
        self.total
    }
    pub fn length(&self) -> u64 {
        self.length
    }
}

fn header(headers: &HeaderMap, name: HeaderName) -> Result<&str, RangeHeaderError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next().context(range_header_error::Missing2)?;
    if values.next().is_some() {
        return range_header_error::Duplicate2.fail();
    }
    first.to_str().context(range_header_error::Unreadable2)
}

fn offset(raw: &str) -> Result<u64, RangeHeaderError> {
    if raw.starts_with('+') {
        return range_header_error::Syntax2.fail();
    }
    raw.parse().context(range_header_error::Offset2)
}

fn response_span(headers: &HeaderMap) -> Result<(u64, u64, u64), RangeHeaderError> {
    let (span, total) = header(headers, CONTENT_RANGE)
        .attach()?
        .strip_prefix("bytes ")
        .and_then(|s| s.split_once('/'))
        .context(range_header_error::Syntax2)?;
    let (start, end) = span.split_once('-').context(range_header_error::Syntax2)?;
    Ok((
        offset(start).attach()?,
        offset(end).attach()?,
        offset(total).attach()?,
    ))
}

fn requested_span(headers: &HeaderMap, total: u64) -> Result<(u64, u64), RangeHeaderError> {
    let (left, right) = header(headers, RANGE)
        .attach()?
        .strip_prefix("bytes=")
        .and_then(|s| s.split_once('-'))
        .context(range_header_error::Syntax2)?;
    let last = total.checked_sub(1).context(range_header_error::Syntax2)?;
    if left.is_empty() {
        return Ok((total.saturating_sub(offset(right).attach()?), last));
    }
    let end = if right.is_empty() {
        last
    } else {
        offset(right).attach()?.min(last)
    };
    Ok((offset(left).attach()?, end))
}

/// 只接受与请求窗口和声明长度完全一致的 206。
pub fn validate_partial(
    request: &HeaderMap,
    response: &HeaderMap,
) -> Result<PartialRange, OciError> {
    let parsed = ResponseHeaders::bounded("Content-Range", response.clone(), u64::MAX)
        .context(oci_error::Transport2)?;
    PartialRange::from_response(request, &parsed).attach()
}

impl PartialRange {
    pub(crate) fn from_response(
        request: &HeaderMap,
        response: &ResponseHeaders,
    ) -> Result<Self, OciError> {
        let (start, end, total) = response_span(response)
            .context(range_error::Response2)
            .context(descriptor_error::Range2)
            .context(oci_error::InvalidDescriptor2)?;
        if start > end || end >= total {
            return Err(range_error::Bounds2 { start, end, total }
                .build()
                .context(descriptor_error::Range2)
                .context(oci_error::InvalidDescriptor2));
        }
        // end < total，因此 total 非零且 length 不会溢出。
        let length = end
            .checked_sub(start)
            .and_then(|span| span.checked_add(1))
            .context(range_error::Bounds2 { start, end, total })
            .context(descriptor_error::Range2)
            .context(oci_error::InvalidDescriptor2)?;
        let actual = response.content_length();
        if actual != Some(length) {
            return Err(range_error::Length2 {
                expected: length,
                actual,
            }
            .build()
            .context(descriptor_error::Range2)
            .context(oci_error::InvalidDescriptor2));
        }
        let (expected_start, expected_end) = requested_span(request, total)
            .context(range_error::Request2)
            .context(descriptor_error::Range2)
            .context(oci_error::InvalidDescriptor2)?;
        if (start, end) != (expected_start, expected_end) {
            return Err(range_error::Window2 {
                expected_start,
                expected_end,
                start,
                end,
            }
            .build()
            .context(descriptor_error::Range2)
            .context(oci_error::InvalidDescriptor2));
        }
        Ok(Self {
            start,
            end,
            total,
            length,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DescriptorError;
    #[test]
    fn range_failure_identifies_the_unreadable_header_and_duplicate() {
        use http::HeaderValue;
        let mut req = HeaderMap::new();
        let mut resp = HeaderMap::new();
        req.insert(RANGE, "bytes=0-2".parse().unwrap());
        resp.insert(CONTENT_RANGE, HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor {
                source: DescriptorError::Range {
                    source: RangeError::Response {
                        source: RangeHeaderError::Unreadable { .. },
                        ..
                    },
                    ..
                },
                ..
            })
        ));
        resp.insert(CONTENT_RANGE, "bytes 0-2/3".parse().unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor {
                source: DescriptorError::Range {
                    source: RangeError::Length {
                        expected: 3,
                        actual: None,
                        ..
                    },
                    ..
                },
                ..
            })
        ));
        resp.insert("Content-Length", "3".parse().unwrap());
        req.append(RANGE, "bytes=0-2".parse().unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor {
                source: DescriptorError::Range {
                    source: RangeError::Request {
                        source: RangeHeaderError::Duplicate { .. },
                        ..
                    },
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn only_matching_single_ranges_are_accepted() {
        let mut req = HeaderMap::new();
        let mut resp = HeaderMap::new();
        resp.insert(CONTENT_RANGE, "bytes 5-9/10".parse().unwrap());
        resp.insert("content-length", "5".parse().unwrap());
        assert!(validate_partial(&req, &resp).is_err());
        for range in ["bytes=5-", "bytes=5-9", "bytes=-5", "bytes=5-99"] {
            req.insert(RANGE, range.parse().unwrap());
            let range = validate_partial(&req, &resp).unwrap();
            assert_eq!((range.total(), range.length()), (10, 5));
        }
        for range in [
            "bytes=0-",
            "bytes=5-8",
            "bytes=5-6,8-9",
            "bytes=-0",
            "bytes=+5-9",
            "bytes=5-+9",
        ] {
            req.insert(RANGE, range.parse().unwrap());
            assert!(validate_partial(&req, &resp).is_err());
        }
        req.insert(RANGE, "bytes=5-".parse().unwrap());
        req.insert("authorization", "secret".parse().unwrap());
        req.insert(IF_RANGE, "etag".parse().unwrap());
        assert_eq!(range_headers(&req).len(), 2);
        resp.insert("content-length", "4".parse().unwrap());
        assert!(validate_partial(&req, &resp).is_err());
    }
}
