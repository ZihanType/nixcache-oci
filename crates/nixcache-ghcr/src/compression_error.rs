use error2::prelude::*;
use std::io;

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum CompressionError {
    #[error2(display(
        "Invalid Zstd magic number header (found 0x{found:08X}, expected 0x28B52FFD)"
    ))]
    InvalidMagic { found: u32, backtrace: Backtrace },

    #[error2(display("Empty buffer supplied for decompression"))]
    EmptyBuffer { backtrace: Backtrace },

    #[error2(display("Zstd decompressed output exceeds limit {limit} bytes (observed {actual})"))]
    OutputLimitExceeded {
        limit: u64,
        actual: u64,
        backtrace: Backtrace,
    },

    #[error2(display("Zstd 编码失败：{source}"))]
    Encode {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("Zstd 解码失败：{source}"))]
    Decode {
        source: io::Error,
        backtrace: Backtrace,
    },
}
