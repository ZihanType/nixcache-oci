//! 原始传输测试只在本 crate 内访问写接口。
mod client_auth;
mod client_blobs;
mod client_config;
mod client_indexes;
mod client_manifests;
mod client_read_retry;
mod compressed_index;
mod ghcr_deletion;
mod metadata_cache;
mod oci_deletion;
mod path_manifests;
mod retention;
