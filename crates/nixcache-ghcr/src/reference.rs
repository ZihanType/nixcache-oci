//! OCI Registry 的标签和内容摘要共用请求路径，但只有摘要允许命中不可变缓存。
use error2::prelude::*;
use std::{borrow::Cow, fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::ContentDigest;

#[derive(Debug, Error2)]
#[error2(
    display(
        "OCI 标签必须是 1 到 128 个 ASCII 字母、数字、下划线、点或短横线，且不能以点或短横线开头"
    ),
    vis(pub(crate))
)]
pub struct InvalidTag {
    backtrace: Backtrace,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
#[must_use]
pub struct OciTag(Cow<'static, str>);

impl OciTag {
    // OCI Distribution 规定标签至多 128 字节，限制首字符可避免点路径和相对路径。
    const fn valid(raw: &str) -> bool {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > 128 || matches!(bytes[0], b'.' | b'-') {
            return false;
        }
        let mut remaining = bytes;
        while let Some((&byte, rest)) = remaining.split_first() {
            if !byte.is_ascii_alphanumeric() && !matches!(byte, b'.' | b'-' | b'_') {
                return false;
            }
            remaining = rest;
        }
        true
    }

    pub(crate) const fn literal(raw: &'static str) -> Self {
        assert!(Self::valid(raw));
        Self(Cow::Borrowed(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for OciTag {
    type Error = InvalidTag;
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        if !Self::valid(&raw) {
            return InvalidTag2.fail();
        }
        Ok(Self(Cow::Owned(raw)))
    }
}

impl FromStr for OciTag {
    type Err = InvalidTag;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_from(raw.to_owned())
    }
}

impl fmt::Display for OciTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy)]
#[must_use]
pub enum ManifestReference<'a> {
    Tag(&'a OciTag),
    Digest(&'a ContentDigest),
}

impl<'a> ManifestReference<'a> {
    pub fn as_str(self) -> &'a str {
        match self {
            Self::Tag(tag) => tag.as_str(),
            Self::Digest(digest) => digest.as_str(),
        }
    }

    /// `None` 表示引用采用可变标签，必须从远端响应确定摘要。
    pub(crate) fn digest(self) -> Option<&'a ContentDigest> {
        match self {
            Self::Tag(_) => None,
            Self::Digest(digest) => Some(digest),
        }
    }
}

impl fmt::Display for ManifestReference<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'a> From<&'a OciTag> for ManifestReference<'a> {
    fn from(tag: &'a OciTag) -> Self {
        Self::Tag(tag)
    }
}
impl<'a> From<&'a ContentDigest> for ManifestReference<'a> {
    fn from(digest: &'a ContentDigest) -> Self {
        Self::Digest(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::OciTag;
    use nixcache_core::json::from_str;

    #[test]
    fn rejects_path_segments_queries_and_digest_as_tag() {
        for raw in [
            "",
            ".",
            "..",
            ".x",
            "-x",
            "a/b",
            "x?y",
            "%2f",
            "输入",
            "sha256:abc",
            &"x".repeat(129),
        ] {
            assert!(raw.parse::<OciTag>().is_err());
            assert!(from_str::<OciTag>(&format!(r#""{raw}""#)).is_err());
        }
        for raw in ["_ok", "Cache.v1-test", &"x".repeat(128)] {
            assert_eq!(raw.parse::<OciTag>().unwrap().as_str(), raw);
        }
    }
}
