// 只转发单段范围和相关的条件请求头。认证头由注册表客户端重新生成。
use crate::error::DescriptorError;
use crate::{OciError, parse_content_length};
use http::{
    HeaderMap,
    header::{CONTENT_RANGE, HeaderName, IF_RANGE, RANGE, ToStrError},
};
use std::num::ParseIntError;
use thiserror::Error;

pub fn range_headers(request: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in [RANGE, IF_RANGE] {
        if let Some(value) = request.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    headers
}

#[derive(Debug, Error)]
pub enum RangeHeaderError {
    #[error("缺少头字段")]
    Missing,
    #[error("重复头字段")]
    Duplicate,
    #[error("头字段不是可读文本")]
    Unreadable(#[source] ToStrError),
    #[error("仅支持单段无符号字节范围")]
    Syntax,
    #[error("偏移量无效")]
    Offset(#[source] ParseIntError),
}

#[derive(Debug, Error)]
pub enum RangeError {
    #[error("Range 无效：{0}")]
    Request(#[source] RangeHeaderError),
    #[error("Content-Range 无效：{0}")]
    Response(#[source] RangeHeaderError),
    #[error("Content-Range 超出范围，收到 {start}-{end}/{total}")]
    Bounds { start: u64, end: u64, total: u64 },
    #[error("Content-Range 长度为 {expected}，收到 Content-Length {actual:?}")]
    Length { expected: u64, actual: Option<u64> },
    #[error("Range 要求 {expected_start}-{expected_end}，收到 Content-Range {start}-{end}")]
    Window {
        expected_start: u64,
        expected_end: u64,
        start: u64,
        end: u64,
    },
}

impl From<RangeError> for OciError {
    fn from(source: RangeError) -> Self {
        DescriptorError::Range(source).into()
    }
}

#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct PartialRange {
    total: u64,
    length: u64,
}

impl PartialRange {
    pub fn total(&self) -> u64 {
        self.total
    }
    pub fn length(&self) -> u64 {
        self.length
    }
}

fn header(headers: &HeaderMap, name: HeaderName) -> Result<&str, RangeHeaderError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next().ok_or(RangeHeaderError::Missing)?;
    if values.next().is_some() {
        return Err(RangeHeaderError::Duplicate);
    }
    first.to_str().map_err(RangeHeaderError::Unreadable)
}

fn offset(raw: &str) -> Result<u64, RangeHeaderError> {
    if raw.starts_with('+') {
        return Err(RangeHeaderError::Syntax);
    }
    raw.parse().map_err(RangeHeaderError::Offset)
}

fn response_span(headers: &HeaderMap) -> Result<(u64, u64, u64), RangeHeaderError> {
    let (span, total) = header(headers, CONTENT_RANGE)?
        .strip_prefix("bytes ")
        .and_then(|s| s.split_once('/'))
        .ok_or(RangeHeaderError::Syntax)?;
    let (start, end) = span.split_once('-').ok_or(RangeHeaderError::Syntax)?;
    Ok((offset(start)?, offset(end)?, offset(total)?))
}

fn requested_span(headers: &HeaderMap, total: u64) -> Result<(u64, u64), RangeHeaderError> {
    let (left, right) = header(headers, RANGE)?
        .strip_prefix("bytes=")
        .and_then(|s| s.split_once('-'))
        .ok_or(RangeHeaderError::Syntax)?;
    let last = total.checked_sub(1).ok_or(RangeHeaderError::Syntax)?;
    if left.is_empty() {
        return Ok((total.saturating_sub(offset(right)?), last));
    }
    let end = if right.is_empty() {
        last
    } else {
        offset(right)?.min(last)
    };
    Ok((offset(left)?, end))
}

/// 只接受与请求窗口和声明长度完全一致的 206。
pub fn validate_partial(
    request: &HeaderMap,
    response: &HeaderMap,
) -> Result<PartialRange, OciError> {
    let (start, end, total) = response_span(response).map_err(RangeError::Response)?;
    if start > end || end >= total {
        return Err(RangeError::Bounds { start, end, total }.into());
    }
    // end < total，因此 total 非零且 length 不会溢出。
    let length = end
        .checked_sub(start)
        .and_then(|span| span.checked_add(1))
        .ok_or(RangeError::Bounds { start, end, total })?;
    let actual = parse_content_length(response)?;
    if actual != Some(length) {
        return Err(RangeError::Length {
            expected: length,
            actual,
        }
        .into());
    }
    let (expected_start, expected_end) =
        requested_span(request, total).map_err(RangeError::Request)?;
    if (start, end) != (expected_start, expected_end) {
        return Err(RangeError::Window {
            expected_start,
            expected_end,
            start,
            end,
        }
        .into());
    }
    Ok(PartialRange { total, length })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn range_failure_identifies_the_unreadable_header_and_duplicate() {
        use http::HeaderValue;
        let mut req = HeaderMap::new();
        let mut resp = HeaderMap::new();
        req.insert(RANGE, "bytes=0-2".parse().unwrap());
        resp.insert(CONTENT_RANGE, HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor(DescriptorError::Range(
                RangeError::Response(RangeHeaderError::Unreadable(_))
            )))
        ));
        resp.insert(CONTENT_RANGE, "bytes 0-2/3".parse().unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor(DescriptorError::Range(
                RangeError::Length {
                    expected: 3,
                    actual: None
                }
            )))
        ));
        resp.insert("Content-Length", "3".parse().unwrap());
        req.append(RANGE, "bytes=0-2".parse().unwrap());
        assert!(matches!(
            validate_partial(&req, &resp),
            Err(OciError::InvalidDescriptor(DescriptorError::Range(
                RangeError::Request(RangeHeaderError::Duplicate)
            )))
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
