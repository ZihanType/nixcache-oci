use crate::error::descriptor_error;
use crate::error::oci_error;
use bytes::Bytes;
use error2::prelude::*;
use nixcache_core::widen;
use rmp_serde::{from_read, to_vec_named};
use serde::{Serialize, de::DeserializeOwned};

pub use crate::compression::DEFAULT_ZSTD_COMPRESSION_LEVEL;
use crate::{ZstdCodec, error::OciError, manifest::CacheLayerMediaType};

/// OCI 清单和回执仍使用 JSON，压缩元数据统一使用带字段名的 MessagePack。
pub fn encode_metadata<T: Serialize>(data: &T) -> Result<Vec<u8>, OciError> {
    to_vec_named(data)
        .context(descriptor_error::Encode2)
        .context(oci_error::InvalidDescriptor2)
}

pub fn decode_metadata<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, OciError> {
    let mut input = bytes;
    let result = from_read(&mut input)
        .context(descriptor_error::Decode2)
        .context(oci_error::InvalidDescriptor2)?;
    if !input.is_empty() {
        return Err(descriptor_error::TrailingBytes2
            .build()
            .context(oci_error::InvalidDescriptor2));
    }
    Ok(result)
}

/// 强类型索引与清单编解码器 (Schema v10)
pub struct IndexCodec;

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct DecodedIndex<T> {
    pub value: T,
    pub media_type: CacheLayerMediaType,
    pub uncompressed_size: u64,
}

impl IndexCodec {
    /// 紧凑序列化并使用 Zstd 压缩为二进制 Blob
    pub fn encode_zstd<T: Serialize>(data: &T, level: i32) -> Result<Bytes, OciError> {
        let encoded = encode_metadata(data).attach()?;

        // 2. 统一底层跨平台 Zstd 压缩
        let compressed = ZstdCodec::compress(&encoded, level).context(oci_error::Compression2)?;
        Ok(compressed)
    }

    /// 严格通过 Zstd 解压并反序列化
    pub fn decode_zstd<T: DeserializeOwned>(
        raw_bytes: &[u8],
        media_type_str: &str,
        max_uncompressed_bytes: u64,
    ) -> Result<DecodedIndex<T>, OciError> {
        // 1. 严格校验媒体类型
        let media_type = CacheLayerMediaType::parse(media_type_str).ok_or_else(|| {
            oci_error::UnsupportedMediaType2 {
                value: media_type_str.to_string(),
            }
            .build()
        })?;

        // 2. 统一底层跨平台解压并反序列化
        let uncompressed = ZstdCodec::decompress_limited(raw_bytes, max_uncompressed_bytes)
            .context(oci_error::Compression2)?;
        let uncompressed_size = widen(uncompressed.len());
        let parsed: T = decode_metadata(&uncompressed).attach()?;
        Ok(DecodedIndex {
            value: parsed,
            media_type,
            uncompressed_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::IndexCodec;
    use crate::{CompressionError, ZstdCodec, error::OciError, manifest::CacheLayerMediaType};

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct SampleData {
        name: String,
        items: Vec<u32>,
        nested: Option<String>,
    }

    #[test]
    fn test_cache_layer_media_type_parsing_and_helpers() {
        assert_eq!(
            CacheLayerMediaType::parse("application/vnd.nix.cache.root.v10+msgpack+zstd"),
            Some(CacheLayerMediaType::RootIndexV10Zstd)
        );
        assert_eq!(
            CacheLayerMediaType::parse("application/vnd.nix.cache.shard.v10+msgpack+zstd"),
            Some(CacheLayerMediaType::ShardDataV10Zstd)
        );
        assert_eq!(
            CacheLayerMediaType::parse("application/vnd.nix.cache.root.v10+json+zstd"),
            None
        );
        assert_eq!(
            CacheLayerMediaType::parse("application/vnd.oci.image.layer.v1.tar+gzip"),
            None
        );
    }

    #[test]
    fn test_encode_and_decode_zstd_roundtrip() {
        let original = SampleData {
            name: "test-node".to_string(),
            items: vec![10, 20, 30, 40, 50],
            nested: Some("inner value".to_string()),
        };

        let encoded = IndexCodec::encode_zstd(&original, 3).expect("Encoding should succeed");
        assert!(ZstdCodec::is_valid_magic(&encoded));

        let decoded =
            IndexCodec::decode_zstd(&encoded, CacheLayerMediaType::ROOT_INDEX_V10_ZSTD, 1024)
                .expect("Decoding should succeed");
        assert_eq!(original, decoded.value);
    }

    #[test]
    fn test_decode_rejects_unsupported_media_type() {
        let original = SampleData {
            name: "test".to_string(),
            items: vec![1],
            nested: None,
        };
        let encoded = IndexCodec::encode_zstd(&original, 3).unwrap();

        let unsupported_type = "application/octet-stream";
        let err = IndexCodec::decode_zstd::<SampleData>(&encoded, unsupported_type, 1024)
            .expect_err("Should reject unsupported media type");

        match err {
            OciError::UnsupportedMediaType { value: mt, .. } => {
                assert_eq!(mt, unsupported_type);
            }
            _ => panic!("Expected UnsupportedMediaType, got: {:?}", err),
        }
    }

    #[test]
    fn test_decode_rejects_invalid_magic() {
        let plain_json = br#"{"name":"test","items":[1,2,3],"nested":null}"#;
        let err = IndexCodec::decode_zstd::<SampleData>(
            plain_json,
            CacheLayerMediaType::ROOT_INDEX_V10_ZSTD,
            1024,
        )
        .expect_err("Should reject non-zstd plain JSON payload");

        match err {
            OciError::Compression {
                source: CompressionError::InvalidMagic { .. },
                ..
            } => {}
            _ => panic!("Expected CompressionError::InvalidMagic, got: {:?}", err),
        }
    }

    #[test]
    fn test_decode_rejects_short_or_empty_bytes() {
        let empty = b"";
        let err = IndexCodec::decode_zstd::<SampleData>(
            empty,
            CacheLayerMediaType::SHARD_DATA_V10_ZSTD,
            1024,
        )
        .expect_err("Should reject empty bytes");

        match err {
            OciError::Compression {
                source: CompressionError::EmptyBuffer { .. },
                ..
            } => {}
            _ => panic!("Expected CompressionError::EmptyBuffer, got: {:?}", err),
        }
    }

    #[test]
    fn test_decode_rejects_corrupted_payload_with_valid_magic() {
        let mut corrupt = vec![0x28, 0xB5, 0x2F, 0xFD];
        corrupt.extend_from_slice(b"completely corrupted trailing garbage bytes");

        let err = IndexCodec::decode_zstd::<SampleData>(
            &corrupt,
            CacheLayerMediaType::ROOT_INDEX_V10_ZSTD,
            1024,
        )
        .expect_err("Should reject corrupted payload");

        match err {
            OciError::Compression {
                source: CompressionError::Decode { .. },
                ..
            } => {}
            _ => panic!(
                "Expected CompressionError for corrupted payload, got: {:?}",
                err
            ),
        }
    }
}
