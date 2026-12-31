mod compression;
mod compression_error;
pub mod roles;
#[cfg(test)]
mod wire_tests;
pub use compression::ZstdCodec;
pub use compression_error::CompressionError;

mod metadata_cache;
mod reference;
pub use reference::{InvalidTag, ManifestReference, OciTag};
mod operations;
mod tokio_reqwest;
mod upload_journal;
pub use mock::MockTokenGate;
pub(crate) use tokio_reqwest::create_tokio_reqwest_client;
pub use tokio_reqwest::{BlobTransfer, ReqwestTransport, reader};
pub use upload_journal::{InvalidRequestId, UploadRequestId};

pub mod auth;
pub mod backend;
pub mod client;
pub mod codec;
pub mod error;
pub mod integrity;
pub mod limits;
pub mod manifest;
pub mod mock;
pub mod range;
pub mod token;
pub mod transport;

pub use auth::{
    BearerChallenge, BearerToken, CredentialsError, RegistryCredentials, parse_www_authenticate,
    parse_www_authenticate_value,
};
pub use backend::{
    GHCR_HOST, GitHubPackageVersion, GitHubPackagesClient, RegistryEndpoint, RegistryEndpointError,
    VersionId, Visibility, canonical_repository,
};
pub use client::{
    BlobClient, DeletionClient, DeletionConfirmation, FetchedOciArtifact, GhcrConfig, INDEX_TAG,
    IndexClient, ManifestClient, OciClient, PackageDeletionPreview, PreparedIndex, RawManifest,
    RetentionClient, TagList, UploadedLedger,
};
pub use codec::{DEFAULT_ZSTD_COMPRESSION_LEVEL, DecodedIndex, IndexCodec};
pub use error::{OciError, TokenError, TransportError};
pub use integrity::{ContentDigest, verify_buffered_body, verify_size};
pub use limits::{OciReadLimits, ReadLimit, ReadLimitsError};
pub use manifest::{
    CacheLayerMediaType, DescriptorMediaType, EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE,
    OCI_IMAGE_CONFIG_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MANIFEST_MEDIA_TYPE,
    OciArtifactManifest, OciDescriptor, OciImageIndex, OciImageManifest, OciPlatform,
    build_image_index,
};
pub use mock::{MockPutRequest, MockResponse, MockRouterTransport};
pub use nixcache_core::{
    BuildReceipt, CacheIndexRoot, IndexEntry, NUM_SHARDS, NarDigest, NarInfo, NarInfoMeta,
    OriginMetadata, PathOutcome, RECEIPT_VERSION, SCHEMA_VERSION_V10, ShardDataPayload,
    ShardDescriptor, StoreHash, SystemArch, build_nar_lookup_map, calculate_shard_id,
    compute_merkle_root, compute_shard_merkle_hash, diff_shard_descriptors, extract_nar_basename,
    extract_store_hash, extract_store_hash_str, partition_entries_by_shard, shard_id_to_prefix,
};
pub use token::TokenManager;
/// 流式哈希状态只会在底层流观察到 EOF 后提供完整 body digest；错误、提前
/// drop 或尚未结束的流都不会暴露可用于 OCI 身份的部分 digest。
pub use transport::{
    HashingStream, MetadataCacheStats, OciBlobStream, OciTransport, StreamHashState,
    StreamHashStatus, VerifiedBlobStream, check_content_length, collect_limited,
    parse_content_length,
};
