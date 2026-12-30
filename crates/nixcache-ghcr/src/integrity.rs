use crate::error::descriptor_error;
use crate::error::digest_header_error;
use crate::error::oci_error;
use crate::error::{DigestHeaderError, InvalidDigest, InvalidDigest2};
use error2::prelude::*;
use nixcache_core::widen;
use nixcache_core::{NarDigest, ShardBlobDigest};
use std::fmt;

use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::OciError;

/// 严格的 OCI SHA-256 content digest。它与 Nix 的 `NarDigest` 有意分开。
///
/// ~~~compile_fail
/// #![deny(unused_must_use)]
/// use nixcache_ghcr::ContentDigest;
/// ContentDigest::from_bytes(b"body");
/// ~~~
#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String")]
#[must_use = "OCI 操作必须使用已经解析的摘要"]
pub struct ContentDigest(String);

impl From<&NarDigest> for ContentDigest {
    fn from(value: &NarDigest) -> Self {
        // NarDigest 在构造时已将 SHA-256 统一为 OCI 所需的小写十六进制。
        Self(value.as_str().to_owned())
    }
}

impl From<&ShardBlobDigest> for ContentDigest {
    fn from(value: &ShardBlobDigest) -> Self {
        Self(value.as_str().to_owned())
    }
}

impl TryFrom<String> for ContentDigest {
    type Error = OciError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw).attach()
    }
}

impl ContentDigest {
    pub fn parse(raw: &str) -> Result<Self, OciError> {
        Self::parse_strict(raw).map_err(|e| {
            e.context(descriptor_error::Digest2)
                .context(oci_error::InvalidDescriptor2)
        })
    }

    fn parse_strict(raw: &str) -> Result<Self, InvalidDigest> {
        // SHA-256 的算法前缀占 7 字节，32 字节正文编码为 64 个十六进制字符。
        let valid = raw.len() == 71
            && raw.starts_with("sha256:")
            && raw[7..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
        if !valid {
            return InvalidDigest2 {
                raw: raw.to_owned(),
            }
            .fail();
        }
        Ok(Self(raw.to_string()))
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self::from_hasher(hasher)
    }

    pub(crate) fn from_hasher(hasher: Sha256) -> Self {
        let digest = hasher.finalize();
        let mut value = String::with_capacity(71);
        value.push_str("sha256:");
        for byte in digest {
            use std::fmt::Write;
            write!(&mut value, "{byte:02x}").expect("写入 String 不会失败");
        }
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn header_error(target: &str, source: DigestHeaderError) -> OciError {
    source.context(oci_error::InvalidDigestHeader2 {
        target: target.to_owned(),
    })
}

pub(crate) fn digest_header<'a>(
    target: &str,
    headers: &'a HeaderMap,
) -> Result<Option<&'a HeaderValue>, OciError> {
    let mut values = headers.get_all("Docker-Content-Digest").iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(header_error(
            target,
            digest_header_error::Duplicate2.build(),
        ));
    }
    Ok(first)
}

fn parse_header(target: &str, header: &HeaderValue) -> Result<ContentDigest, OciError> {
    let raw = header
        .to_str()
        .map_err(|source| header_error(target, source.context(digest_header_error::Unreadable2)))?;
    ContentDigest::parse_strict(raw)
        .map_err(|source| header_error(target, source.context(digest_header_error::Syntax2)))
}

pub(crate) fn head_digest(
    target: &str,
    headers: &HeaderMap,
) -> Result<Option<ContentDigest>, OciError> {
    if let Some(header) = digest_header(target, headers).attach()? {
        return parse_header(target, header).attach().map(Some);
    }
    let mut etags = headers.get_all("ETag").iter();
    let Some(etag) = etags.next() else {
        return Ok(None);
    };
    if etags.next().is_some() {
        return Err(header_error(
            target,
            digest_header_error::DuplicateEtag2.build(),
        ));
    }
    let raw = etag.to_str().map_err(|source| {
        header_error(target, source.context(digest_header_error::UnreadableEtag2))
    })?;
    // ETag 可使用双引号和弱标记，不能吞掉单边引号或重复前后缀。
    let quoted = raw.strip_prefix("W/").unwrap_or(raw);
    let value = quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    ContentDigest::parse_strict(value)
        .map(Some)
        .map_err(|source| header_error(target, source.context(digest_header_error::EtagSyntax2)))
}

pub(crate) fn verify_digest(
    target: &str,
    expected: Option<&ContentDigest>,
    header_digest: Option<&HeaderValue>,
    actual: &ContentDigest,
) -> Result<(), OciError> {
    if let Some(header) = header_digest {
        let parsed = parse_header(target, header).attach()?;
        if parsed != *actual {
            return oci_error::HeaderDigestMismatch2 {
                target: target.to_owned(),
                header: parsed,
                expected: actual.clone(),
            }
            .fail();
        }
    }
    if let Some(expected) = expected
        && expected != actual
    {
        return oci_error::DigestMismatch2 {
            target: target.to_owned(),
            expected: expected.clone(),
            actual: actual.clone(),
        }
        .fail();
    }
    Ok(())
}

impl fmt::Display for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 校验 buffered response 的 digest、可选 Content-Length 和实际 body。
pub fn verify_buffered_body(
    target: &str,
    expected_digest: Option<&ContentDigest>,
    header_digest: Option<&HeaderValue>,
    expected_size: Option<u64>,
    content_length: Option<u64>,
    body: &[u8],
) -> Result<ContentDigest, OciError> {
    if let Some(expected_size) = expected_size {
        verify_size(target, expected_size, widen(body.len())).attach()?;
    }
    if let Some(content_length) = content_length {
        verify_size(target, content_length, widen(body.len())).attach()?;
    }

    let actual = ContentDigest::from_bytes(body);
    verify_digest(target, expected_digest, header_digest, &actual).attach()?;
    Ok(actual)
}

pub fn verify_size(target: &str, expected: u64, actual: u64) -> Result<(), OciError> {
    if expected != actual {
        return oci_error::SizeMismatch2 {
            target: target.to_string(),
            expected,
            actual,
        }
        .fail();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::{HeaderMap, HeaderValue};
    use nixcache_core::widen;

    use super::{ContentDigest, verify_buffered_body};
    use crate::error::OciError;

    #[test]
    fn buffered_body_requires_matching_body_and_header_digests() {
        let body = Bytes::from_static(b"oci body");
        let digest = ContentDigest::from_bytes(&body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "Docker-Content-Digest",
            HeaderValue::from_str(digest.as_str()).unwrap(),
        );

        let actual = verify_buffered_body(
            "manifest",
            Some(&digest),
            headers.get("Docker-Content-Digest"),
            Some(widen(body.len())),
            Some(widen(body.len())),
            &body,
        )
        .expect("matching digest and sizes should pass");
        assert_eq!(actual, digest);

        let error = verify_buffered_body(
            "manifest",
            Some(&ContentDigest::from_bytes(b"other")),
            None,
            None,
            None,
            &body,
        )
        .expect_err("body digest mismatch must fail");
        assert!(matches!(error, OciError::DigestMismatch { .. }));
    }

    #[test]
    fn invalid_or_conflicting_digest_headers_never_fallback() {
        let body = b"oci body";
        let mut headers = HeaderMap::new();
        headers.insert(
            "Docker-Content-Digest",
            HeaderValue::from_static("sha256:NOT-A-DIGEST"),
        );
        let error = verify_buffered_body(
            "blob",
            None,
            headers.get("Docker-Content-Digest"),
            None,
            None,
            body,
        )
        .expect_err("invalid header must fail even without a requested digest");
        assert!(matches!(error, OciError::InvalidDigestHeader { .. }));

        assert!(
            ContentDigest::parse(
                "sha256:abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd"
            )
            .is_ok()
        );
        assert!(
            ContentDigest::parse(
                "sha256:ABCDEFabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd"
            )
            .is_err()
        );
    }

    #[test]
    fn preserves_unreadable_malformed_and_conflicting_digest_headers() {
        use super::DigestHeaderError;
        let body = b"oci body";
        let rejected = |header: HeaderValue| {
            verify_buffered_body("target", None, Some(&header), None, None, body).unwrap_err()
        };
        assert!(
            matches!(rejected(HeaderValue::from_bytes(&[0xff]).unwrap()), OciError::InvalidDigestHeader { target, source: DigestHeaderError::Unreadable { .. }, .. } if target == "target")
        );
        let literal = "<invalid UTF-8>";
        assert!(
            matches!(rejected(HeaderValue::from_static(literal)), OciError::InvalidDigestHeader { source: DigestHeaderError::Syntax { source: e, .. }, .. } if e.raw() == literal)
        );
        let wrong = ContentDigest::from_bytes(b"other");
        assert!(
            matches!(rejected(HeaderValue::from_str(wrong.as_str()).unwrap()), OciError::HeaderDigestMismatch { header, expected, .. } if header == wrong && expected == ContentDigest::from_bytes(body))
        );
    }

    #[test]
    fn size_mismatch_is_reported_before_accepting_buffered_body() {
        let error = verify_buffered_body("blob", None, None, Some(99), None, b"short")
            .expect_err("descriptor size mismatch must fail");
        assert!(matches!(error, OciError::SizeMismatch { .. }));
    }
}
