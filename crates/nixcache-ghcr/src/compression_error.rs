use std::io;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum CompressionError {
    #[error("Invalid Zstd magic number header (found 0x{found:08X}, expected 0x28B52FFD)")]
    InvalidMagic { found: u32 },

    #[error("Empty buffer supplied for decompression")]
    EmptyBuffer,

    #[error("Zstd decompressed output exceeds limit {limit} bytes (observed {actual})")]
    OutputLimitExceeded { limit: u64, actual: u64 },

    #[error("Zstd 编码失败：{0}")]
    Encode(#[source] io::Error),
    #[error("Zstd 解码失败：{0}")]
    Decode(#[source] io::Error),
}
