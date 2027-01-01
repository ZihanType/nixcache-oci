use error2::prelude::*;
use nixcache_core::widen;
use std::{
    fmt,
    num::{NonZeroU64, NonZeroUsize, TryFromIntError},
};
use tokio::sync::Semaphore;

use nixcache_core::{IndexValidationLimits, NUM_SHARDS};

/// OCI 远端读取的资源上限。
///
/// 所有字段都是协议外的防御性限制。构造和覆盖限制时会先检查非零及
/// 当前平台上需要分配内存的限制会检查 `usize` 可表示性；streaming 上限只累计
/// `u64` 字节数，因此不要求在 32 位平台转换为 `usize`。
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciReadLimits {
    max_manifest_bytes: NonZeroUsize,
    max_buffered_blob_bytes: NonZeroUsize,
    max_streamed_blob_bytes: NonZeroU64,
    max_index_uncompressed_bytes: NonZeroUsize,
    max_image_index_descriptors: NonZeroUsize,
    max_manifest_layers: NonZeroUsize,
    max_shard_entries: NonZeroUsize,
    max_parallel_reads: NonZeroUsize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadLimit {
    ManifestBytes,
    BufferedBlobBytes,
    StreamedBlobBytes,
    IndexUncompressedBytes,
    ImageIndexDescriptors,
    ManifestLayers,
    ShardEntries,
    ParallelReads,
}

impl fmt::Display for ReadLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ManifestBytes => "max_manifest_bytes",
            Self::BufferedBlobBytes => "max_buffered_blob_bytes",
            Self::StreamedBlobBytes => "max_streamed_blob_bytes",
            Self::IndexUncompressedBytes => "max_index_uncompressed_bytes",
            Self::ImageIndexDescriptors => "max_image_index_descriptors",
            Self::ManifestLayers => "max_manifest_layers",
            Self::ShardEntries => "max_shard_entries",
            Self::ParallelReads => "max_parallel_reads",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error2)]
#[error2(module, vis(pub))]
pub enum ReadLimitsError {
    #[error2(display("OCI read limit '{field}' must be greater than zero"))]
    Zero {
        field: ReadLimit,
        backtrace: Backtrace,
    },
    #[error2(display("OCI read limit '{field}' ({value}) cannot be represented on this platform"))]
    NotRepresentable {
        field: ReadLimit,
        value: u64,
        source: TryFromIntError,
        backtrace: Backtrace,
    },
    #[error2(display("并发读取数 {requested} 超过信号量容量 {maximum}"))]
    ParallelCapacity {
        requested: usize,
        maximum: usize,
        backtrace: Backtrace,
    },
}

fn memory_limit(field: ReadLimit, value: u64) -> Result<NonZeroUsize, ReadLimitsError> {
    let size =
        usize::try_from(value).context(read_limits_error::NotRepresentable2 { field, value })?;
    let size = NonZeroUsize::new(size).context(read_limits_error::Zero2 { field })?;
    if field == ReadLimit::ParallelReads && size.get() > Semaphore::MAX_PERMITS {
        return read_limits_error::ParallelCapacity2 {
            requested: size.get(),
            maximum: Semaphore::MAX_PERMITS,
        }
        .fail();
    }
    Ok(size)
}

fn streamed_limit(value: u64) -> Result<NonZeroU64, ReadLimitsError> {
    NonZeroU64::new(value).context(read_limits_error::Zero2 {
        field: ReadLimit::StreamedBlobBytes,
    })
}

impl Default for OciReadLimits {
    fn default() -> Self {
        // v10 根、账本各占一层，另有全部非空分片。
        Self::try_new(
            4 << 20,
            64 << 20,
            16 << 30,
            64 << 20,
            1024,
            widen(NUM_SHARDS).checked_add(2).expect("v10 分片数固定"),
            500_000,
            16,
        )
        .expect("默认读取限制在所有支持的平台上可表示")
    }
}

impl OciReadLimits {
    /// 从所有限制值构造配置。数值使用 `u64`，内存分配相关限制即使在 32 位
    /// target 上也会在这里明确拒绝无法安全转换为 `usize` 的配置。
    #[expect(
        clippy::too_many_arguments,
        reason = "构造时逐项核实全部独立读取上限，调用方必须提供每一项"
    )]
    pub fn try_new(
        max_manifest_bytes: u64,
        max_buffered_blob_bytes: u64,
        max_streamed_blob_bytes: u64,
        max_index_uncompressed_bytes: u64,
        max_image_index_descriptors: u64,
        max_manifest_layers: u64,
        max_shard_entries: u64,
        max_parallel_reads: u64,
    ) -> Result<Self, ReadLimitsError> {
        Ok(Self {
            max_manifest_bytes: memory_limit(ReadLimit::ManifestBytes, max_manifest_bytes)
                .attach()?,
            max_buffered_blob_bytes: memory_limit(
                ReadLimit::BufferedBlobBytes,
                max_buffered_blob_bytes,
            )
            .attach()?,
            max_streamed_blob_bytes: streamed_limit(max_streamed_blob_bytes).attach()?,
            max_index_uncompressed_bytes: memory_limit(
                ReadLimit::IndexUncompressedBytes,
                max_index_uncompressed_bytes,
            )
            .attach()?,
            max_image_index_descriptors: memory_limit(
                ReadLimit::ImageIndexDescriptors,
                max_image_index_descriptors,
            )
            .attach()?,
            max_manifest_layers: memory_limit(ReadLimit::ManifestLayers, max_manifest_layers)
                .attach()?,
            max_shard_entries: memory_limit(ReadLimit::ShardEntries, max_shard_entries).attach()?,
            max_parallel_reads: memory_limit(ReadLimit::ParallelReads, max_parallel_reads)
                .attach()?,
        })
    }

    pub fn max_manifest_bytes(&self) -> u64 {
        widen(self.max_manifest_bytes.get())
    }

    pub fn with_max_manifest_bytes(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_manifest_bytes = memory_limit(ReadLimit::ManifestBytes, value).attach()?;
        Ok(self)
    }

    pub fn max_buffered_blob_bytes(&self) -> u64 {
        widen(self.max_buffered_blob_bytes.get())
    }

    pub fn with_max_buffered_blob_bytes(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_buffered_blob_bytes =
            memory_limit(ReadLimit::BufferedBlobBytes, value).attach()?;
        Ok(self)
    }

    pub fn max_streamed_blob_bytes(&self) -> u64 {
        self.max_streamed_blob_bytes.get()
    }

    pub fn with_max_streamed_blob_bytes(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_streamed_blob_bytes = streamed_limit(value).attach()?;
        Ok(self)
    }

    pub fn max_index_uncompressed_bytes(&self) -> u64 {
        widen(self.max_index_uncompressed_bytes.get())
    }

    pub fn with_max_index_uncompressed_bytes(
        mut self,
        value: u64,
    ) -> Result<Self, ReadLimitsError> {
        self.max_index_uncompressed_bytes =
            memory_limit(ReadLimit::IndexUncompressedBytes, value).attach()?;
        Ok(self)
    }

    pub fn max_image_index_descriptors(&self) -> u64 {
        widen(self.max_image_index_descriptors.get())
    }

    pub fn with_max_image_index_descriptors(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_image_index_descriptors =
            memory_limit(ReadLimit::ImageIndexDescriptors, value).attach()?;
        Ok(self)
    }

    pub fn max_manifest_layers(&self) -> u64 {
        widen(self.max_manifest_layers.get())
    }

    pub fn with_max_manifest_layers(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_manifest_layers = memory_limit(ReadLimit::ManifestLayers, value).attach()?;
        Ok(self)
    }

    pub fn max_shard_entries(&self) -> u64 {
        widen(self.max_shard_entries.get())
    }

    pub fn with_max_shard_entries(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_shard_entries = memory_limit(ReadLimit::ShardEntries, value).attach()?;
        Ok(self)
    }

    pub fn max_parallel_reads(&self) -> usize {
        self.max_parallel_reads.get()
    }

    pub fn with_max_parallel_reads(mut self, value: u64) -> Result<Self, ReadLimitsError> {
        self.max_parallel_reads = memory_limit(ReadLimit::ParallelReads, value).attach()?;
        Ok(self)
    }
}

impl IndexValidationLimits for OciReadLimits {
    fn max_shard_entries(&self) -> u64 {
        self.max_shard_entries()
    }

    fn max_uncompressed_bytes(&self) -> u64 {
        self.max_index_uncompressed_bytes()
    }

    fn max_nar_size(&self) -> u64 {
        self.max_streamed_blob_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::{OciReadLimits, ReadLimit, ReadLimitsError, Semaphore};
    use nixcache_core::widen;

    #[test]
    fn defaults_are_bounded_and_stream_limit_is_large() {
        let limits = OciReadLimits::default();
        assert_eq!(limits.max_manifest_bytes(), (4 << 20));
        assert_eq!(limits.max_buffered_blob_bytes(), (64 << 20));
        assert_eq!(limits.max_streamed_blob_bytes(), (16 << 30));
        assert_eq!(limits.max_parallel_reads(), 16);
    }

    #[test]
    fn refuses_unrepresentable_semaphore_before_client_construction() {
        let capacity = Semaphore::MAX_PERMITS;
        let limits = OciReadLimits::default()
            .with_max_parallel_reads(widen(capacity))
            .unwrap();
        assert_eq!(limits.max_parallel_reads(), capacity);
        let excess = limits.with_max_parallel_reads(widen(capacity).checked_add(1).unwrap());
        assert!(
            matches!(excess, Err(ReadLimitsError::ParallelCapacity { requested, maximum, .. })
            if requested == capacity.checked_add(1).unwrap() && maximum == capacity)
        );
    }

    #[test]
    fn zero_overrides_are_rejected() {
        let error = OciReadLimits::default()
            .with_max_parallel_reads(0)
            .expect_err("zero concurrency must not be accepted");
        assert!(matches!(
            error,
            ReadLimitsError::Zero {
                field: ReadLimit::ParallelReads,
                ..
            }
        ));
    }
}
