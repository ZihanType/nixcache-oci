use crate::compression_error::compression_error;
use error2::prelude::*;
use nixcache_core::widen;
use std::io::{Read, Write};

use bytes::Bytes;
use zstd::stream::{Decoder, Encoder};

use crate::compression_error::CompressionError;

/// Zstd 压缩默认等级
pub const DEFAULT_ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Zstd 标准 Magic Number (Little-Endian: 0x28, 0xB5, 0x2F, 0xFD)
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

pub struct ZstdCodec;

impl ZstdCodec {
    /// 校验二进制切片是否以合法的 Zstd Magic Number 开头
    pub fn is_valid_magic(bytes: &[u8]) -> bool {
        bytes.len() >= 4 && bytes[0..4] == ZSTD_MAGIC
    }

    pub fn compress(data: &[u8], level: i32) -> Result<Bytes, CompressionError> {
        let mut encoder = Encoder::new(Vec::with_capacity(data.len().div_euclid(4)), level)
            .context(compression_error::Encode2)?;
        // 将压缩窗口限制在 8 MiB，约束解码时的内存占用。
        encoder.window_log(23).context(compression_error::Encode2)?;
        encoder
            .write_all(data)
            .context(compression_error::Encode2)?;
        Ok(Bytes::from(
            encoder.finish().context(compression_error::Encode2)?,
        ))
    }

    /// 严格解压 Zstd 格式二进制 Blob，并限制解压输出。
    pub fn decompress_limited(
        raw_bytes: &[u8],
        max_output_bytes: u64,
    ) -> Result<Vec<u8>, CompressionError> {
        if raw_bytes.is_empty() {
            return compression_error::EmptyBuffer2.fail();
        }
        if !Self::is_valid_magic(raw_bytes) {
            let found = if raw_bytes.len() >= 4 {
                u32::from_le_bytes(raw_bytes[0..4].try_into().unwrap())
            } else {
                let mut buf = [0u8; 4];
                buf[..raw_bytes.len()].copy_from_slice(raw_bytes);
                u32::from_le_bytes(buf)
            };
            return compression_error::InvalidMagic2 { found }.fail();
        }

        let decoder = Decoder::new(raw_bytes).context(compression_error::Decode2)?;
        let mut uncompressed = Vec::new();
        decoder
            .take(max_output_bytes.saturating_add(1))
            .read_to_end(&mut uncompressed)
            .context(compression_error::Decode2)?;
        if widen(uncompressed.len()) > max_output_bytes {
            return compression_error::OutputLimitExceeded2 {
                limit: max_output_bytes,
                actual: widen(uncompressed.len()),
            }
            .fail();
        }
        Ok(uncompressed)
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_ZSTD_COMPRESSION_LEVEL, ZSTD_MAGIC, ZstdCodec};
    use crate::compression_error::CompressionError;

    #[test]
    fn test_magic_detection() {
        assert!(ZstdCodec::is_valid_magic(&ZSTD_MAGIC));
        assert!(ZstdCodec::is_valid_magic(&[
            0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x01
        ]));
        assert!(!ZstdCodec::is_valid_magic(&[0x00, 0x00, 0x00, 0x00]));
        assert!(!ZstdCodec::is_valid_magic(&[0x28, 0xB5, 0x2F]));
        assert!(!ZstdCodec::is_valid_magic(&[]));
    }

    #[test]
    fn test_compress_and_decompress_roundtrip() {
        let sample_payload = b"Hello NixCache OCI! This is an uncompressed test payload for Zstd codec verification.";
        let compressed = ZstdCodec::compress(sample_payload, DEFAULT_ZSTD_COMPRESSION_LEVEL)
            .expect("Compression should succeed");
        assert!(ZstdCodec::is_valid_magic(&compressed));

        let decompressed =
            ZstdCodec::decompress_limited(&compressed, 1024).expect("Decompression should succeed");
        assert_eq!(sample_payload.as_slice(), decompressed.as_slice());
    }

    #[test]
    fn test_decompress_rejects_invalid_magic() {
        let invalid = b"plain text without zstd header";
        let err =
            ZstdCodec::decompress_limited(invalid, 1024).expect_err("Should reject invalid magic");
        match err {
            CompressionError::InvalidMagic { .. } => {}
            _ => panic!("Expected InvalidMagic, got: {:?}", err),
        }
    }

    #[test]
    fn test_decompress_rejects_empty_payload() {
        let empty = b"";
        let err =
            ZstdCodec::decompress_limited(empty, 1024).expect_err("Should reject empty bytes");
        match err {
            CompressionError::EmptyBuffer { .. } => {}
            _ => panic!("Expected EmptyBuffer, got: {:?}", err),
        }
    }

    #[test]
    fn test_decompress_rejects_corrupted_data_with_magic() {
        let mut corrupted = ZSTD_MAGIC.to_vec();
        corrupted.extend_from_slice(b"corrupted-invalid-stream-payload");
        let err = ZstdCodec::decompress_limited(&corrupted, 1024)
            .expect_err("Should reject corrupted data");
        assert!(matches!(err, CompressionError::Decode { .. }));
    }

    #[test]
    fn test_decompress_enforces_output_limit_at_the_boundary() {
        let payload = vec![b'x'; 1025];
        let compressed = ZstdCodec::compress(&payload, DEFAULT_ZSTD_COMPRESSION_LEVEL)
            .expect("Compression should succeed");

        assert_eq!(
            ZstdCodec::decompress_limited(&compressed, 1025)
                .expect("exact output limit should succeed")
                .len(),
            1025
        );
        assert!(matches!(
            ZstdCodec::decompress_limited(&compressed, 1024),
            Err(CompressionError::OutputLimitExceeded {
                limit: 1024,
                actual: 1025,
                ..
            })
        ));
    }
}
