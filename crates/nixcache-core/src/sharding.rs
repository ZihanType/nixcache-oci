use std::{collections::HashMap, fmt, fmt::Write};

use error2::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ShardMerkleHash,
    error::{CoreError, TypeError, core_error, shard_error, type_error},
    types::{IndexEntry, NUM_SHARDS, ShardDataPayload, ShardDescriptor, StoreHash},
    widen,
};

/// Nix RFC 4648 变体 Base32 编码字符集 (长度 32)
pub const NIX_BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

const ENTRY_LEAF_DOMAIN: &str = "nixcache/merkle/v10/entry-leaf";
const SHARD_NODE_DOMAIN: &str = "nixcache/merkle/v10/shard-node";
const SHARD_ROOT_DOMAIN: &str = "nixcache/merkle/v10/shard-root";
const DESCRIPTOR_LEAF_DOMAIN: &str = "nixcache/merkle/v10/descriptor-leaf";
const ROOT_NODE_DOMAIN: &str = "nixcache/merkle/v10/root-node";
const ROOT_ROOT_DOMAIN: &str = "nixcache/merkle/v10/root-root";
const EMPTY_SUBTREE_DOMAIN: &str = "nixcache/merkle/v10/empty-subtree";

type DigestBytes = [u8; 32];

/// 将 ASCII 字节转换为 Nix Base32 对应的值 (0..31)
#[inline(always)]
pub fn nix_base32_val(byte: u8) -> Result<u8, TypeError> {
    (0u8..)
        .zip(NIX_BASE32_ALPHABET)
        .find_map(|(index, &symbol)| (symbol == byte).then_some(index))
        .context(type_error::StoreHashInvalidChar2 {
            char: char::from(byte),
            index: 0_usize,
        })
}

/// 将 Nix Base32 值 (0..31) 转换为 ASCII 字符
#[inline(always)]
pub fn nix_base32_char(val: u8) -> Result<u8, TypeError> {
    if usize::from(val) < NIX_BASE32_ALPHABET.len() {
        Ok(NIX_BASE32_ALPHABET[usize::from(val)])
    } else {
        type_error::StoreHashInvalidChar2 {
            char: char::from(val),
            index: 0_usize,
        }
        .fail()
    }
}

/// v10 只有 32 个分片，编号在构造时检查，不能以取模方式定位另一片。
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u16")]
pub struct ShardId(u16);

impl ShardId {
    pub fn get(self) -> u16 {
        self.0
    }

    pub fn all() -> impl Iterator<Item = Self> {
        (0..u16::try_from(NUM_SHARDS).expect("v10 固定 32 个分片")).map(Self)
    }
}

impl TryFrom<u16> for ShardId {
    type Error = TypeError;

    fn try_from(value: u16) -> Result<Self, TypeError> {
        if usize::from(value) < NUM_SHARDS {
            Ok(Self(value))
        } else {
            type_error::InvalidShardId2 { value }.fail()
        }
    }
}

impl From<ShardId> for usize {
    fn from(id: ShardId) -> Self {
        Self::from(id.get())
    }
}

impl fmt::Display for ShardId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub fn calculate_shard_id(hash: &StoreHash) -> ShardId {
    ShardId(u16::from(
        nix_base32_val(hash.as_bytes()[0]).expect("已解析的 StoreHash"),
    ))
}

pub fn calculate_shard_id_from_str(s: &str) -> Result<ShardId, TypeError> {
    if let [first] = s.as_bytes() {
        Ok(ShardId(u16::from(nix_base32_val(*first).attach()?)))
    } else {
        Ok(calculate_shard_id(&StoreHash::parse(s).attach()?))
    }
}

pub fn shard_id_to_prefix(shard_id: ShardId) -> String {
    char::from(shard_id_to_prefix_bytes(shard_id)[0]).to_string()
}

pub fn shard_id_to_prefix_bytes(shard_id: ShardId) -> [u8; 1] {
    [NIX_BASE32_ALPHABET[usize::from(shard_id)]]
}

/// 将 IndexEntry 集合按 32 个分片进行分组分桶
pub fn partition_entries_by_shard(
    entries: HashMap<StoreHash, IndexEntry>,
) -> HashMap<ShardId, HashMap<StoreHash, IndexEntry>> {
    let mut partitioned: HashMap<ShardId, HashMap<StoreHash, IndexEntry>> = HashMap::new();
    for (hash, entry) in entries {
        let shard_id = calculate_shard_id(&hash);
        partitioned.entry(shard_id).or_default().insert(hash, entry);
    }
    partitioned
}

/// 将 StoreHash 列表按 32 个分片进行分组
pub fn partition_hashes_by_shard(hashes: &[StoreHash]) -> HashMap<ShardId, Vec<StoreHash>> {
    let mut partitioned: HashMap<ShardId, Vec<StoreHash>> = HashMap::new();
    for hash in hashes {
        let shard_id = calculate_shard_id(hash);
        partitioned.entry(shard_id).or_default().push(hash.clone());
    }
    partitioned
}

/// 计算单个分片内部所有条目的 v10 分层 Merkle 散列值。
///
/// 条目按 StoreHash 的 canonical 字典序排序。每个条目先生成叶子，之后
/// 使用带层级和基数标记的二叉树归并；最终再将 shard 身份包进 shard root。
pub fn compute_shard_merkle_hash(payload: &ShardDataPayload) -> Result<ShardMerkleHash, CoreError> {
    let shard_id = payload.shard_id;
    let mut entries: Vec<_> = payload.entries.values().collect();
    entries.sort_unstable_by_key(|entry| entry.store_hash());
    let leaves = entries
        .iter()
        .map(|e| entry_leaf_hash(e))
        .collect::<Vec<_>>();
    let subtree_root = layered_root(&leaves, SHARD_NODE_DOMAIN);
    let root = hash_with_encoder(SHARD_ROOT_DOMAIN, |encoder| {
        encoder.u16(shard_id.get());
        encoder.bytes(&shard_id_to_prefix_bytes(shard_id));
        encoder.u64(widen(entries.len()));
        encoder.digest(subtree_root);
    });
    format_digest(root).parse().context(core_error::Type2)
}

fn entry_leaf_hash(entry: &IndexEntry) -> DigestBytes {
    let nar_digest = entry.nar_digest.bytes_sha256();
    hash_with_encoder(ENTRY_LEAF_DOMAIN, |encoder| {
        encoder.bytes(entry.store_hash().as_bytes());
        encoder.string(entry.name());
        encoder.option_string(entry.system().map(|system| system.as_str()));

        encoder.string(&entry.narinfo_meta.store_path);
        encoder.string(&entry.narinfo_meta.nar_basename);
        encoder.option_string(entry.narinfo_meta.compression.as_deref());
        encoder.option_string(entry.narinfo_meta.file_hash.as_deref());
        encoder.option_u64(entry.narinfo_meta.file_size.map(|size| size.get()));
        encoder.string(&entry.narinfo_meta.nar_hash);
        encoder.string_vec(&entry.narinfo_meta.references);
        encoder.option_string(entry.narinfo_meta.deriver.as_deref());
        encoder.string_vec(&entry.narinfo_meta.signatures);
        encoder.option_string(entry.narinfo_meta.ca.as_deref());

        encoder.digest(nar_digest);
        if let Some(manifest) = &entry.manifest {
            encoder.string(manifest.digest.as_str());
            encoder.string(&manifest.binding);
        }
        encoder.u64(entry.nar_size.get());
        encoder.string(&entry.added);
        match entry.origin() {
            Some(origin) => {
                encoder.u8(1);
                encoder.option_u64(Some(origin.run_id.get()));
                encoder.option_u64(Some(origin.run_attempt.get()));
                encoder.option_string(Some(origin.runner_id.as_str()));
                encoder.option_string(Some(origin.job_id.as_str()));
            }
            None => encoder.u8(0),
        }
    })
}

/// 计算 32 个分片的 v10 全局 Merkle Root Hash。
///
/// 输入必须恰好包含 ID 为 `0..31` 的唯一描述符集合；输入顺序不参与结果。
pub fn compute_merkle_root(shards: &[ShardDescriptor]) -> Result<String, CoreError> {
    let ordered = index_shard_descriptors(shards).attach()?;
    let leaves = ordered
        .into_iter()
        .map(descriptor_leaf_hash)
        .collect::<Result<Vec<_>, _>>()
        .attach()?;
    let descriptor_tree_root = layered_root(&leaves, ROOT_NODE_DOMAIN);
    let root = hash_with_encoder(ROOT_ROOT_DOMAIN, |encoder| {
        encoder.u64(widen(NUM_SHARDS));
        encoder.digest(descriptor_tree_root);
    });
    Ok(format_digest(root))
}

fn descriptor_leaf_hash(descriptor: &ShardDescriptor) -> Result<DigestBytes, CoreError> {
    let blob = descriptor.blob.as_ref();
    let blob_digest = blob.map(|b| b.digest.bytes_sha256());
    let merkle_hash = descriptor.merkle_hash.bytes_sha256();
    Ok(hash_with_encoder(DESCRIPTOR_LEAF_DOMAIN, |encoder| {
        encoder.u16(descriptor.shard_id.get());
        encoder.bytes(&shard_id_to_prefix_bytes(descriptor.shard_id));
        encoder.option_digest(blob_digest);
        encoder.u64(blob.map_or(0, |b| b.compressed_size.get()));
        encoder.u64(blob.map_or(0, |b| b.uncompressed_size.get()));
        encoder.u64(widen(descriptor.entry_count()));
        encoder.digest(merkle_hash);
    }))
}

fn index_shard_descriptors(shards: &[ShardDescriptor]) -> Result<Vec<&ShardDescriptor>, CoreError> {
    if shards.len() != NUM_SHARDS {
        return Err(shard_error::Count2 {
            expected: NUM_SHARDS,
            actual: shards.len(),
        }
        .build()
        .context(core_error::InvalidShardSet2));
    }

    let mut ordered: Vec<Option<&ShardDescriptor>> = vec![None; NUM_SHARDS];
    for descriptor in shards {
        let slot = &mut ordered[usize::from(descriptor.shard_id)];
        if slot.is_some() {
            return Err(shard_error::Duplicate2 {
                id: descriptor.shard_id,
            }
            .build()
            .context(core_error::InvalidShardSet2));
        }
        *slot = Some(descriptor);
    }

    ShardId::all()
        .zip(ordered)
        .map(|(id, descriptor)| {
            descriptor.ok_or(
                shard_error::Missing2 { id }
                    .build()
                    .context(core_error::InvalidShardSet2),
            )
        })
        .collect()
}

/// 比对两组完整的 ShardDescriptor 清单，精准返回发生变更的分片 ID 列表。
pub fn diff_shard_descriptors(
    old_shards: &[ShardDescriptor],
    new_shards: &[ShardDescriptor],
) -> Result<Vec<ShardId>, CoreError> {
    let old = index_shard_descriptors(old_shards).attach()?;
    let new = index_shard_descriptors(new_shards).attach()?;

    Ok(old
        .into_iter()
        .zip(new)
        .filter_map(|(old, new)| (old != new).then_some(new.shard_id))
        .collect())
}

fn layered_root(leaves: &[DigestBytes], node_domain: &str) -> DigestBytes {
    if leaves.is_empty() {
        return hash_with_encoder(EMPTY_SUBTREE_DOMAIN, |encoder| {
            encoder.u64(0);
            encoder.u8(0);
        });
    }
    if leaves.len() == 1 {
        return leaves[0];
    }

    let mut level = leaves.to_vec();
    // 每层至少折半，层数最多为 usize 的位数。
    for level_number in 1..=u64::from(usize::BITS) {
        if level.len() == 1 {
            break;
        }
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            let (arity, left, right) = match pair {
                [left, right] => (2_u8, *left, Some(*right)),
                [left] => (1_u8, *left, None),
                _ => unreachable!("chunks(2) never produces an empty pair"),
            };
            next.push(hash_with_encoder(node_domain, |encoder| {
                encoder.u64(level_number);
                encoder.u8(arity);
                encoder.digest(left);
                if let Some(right) = right {
                    encoder.digest(right);
                }
            }));
        }
        level = next;
    }
    level[0]
}

fn hash_with_encoder(domain: &str, encode: impl FnOnce(&mut CanonicalEncoder)) -> DigestBytes {
    let mut encoder = CanonicalEncoder::default();
    encoder.string(domain);
    encode(&mut encoder);
    Sha256::digest(encoder.finish()).into()
}

fn format_digest(digest: DigestBytes) -> String {
    let mut output = String::with_capacity(71);
    output.push_str("sha256:");
    for byte in digest {
        write!(&mut output, "{byte:02x}").expect("写入 String 不会失败");
    }
    output
}

#[derive(Default)]
struct CanonicalEncoder {
    bytes: Vec<u8>,
}

impl CanonicalEncoder {
    fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn raw(&mut self, value: &[u8]) {
        self.bytes.extend_from_slice(value);
    }

    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.raw(&value.to_be_bytes());
    }

    #[cfg(test)]
    fn u32(&mut self, value: u32) {
        self.raw(&value.to_be_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.raw(&value.to_be_bytes());
    }

    #[cfg(test)]
    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn bytes(&mut self, value: &[u8]) {
        self.u64(widen(value.len()));
        self.raw(value);
    }

    fn string(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    fn digest(&mut self, value: DigestBytes) {
        self.raw(&value);
    }

    fn option_digest(&mut self, value: Option<DigestBytes>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.digest(value);
            }
            None => self.u8(0),
        }
    }

    fn option_string(&mut self, value: Option<&str>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.string(value);
            }
            None => self.u8(0),
        }
    }

    fn option_u64(&mut self, value: Option<u64>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.u64(value);
            }
            None => self.u8(0),
        }
    }

    fn string_vec(&mut self, values: &[impl AsRef<str>]) {
        self.u64(widen(values.len()));
        for value in values {
            self.string(value.as_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::to_string;

    use super::{
        CanonicalEncoder, ENTRY_LEAF_DOMAIN, NUM_SHARDS, descriptor_leaf_hash, format_digest,
        layered_root,
    };
    use crate::{
        CacheIndexRoot, Compression, IndexEntry, IndexEntryFields, NarDigest, NarInfoFields,
        NarInfoMeta, RunAttempt, ShardBlobDigest, ShardDataPayload, ShardDescriptor, ShardId,
        StoreHash, SystemArch, compute_merkle_root, diff_shard_descriptors,
        fixtures::{fields, origin},
        json::from_str,
    };

    #[test]
    fn canonical_encoder_distinguishes_length_boundaries() {
        let mut first = CanonicalEncoder::default();
        first.string("a");
        first.string("bc");

        let mut second = CanonicalEncoder::default();
        second.string("ab");
        second.string("c");

        assert_ne!(first.finish(), second.finish());

        let mut fixed = CanonicalEncoder::default();
        fixed.u16(0x0102);
        fixed.u32(0x03040506);
        fixed.u64(0x0708090a0b0c0d0e);
        fixed.bool(false);
        fixed.bool(true);
        assert_eq!(
            fixed.finish(),
            vec![
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
                0x00, 0x01,
            ]
        );

        let mut boundary = CanonicalEncoder::default();
        boundary.string(":,;\0雪");
        boundary.string("tail");
        let mut split = CanonicalEncoder::default();
        split.string(":,;");
        split.string("\0雪tail");
        assert_ne!(boundary.finish(), split.finish());
    }

    #[test]
    fn layered_tree_uses_unary_nodes_for_odd_levels() {
        let leaves = [[1_u8; 32], [2_u8; 32], [3_u8; 32]];
        let domain = "nixcache/merkle/v9/test-node";
        let root = layered_root(&leaves, domain);
        let reordered = [leaves[0], leaves[2], leaves[1]];

        assert_eq!(
            format_digest(layered_root(&[], domain)),
            "sha256:d7f1bcdbac43c9e188fba0b3ac24ff8db53c7da83c25a2e05db250cb7cd3d044"
        );
        assert_eq!(
            format_digest(layered_root(&leaves[..1], domain)),
            "sha256:0101010101010101010101010101010101010101010101010101010101010101"
        );
        assert_eq!(
            format_digest(layered_root(&leaves[..2], domain)),
            "sha256:539215756c3692e7db3f8793ffbb9ba1b2cd64cc5b922dc57605c575e38bc655"
        );
        assert_eq!(
            format_digest(root),
            "sha256:c25e57ca1d5694da080cba45fbf7bb9fb794c9673750f62479c90f6f11858422"
        );

        assert_ne!(root, layered_root(&reordered, domain));
        assert_ne!(root, layered_root(&[], ENTRY_LEAF_DOMAIN));
    }

    fn test_entry(hash: &StoreHash) -> IndexEntry {
        IndexEntry::try_from(fields(hash, "pkg")).unwrap()
    }

    fn test_hash() -> StoreHash {
        StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").expect("test hash must be valid")
    }

    #[test]
    fn entry_leaf_covers_every_persistent_field() {
        let hash = test_hash();
        let shard_id = hash.shard_id();
        let base = test_entry(&hash);
        let base_hash =
            ShardDataPayload::with_entries(shard_id, HashMap::from([(hash.clone(), base.clone())]))
                .unwrap()
                .compute_merkle_hash()
                .expect("base entry must hash");

        let root_for = |input: IndexEntryFields| {
            let entry = IndexEntry::try_from(input).unwrap();
            ShardDataPayload::with_entries(shard_id, HashMap::from([(hash.clone(), entry)]))
                .unwrap()
                .compute_merkle_hash()
                .unwrap()
        };
        let changed = |edit: &dyn Fn(&mut IndexEntryFields)| {
            let mut input = fields(&hash, "pkg");
            edit(&mut input);
            assert_ne!(base_hash, root_for(input));
        };
        let changed_meta = |edit: &dyn Fn(&mut NarInfoFields)| {
            changed(&|input| {
                let mut meta = (*input.narinfo_meta).clone();
                edit(&mut meta);
                input.narinfo_meta = NarInfoMeta::from(meta);
            });
        };
        assert_ne!(base_hash, root_for(fields(&hash, "other")));
        changed(&|entry| entry.system = Some(SystemArch::Aarch64Linux));
        changed_meta(&|meta| meta.nar_basename = "other.nar.xz".parse().unwrap());
        changed_meta(&|meta| meta.compression = Some(Compression::Xz));
        changed_meta(&|meta| meta.file_hash = Some(format!("sha256:{:064x}", 1).parse().unwrap()));
        changed_meta(&|meta| meta.file_size = Some(1.try_into().unwrap()));
        changed_meta(&|meta| meta.nar_hash = format!("sha256:{:064x}", 1).parse().unwrap());
        changed_meta(&|meta| meta.references.push(format!("{hash}-dep").parse().unwrap()));
        changed_meta(&|meta| meta.deriver = Some(format!("{hash}-build.drv").parse().unwrap()));
        changed_meta(&|meta| {
            meta.signatures.push("cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".parse().unwrap())
        });
        changed_meta(&|meta| {
            meta.ca = Some(
                "fixed:sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .parse()
                    .unwrap(),
            )
        });
        changed(&|entry| entry.nar_digest = NarDigest::new_sha256(&format!("{:064x}", 1)).unwrap());
        changed(&|entry| entry.nar_size = 101.try_into().unwrap());
        changed(&|entry| entry.added = "2026-08-30T00:00:00Z".parse().unwrap());

        // 同一轮重试可能只改变来源的尝试号或 Runner 身份。分片也必须相应重写。
        let with_origin = |source| {
            let mut input = fields(&hash, "pkg");
            input.origin = Some(source);
            root_for(input)
        };
        let initial = origin(1, "job-a");
        let root = with_origin(initial.clone());
        // 按 v10 大端长度前缀及完整来源的存在位独立编码得到的固定分片摘要。
        assert_eq!(
            root,
            "sha256:b7bb8ab2c8870accef9e86605ff2999d22bae87c05680974387e02d8ded0fe0d"
        );
        assert_ne!(root, base_hash);
        assert_ne!(root, with_origin(origin(2, "job-a")));
        assert_ne!(root, with_origin(origin(1, "job-b")));
        let mut retried = initial.clone();
        retried.run_attempt = RunAttempt::try_from(2).unwrap();
        assert_ne!(root, with_origin(retried));
        let mut other_runner = initial;
        other_runner.runner_id = "runner-b".parse().unwrap();
        assert_ne!(root, with_origin(other_runner));

        let other_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsa").unwrap();
        let other_entry = test_entry(&other_hash);
        let two_entries = HashMap::from([(hash.clone(), base), (other_hash.clone(), other_entry)]);
        let mut reversed = HashMap::new();
        reversed.insert(other_hash.clone(), test_entry(&other_hash));
        reversed.insert(hash.clone(), test_entry(&hash));
        assert_eq!(
            ShardDataPayload::with_entries(shard_id, two_entries)
                .unwrap()
                .compute_merkle_hash()
                .unwrap(),
            ShardDataPayload::with_entries(shard_id, reversed)
                .unwrap()
                .compute_merkle_hash()
                .unwrap()
        );
    }

    #[test]
    fn empty_shards_are_identity_bound_and_old_hashes_are_rejected() {
        let empty_zero = ShardDataPayload::new(0.try_into().unwrap())
            .unwrap()
            .compute_merkle_hash()
            .unwrap();
        let empty_one = ShardDataPayload::new(1.try_into().unwrap())
            .unwrap()
            .compute_merkle_hash()
            .unwrap();
        assert_ne!(empty_zero, empty_one);
        assert_ne!(
            empty_zero,
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let hash = test_hash();
        let entries = HashMap::from([(hash.clone(), test_entry(&hash))]);
        assert!(ShardDataPayload::with_entries(0.try_into().unwrap(), entries).is_err());
        assert!(ShardId::try_from(u16::try_from(NUM_SHARDS).expect("v10 固定 32 个分片")).is_err());
        assert!(ShardId::try_from(u16::MAX).is_err());
        assert!(from_str::<ShardId>("32").is_err());
        assert!(super::calculate_shard_id_from_str(" s").is_err());
        assert!(super::calculate_shard_id_from_str("s!").is_err());
    }

    #[test]
    fn root_is_order_independent_but_requires_a_complete_set() {
        let root = CacheIndexRoot::new("owner/repo", "ghcr.io").unwrap();
        let expected = compute_merkle_root(&root.shards).unwrap();
        let mut reversed = root.shards.clone();
        reversed.reverse();
        assert_eq!(expected, compute_merkle_root(&reversed).unwrap());

        assert!(compute_merkle_root(&reversed[..NUM_SHARDS.checked_sub(1).unwrap()]).is_err());
        let mut duplicate = reversed;
        duplicate[0] = duplicate[1].clone();
        assert!(compute_merkle_root(&duplicate).is_err());

        let raw = to_string(&root.shards[0]).unwrap();
        for invalid in [
            raw.replace(r#""prefix":"0""#, r#""prefix":"01""#),
            raw.replace(root.shards[0].merkle_hash.as_str(), "sha256:bad"),
        ] {
            assert!(from_str::<ShardDescriptor>(&invalid).is_err());
        }
    }

    fn descriptor(id: u16) -> ShardDescriptor {
        ShardDescriptor::new(
            id.try_into().unwrap(),
            format!("sha256:{:064x}", 10).parse().unwrap(),
            1,
            1,
            1,
            format!("sha256:{:064x}", 11).parse().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn descriptor_hash_covers_all_descriptor_fields() {
        let base =
            descriptor_leaf_hash(&ShardDescriptor::empty(0.try_into().unwrap()).unwrap()).unwrap();
        assert_ne!(base, descriptor_leaf_hash(&descriptor(0)).unwrap());
        assert_ne!(
            base,
            descriptor_leaf_hash(&ShardDescriptor::empty(1.try_into().unwrap()).unwrap()).unwrap()
        );
        assert!(format_digest(base).starts_with("sha256:"));
        assert!(ShardBlobDigest::parse("sha256:bad").is_err());
    }

    #[test]
    fn replacement_is_atomic_when_the_total_overflows() {
        let mut root = CacheIndexRoot::new("owner/repo", "ghcr.io").unwrap();
        root.set_publication(
            root.generated.clone(),
            "cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
        );
        let first = descriptor(0);
        let large = ShardDescriptor::new(
            first.shard_id,
            first.blob.as_ref().unwrap().digest.clone(),
            1,
            1,
            usize::MAX,
            first.merkle_hash.clone(),
        )
        .unwrap();
        root.replace_shard(large).unwrap();
        let before = root.clone();
        assert!(root.replace_shard(descriptor(1)).is_err());
        assert_eq!(before, root);
        assert_eq!(root.total_entries(), usize::MAX);
        let mut unordered = root.shards.clone();
        unordered.reverse();
        let raw = to_string(&root).unwrap().replace(
            &to_string(&root.shards).unwrap(),
            &to_string(&unordered).unwrap(),
        );
        assert!(from_str::<CacheIndexRoot>(&raw).is_err());
    }

    #[test]
    fn diff_compares_full_descriptors_by_id() {
        let mut root = CacheIndexRoot::new("owner/repo", "ghcr.io").unwrap();
        assert!(root.replace_shard(descriptor(7)).is_err());
        root.set_publication(
            root.generated.clone(),
            "cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
        );
        let before = root.shards.clone();
        root.replace_shard(descriptor(7)).unwrap();
        assert_eq!(
            diff_shard_descriptors(&before, &root.shards).unwrap(),
            vec![ShardId::try_from(7).unwrap()]
        );
        assert_eq!(compute_merkle_root(&root.shards).unwrap(), root.merkle_root);
        let raw = to_string(&root).unwrap();
        for bad in [
            raw.replace(root.generated.as_str(), "bad"),
            raw.replace(root.public_key.as_deref().unwrap(), "key"),
            raw.replace(root.public_key.as_deref().unwrap(), ""),
        ] {
            assert!(from_str::<CacheIndexRoot>(&bad).is_err());
        }
    }
}
