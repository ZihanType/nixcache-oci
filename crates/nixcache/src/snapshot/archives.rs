//! 轻量验收只读原快照最终选定的归档，无需复制其引用的旧依赖。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Error,
};

use async_compression::tokio::bufread::ZstdDecoder;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{IndexEntry, NarDigest, PathOutcome, StoreHash, validate_store_path};
use nixcache_ghcr::{OciClient, OciTransport};
use ring::digest::{Context, SHA256};
use tokio::io::{AsyncBufRead, AsyncReadExt};
use tokio_util::io::StreamReader;

use crate::{
    BuilderError,
    receipt::{Submission, nix32},
    retention::invalid,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Archive {
    compressed: u64,
    raw: u64,
    hash: String,
}

impl Archive {
    fn from_entry(entry: &IndexEntry) -> Result<Self, BuilderError> {
        Ok(Self {
            compressed: entry
                .narinfo_meta
                .file_size
                .ok_or_else(|| invalid("缺少压缩大小"))?,
            raw: entry.nar_size,
            hash: nix32(&entry.narinfo_meta.nar_hash)?,
        })
    }

    async fn verify(&self, reader: impl AsyncBufRead + Unpin) -> Result<(), BuilderError> {
        let mut decoder = ZstdDecoder::new(reader);
        // 读到源流真正结束，让底层 VerifiedBlobStream 完成压缩摘要核对。
        decoder.multiple_members(true);
        let mut digest = Context::new(&SHA256);
        let mut remaining = self.raw;
        // 固定缓冲区，内存不随归档大小增长。
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = decoder.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(n as u64)
                .ok_or_else(|| invalid("归档解压后超长"))?;
            digest.update(&buf[..n]);
        }
        let actual = STANDARD.encode(digest.finish());
        if remaining != 0 || nix32(&format!("sha256-{actual}"))? != self.hash {
            return Err(invalid("归档原始内容与签名元数据不符"));
        }
        Ok(())
    }
}

// 一个路径在某平台被上传，也可能仅在另一平台的运行时闭包中出现。
#[derive(Default)]
pub(super) struct Selection {
    archives: BTreeMap<NarDigest, Archive>,
    uploaded: BTreeSet<NarDigest>,
    copies: HashMap<NarDigest, usize>,
    runtime: BTreeSet<StoreHash>,
    probes: BTreeSet<StoreHash>,
    pub peak_bytes: u64,
}

impl Selection {
    // 核实签名后，上传结果与生产最终选定的版本可能压缩方式不同。
    // 一旦摘要相同，压缩大小、原始摘要和大小必须全部一致。
    fn include_archive(&mut self, entry: &IndexEntry) -> Result<(), BuilderError> {
        let archive = Archive::from_entry(entry)?;
        if self
            .archives
            .get(&entry.nar_digest)
            .is_some_and(|prior| prior != &archive)
        {
            return Err(invalid("共享归档的内容元数据不一致"));
        }
        self.archives.insert(entry.nar_digest.clone(), archive);
        Ok(())
    }

    pub fn include(&mut self, s: &Submission) -> Result<(), BuilderError> {
        for stored in s.capture.private.values() {
            self.include_archive(&stored.entry)?;
        }
        for (hash, outcome) in &s.receipt.outcomes {
            if let PathOutcome::Uploaded(actual) = outcome {
                // 跨机竞态中，仍要检查生产选定的归档，以及本机上传且被其他路径引用的同一归档。
                let winner = s
                    .capture
                    .private
                    .get(hash)
                    .ok_or_else(|| invalid("缺少本轮上传的归档"))?;
                self.include_archive(actual)?;
                self.uploaded.insert(actual.nar_digest.clone());
                self.uploaded.insert(winner.entry.nar_digest.clone());
            }
        }
        if let Some(probe) = &s.capture.probe {
            self.probes.insert(validate_store_path(probe)?);
        }
        let runtime = s.capture.runtime.iter().collect::<BTreeSet<_>>();
        let mut bytes = 0u64;
        for item in &s.capture.paths {
            if runtime.contains(&item.path) {
                let hash = validate_store_path(&item.path)?;
                if let Some(stored) = s.capture.private.get(&hash) {
                    *self
                        .copies
                        .entry(stored.entry.nar_digest.clone())
                        .or_default() += 1;
                }
                self.runtime.insert(hash);
                bytes = bytes
                    .checked_add(item.nar_size)
                    .ok_or_else(|| invalid("运行时闭包过大"))?;
            }
        }
        // 各平台顺序验收并立即释放文件缓存。
        self.peak_bytes = self.peak_bytes.max(bytes);
        Ok(())
    }

    pub fn select(
        &self,
        entries: &BTreeMap<StoreHash, IndexEntry>,
        full: bool,
    ) -> Result<Downloads, BuilderError> {
        let mut selected = Downloads::default();
        let archives = &self.archives;
        for hash in &self.probes {
            let entry = entries
                .get(hash)
                .ok_or_else(|| invalid("原快照缺少验收探针"))?;
            selected.private.insert(entry.nar_digest.clone());
        }
        let probes = selected.private.clone();
        for hash in &self.runtime {
            if let Some(entry) = entries.get(hash) {
                let digest = &entry.nar_digest;
                if !full && !self.uploaded.contains(digest) {
                    continue;
                }
                if !full && !probes.contains(digest) {
                    selected
                        .stream
                        .insert(digest.clone(), archives[digest].clone());
                }
                selected.private.insert(digest.clone());
            } else if full {
                // 回执已离线核实官方签名。
                selected.official += 1;
            }
        }
        if full {
            // 完整验收只在不同恢复任务重复使用同一归档时临时保留其压缩副本。
            for (digest, count) in &self.copies {
                if *count > 1 {
                    selected.shared_bytes = selected
                        .shared_bytes
                        .checked_add(archives[digest].compressed)
                        .ok_or_else(|| invalid("跨平台共享归档过大"))?;
                }
            }
        }
        Ok(selected)
    }
}

#[derive(Default)]
pub(super) struct Downloads {
    pub(super) shared_bytes: u64,
    private: BTreeSet<NarDigest>,
    official: usize,
    stream: BTreeMap<NarDigest, Archive>,
}

/// 首次发布时复用验收的流式校验，不依赖 GHCR 对 HEAD 或 PUT 的承诺。
pub(crate) async fn verify_uploaded<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    entry: &IndexEntry,
) -> Result<u64, BuilderError> {
    let mut bytes = 0;
    Archive::from_entry(entry)?
        .download(oci, &entry.nar_digest, &mut bytes)
        .await?;
    Ok(bytes)
}

impl Archive {
    async fn download<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
        digest: &NarDigest,
        bytes: &mut u64,
    ) -> Result<(), BuilderError> {
        let response = oci.blobs().stream(digest.as_str()).await?;
        if response.status.as_u16() != 200 {
            return Err(invalid("归档响应不完整"));
        }
        let body = response
            .stream
            .map_err(Error::other)
            .inspect_ok(|chunk| *bytes = bytes.saturating_add(chunk.len() as u64));
        self.verify(StreamReader::new(body)).await?;
        if *bytes != self.compressed {
            return Err(invalid("归档压缩大小不匹配"));
        }
        Ok(())
    }
}

impl Downloads {
    pub fn count(&self) -> usize {
        self.private.len() + self.official
    }

    pub(super) async fn verify<T: OciTransport + Clone>(
        self,
        oci: &OciClient<T>,
        mut failed: impl FnMut(&NarDigest, &BuilderError),
    ) -> Result<u64, BuilderError> {
        // 限制并行解压的内存和网络开销，同一摘要只读取一次。失败也要累计已读字节。
        const PARALLEL: usize = 4;
        let mut downloads = stream::iter(self.stream)
            .map(|(digest, archive)| async move {
                let mut bytes = 0;
                let result = archive.download(oci, &digest, &mut bytes).await;
                (digest, bytes, result)
            })
            .buffer_unordered(PARALLEL);
        let mut total = 0u64;
        while let Some((digest, bytes, result)) = downloads.next().await {
            total = total
                .checked_add(bytes)
                .ok_or_else(|| invalid("下载计量溢出"))?;
            if let Err(error) = result {
                failed(&digest, &error);
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use async_compression::tokio::write::ZstdEncoder;
    use ring::digest::digest;
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn reads_all_frames_and_checks_size_and_raw_digest() {
        let mut encoder = ZstdEncoder::new(Vec::new());
        encoder.write_all(b"abc").await.unwrap();
        encoder.shutdown().await.unwrap();
        let mut bytes = encoder.into_inner();
        let raw = STANDARD.encode(digest(&SHA256, b"abc"));
        let mut expected = Archive {
            compressed: bytes.len() as u64,
            raw: 3,
            hash: nix32(&format!("sha256-{raw}")).unwrap(),
        };
        expected.verify(bytes.as_slice()).await.unwrap();
        expected.raw = 4;
        assert!(expected.verify(bytes.as_slice()).await.is_err());
        expected.raw = 3;
        let mut extra = bytes.clone();
        extra.extend(&bytes);
        assert!(expected.verify(extra.as_slice()).await.is_err());
        bytes.push(0);
        assert!(expected.verify(bytes.as_slice()).await.is_err());
        bytes.pop();
        expected.hash = "wrong".into();
        assert!(expected.verify(bytes.as_slice()).await.is_err());
    }
}
