//! 增量验收只读原快照最终选定的归档，无需复制其引用的旧依赖。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::ErrorKind,
};

use async_compression::tokio::bufread::ZstdDecoder;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use error2::prelude::*;
use futures_util::{Stream, StreamExt, stream};
use nixcache_core::{
    IndexEntry, NarDigest, NixHash, StoreHash,
    error::core_error,
    metadata::{PrivateArchive, SignedEntry},
    runtime_debug, widen,
};
use nixcache_ghcr::{ContentDigest, OciClient, OciError, OciTransport};
use ring::digest::{Context, SHA256};
use tokio::io::{AsyncBufRead, AsyncReadExt};
use tokio_util::io::StreamReader;

use crate::{
    BuilderError,
    error::builder_error,
    nix::exporter::ExportedStorePath,
    receipt::Submission,
    validation::archive_error,
    workflow::{WorkflowError, workflow_error},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Archive {
    compressed: u64,
    raw: u64,
    hash: NixHash,
}

impl Archive {
    fn signed(proof: &SignedEntry<'_>) -> Self {
        Self {
            compressed: proof.size().get(),
            raw: proof.entry().nar_size.get(),
            hash: proof.entry().narinfo_meta.nar_hash.clone(),
        }
    }

    async fn verify(&self, reader: impl AsyncBufRead + Unpin) -> Result<(), BuilderError> {
        let mut decoder = ZstdDecoder::new(reader);
        // 读到源流真正结束，让底层 VerifiedBlobStream 完成压缩摘要核对。
        decoder.multiple_members(true);
        let mut digest = Context::new(&SHA256);
        let mut remaining = self.raw;
        // 固定缓冲区，内存不随归档大小增长。
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = decoder
                .read(&mut buf)
                .await
                .context(archive_error::Decode2)
                .context(builder_error::Archive2)?;
            if n == 0 {
                break;
            }
            remaining = remaining.checked_sub(widen(n)).ok_or(
                archive_error::Oversized2 {
                    expected: self.raw,
                    actual: self.raw.abs_diff(remaining).saturating_add(widen(n)),
                }
                .build()
                .context(builder_error::Archive2),
            )?;
            digest.update(&buf[..n]);
        }
        let actual = STANDARD.encode(digest.finish());
        let hash = NixHash::try_from(format!("sha256-{actual}"))
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        if remaining != 0 || hash.nix32() != self.hash.nix32() {
            return Err(archive_error::NarMismatch2 {
                expected_size: self.raw,
                expected_hash: Box::new(self.hash.clone()),
                actual_size: self.raw.abs_diff(remaining),
                actual_hash: Box::new(hash),
            }
            .build()
            .context(builder_error::Archive2));
        }
        Ok(())
    }
}

// 一个路径在某平台被上传，也可能仅在另一平台的运行时闭包中出现。
#[derive(Default)]
pub(super) struct Selection {
    archives: BTreeMap<NarDigest, Archive>,
    copies: HashMap<NarDigest, usize>,
    runtime: BTreeSet<StoreHash>,
    probes: BTreeSet<StoreHash>,
    pub peak_bytes: u64,
}

impl Selection {
    // 核实签名后，上传结果与生产最终选定的版本可能压缩方式不同。
    // 一旦摘要相同，压缩大小、原始摘要和大小必须全部一致。
    pub(super) fn include_archive(&mut self, signed: &SignedEntry<'_>) -> Result<(), BuilderError> {
        let archive = Archive::signed(signed);
        let entry = signed.entry();
        if self
            .archives
            .get(&entry.nar_digest)
            .is_some_and(|prior| prior != &archive)
        {
            return Err(archive_error::SharedMetadata2
                .build()
                .context(builder_error::Archive2));
        }
        self.archives.insert(entry.nar_digest.clone(), archive);
        Ok(())
    }

    pub fn is_probe(&self, hash: &StoreHash) -> bool {
        self.probes.contains(hash)
    }

    pub fn archive_count(&self) -> usize {
        self.archives.len()
    }

    pub fn include(
        &mut self,
        s: &Submission,
        entries: &BTreeMap<StoreHash, IndexEntry>,
    ) -> Result<(), BuilderError> {
        self.probes.insert(s.capture.probe.hash().clone());
        let runtime = s.capture.runtime.iter().collect::<BTreeSet<_>>();
        let mut bytes = 0u64;
        for item in &s.capture.paths {
            let hash = item.path.hash().clone();
            if runtime.contains(&item.path) {
                if let Some(entry) = entries.get(&hash) {
                    let count = self.copies.entry(entry.nar_digest.clone()).or_default();
                    *count = count
                        .checked_add(1)
                        .context(archive_error::Overflow2)
                        .context(builder_error::Archive2)?;
                }
                self.runtime.insert(hash);
                bytes = bytes.checked_add(item.nar_size.get()).ok_or(
                    archive_error::ClosureTooLarge2
                        .build()
                        .context(builder_error::Archive2),
                )?;
            }
        }
        // 各平台顺序验收并立即释放文件缓存。
        self.peak_bytes = self.peak_bytes.max(bytes);
        Ok(())
    }

    pub fn select(
        &self,
        entries: &BTreeMap<StoreHash, IndexEntry>,
        changed: &BTreeSet<StoreHash>,
        full: bool,
    ) -> Result<Downloads, BuilderError> {
        let mut selected = Downloads::default();
        let archives = &self.archives;
        for hash in &self.probes {
            let entry = entries.get(hash).ok_or(
                archive_error::MissingProbe2
                    .build()
                    .context(builder_error::Archive2),
            )?;
            selected.private.insert(entry.nar_digest.clone());
        }
        let probes = selected.private.clone();
        // 构建依赖的新路径和另一平台未变化的运行时路径可以共用同一压缩归档。
        let changed_bodies: BTreeSet<_> = changed
            .iter()
            .filter_map(|hash| entries.get(hash).map(|entry| &entry.nar_digest))
            .collect();
        for hash in &self.runtime {
            if let Some(entry) = entries.get(hash) {
                let digest = &entry.nar_digest;
                if !full && !changed_bodies.contains(digest) {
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
                selected.official = selected
                    .official
                    .checked_add(1)
                    .context(archive_error::Overflow2)
                    .context(builder_error::Archive2)?;
            }
        }
        if full {
            // 完整验收只在不同恢复任务重复使用同一归档时临时保留其压缩副本。
            for (digest, count) in &self.copies {
                if *count > 1 {
                    selected.shared_bytes = selected
                        .shared_bytes
                        .checked_add(archives[digest].compressed)
                        .ok_or(
                            archive_error::SharedTooLarge2
                                .build()
                                .context(builder_error::Archive2),
                        )?;
                }
            }
        }
        Ok(selected)
    }
}

#[must_use]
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
    path: &ExportedStorePath,
) -> Result<u64, BuilderError> {
    let archive = Archive {
        compressed: path.file_size(),
        raw: path.nar_size.get(),
        hash: path.narinfo_meta.nar_hash.clone(),
    };
    let mut bytes = 0;
    archive
        .download(oci, &path.nar_digest, &mut bytes)
        .await
        .attach()?;
    Ok(bytes)
}

/// 生成清单之前，先按原路径的压缩约束核实刚刚上传的正文。
pub(crate) async fn verify_body<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    path: PrivateArchive<'_>,
) -> Result<u64, BuilderError> {
    let entry = path.entry();
    let archive = Archive {
        compressed: path.size().get(),
        raw: entry.nar_size.get(),
        hash: entry.narinfo_meta.nar_hash.clone(),
    };
    let mut bytes = 0;
    archive
        .download(oci, &entry.nar_digest, &mut bytes)
        .await
        .attach()?;
    Ok(bytes)
}

impl Archive {
    async fn download<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
        digest: &NarDigest,
        bytes: &mut u64,
    ) -> Result<(), BuilderError> {
        let response = oci
            .blobs()
            .stream(&ContentDigest::from(digest))
            .await
            .context(builder_error::Oci2)?;
        if response.status().as_u16() != 200 {
            return Err(archive_error::Truncated2
                .build()
                .context(builder_error::Archive2));
        }
        self.verify_stream(response.into_stream(), bytes)
            .await
            .attach()?;
        runtime_debug!("归档下载和校验完成，压缩大小 {} 字节", self.compressed);
        Ok(())
    }

    async fn verify_stream(
        &self,
        stream: impl Stream<Item = Result<Bytes, OciError>> + Unpin,
        bytes: &mut u64,
    ) -> Result<(), BuilderError> {
        // AsyncRead 只能用 I/O 错误中断解压。单独保留上游错误，避免把断流误判为归档损坏。
        let mut upstream = None;
        let body = stream.map(|chunk| {
            let chunk = chunk.context(builder_error::Oci2).and_then(|chunk| {
                *bytes = bytes
                    .checked_add(widen(chunk.len()))
                    .context(archive_error::DownloadOverflow2)
                    .context(builder_error::Archive2)?;
                Ok(chunk)
            });
            chunk.map_err(|error| {
                upstream = Some(error);
                ErrorKind::UnexpectedEof
            })
        });
        let verified = self.verify(StreamReader::new(body)).await.attach();
        if let Some(error) = upstream {
            return Err(error);
        }
        verified?;
        if *bytes != self.compressed {
            return Err(archive_error::SizeConflict2 {
                expected: self.compressed,
                actual: *bytes,
            }
            .build()
            .context(builder_error::Archive2));
        }
        Ok(())
    }
}

impl Downloads {
    pub(super) fn count(&self) -> Result<usize, WorkflowError> {
        self.private
            .len()
            .checked_add(self.official)
            .context(workflow_error::StatisticsOverflow2)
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
                let result = archive.download(oci, &digest, &mut bytes).await.attach();
                (digest, bytes, result)
            })
            .buffer_unordered(PARALLEL);
        let mut total = 0u64;
        while let Some((digest, bytes, result)) = downloads.next().await {
            total = total.checked_add(bytes).ok_or(
                archive_error::DownloadOverflow2
                    .build()
                    .context(builder_error::Archive2),
            )?;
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
    use nixcache_ghcr::error::oci_error;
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
            compressed: widen(bytes.len()),
            raw: 3,
            hash: NixHash::try_from(format!("sha256-{raw}")).unwrap(),
        };
        expected.verify(bytes.as_slice()).await.unwrap();
        // 解压已成功，流尾仍可能返回注册表的校验错误，且要计入已读字节。
        let body = stream::iter([
            Ok(Bytes::copy_from_slice(&bytes)),
            oci_error::SizeMismatch2 {
                target: "archive",
                expected: expected.compressed.checked_add(1).unwrap(),
                actual: expected.compressed,
            }
            .fail(),
        ]);
        let mut received = 0;
        assert!(
            matches!(expected.verify_stream(body, &mut received).await, Err(BuilderError::Oci { source: OciError::SizeMismatch { actual, .. }, .. }) if actual == expected.compressed)
        );
        assert_eq!(received, expected.compressed);
        expected.raw = 4;
        use crate::validation::ArchiveError;
        assert!(matches!(
            expected.verify(bytes.as_slice()).await,
            Err(BuilderError::Archive {
                source: ArchiveError::NarMismatch {
                    expected_size: 4,
                    actual_size: 3,
                    ..
                },
                ..
            })
        ));
        expected.raw = 3;
        let mut extra = bytes.clone();
        extra.extend(&bytes);
        assert!(expected.verify(extra.as_slice()).await.is_err());
        bytes.push(0);
        assert!(expected.verify(bytes.as_slice()).await.is_err());
        bytes.pop();
        let wrong = STANDARD.encode(digest(&SHA256, b"xyz"));
        expected.hash = NixHash::try_from(format!("sha256-{wrong}")).unwrap();
        let failure = expected.verify(bytes.as_slice()).await.unwrap_err();
        assert!(
            matches!(failure, BuilderError::Archive { source: ArchiveError::NarMismatch { expected_hash, actual_hash, expected_size:3, actual_size:3, .. }, .. } if *expected_hash == expected.hash && actual_hash != expected_hash)
        );
    }
}
