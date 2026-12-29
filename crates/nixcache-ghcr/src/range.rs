// 只转发单段范围和相关的条件请求头。认证头由注册表客户端重新生成。
use crate::error::DescriptorError;
use crate::{OciError, parse_content_length};
use http::{
    HeaderMap,
    header::{CONTENT_RANGE, IF_RANGE, RANGE},
};

pub fn range_headers(request: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in [RANGE, IF_RANGE] {
        if let Some(value) = request.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    headers
}

/// 校验 206 的起止位置和正文长度，返回 Content-Range 声明的归档总大小。
pub fn validate_partial(request: &HeaderMap, response: &HeaderMap) -> Result<u64, OciError> {
    let bad = || OciError::InvalidDescriptor {
        target: "Content-Range".into(),
        details: DescriptorError::Range,
    };
    let parse = |s: &str| s.parse::<u64>().map_err(|_| bad());
    let (left, right) = request
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|s| s.split_once('-'))
        .ok_or_else(bad)?;
    let (span, total) = response
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes "))
        .and_then(|s| s.split_once('/'))
        .ok_or_else(bad)?;
    let total = parse(total)?;
    let (start, end) = span.split_once('-').ok_or_else(bad)?;
    let (start, end) = (parse(start)?, parse(end)?);
    if start > end || end >= total || parse_content_length(response)? != Some(end - start + 1) {
        return Err(bad());
    }
    let expected = if left.is_empty() {
        (total.saturating_sub(parse(right)?), total - 1)
    } else {
        (
            parse(left)?,
            if right.is_empty() {
                total - 1
            } else {
                parse(right)?.min(total - 1)
            },
        )
    };
    if (start, end) != expected {
        return Err(bad());
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_matching_single_ranges_are_accepted() {
        let mut req = HeaderMap::new();
        let mut resp = HeaderMap::new();
        resp.insert(CONTENT_RANGE, "bytes 5-9/10".parse().unwrap());
        resp.insert("content-length", "5".parse().unwrap());
        assert!(validate_partial(&req, &resp).is_err());
        for range in ["bytes=5-", "bytes=5-9", "bytes=-5", "bytes=5-99"] {
            req.insert(RANGE, range.parse().unwrap());
            assert_eq!(validate_partial(&req, &resp).unwrap(), 10);
        }
        for range in ["bytes=0-", "bytes=5-8", "bytes=5-6,8-9", "bytes=-0"] {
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
