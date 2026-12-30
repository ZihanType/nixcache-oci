//! Registry endpoint construction shared by all domain clients.

use crate::error::oci_error;
use crate::{
    ContentDigest, ManifestReference,
    backend::{RegistryEndpoint, ghcr::PACKAGE_SUFFIX},
    error::OciError,
};
use error2::prelude::*;
use nixcache_core::Repository;

pub(super) fn manifest_url(
    endpoint: &RegistryEndpoint,
    repo: &Repository,
    reference: ManifestReference<'_>,
) -> String {
    endpoint.api_url(&format!(
        "/v2/{repo}/{PACKAGE_SUFFIX}/manifests/{reference}"
    ))
}

pub(super) fn blob_url(
    endpoint: &RegistryEndpoint,
    repo: &Repository,
    digest: &ContentDigest,
) -> String {
    endpoint.api_url(&format!("/v2/{repo}/{PACKAGE_SUFFIX}/blobs/{digest}"))
}

pub(super) fn upload_url(endpoint: &RegistryEndpoint, repo: &Repository) -> String {
    endpoint.api_url(&format!("/v2/{repo}/{PACKAGE_SUFFIX}/blobs/uploads/"))
}

pub(super) fn tags_url(endpoint: &RegistryEndpoint, repo: &Repository) -> String {
    endpoint.api_url(&format!("/v2/{repo}/{PACKAGE_SUFFIX}/tags/list"))
}

pub(super) fn with_digest(url: &str, digest: &ContentDigest) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}digest={digest}")
}

pub(super) fn with_last_cursor(url: &str, cursor: &str) -> String {
    format!("{url}?n=100&last={}", encode_query_value(cursor))
}

pub(super) fn encode_query_value(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                vec![char::from(byte)]
            } else {
                vec!['%', hex_digit(byte >> 4), hex_digit(byte & 0x0f)]
            }
        })
        .collect()
}

fn hex_digit(value: u8) -> char {
    char::from(b"0123456789ABCDEF"[usize::from(value)])
}

pub(super) fn resolved_location(
    endpoint: &RegistryEndpoint,
    location: &str,
) -> Result<String, OciError> {
    endpoint
        .resolve_location(location)
        .context(oci_error::InvalidEndpoint2)
}
