// 只从调用方配置读取信任根。回执中的公钥、索引中的公钥都不能自行授信。
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    BuildReceipt, IndexEntry, NIX_BASE32_ALPHABET, StoreHash, SystemArch, validate_store_path,
};
use nixcache_ghcr::{OciClient, OciTransport};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::from_slice;
use tokio::fs;

use crate::{
    BuilderError,
    env::Env,
    nix::{CaptureMode, ClosureEngine, NixCli, filter::NixPathInfoItem},
    promote::collect_receipt_files,
    retention::invalid,
    snapshot::Snapshot,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Submission {
    #[serde(flatten)]
    pub receipt: BuildReceipt,
    pub capture: Capture,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct Capture {
    /// 仅由 --build-json 产生，发布时据此检查捕获范围和保留根。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_json_mode: Option<CaptureMode>,
    pub input: Option<String>,
    pub attempt: Option<u64>,
    pub probe: Option<String>,
    pub paths: Vec<NixPathInfoItem>,
    pub roots: Vec<String>,
    pub runtime: Vec<String>,
}

pub(crate) fn attempt() -> Result<Option<u64>, BuilderError> {
    Env::get("GITHUB_RUN_ATTEMPT")
        .map(|s| s.parse().map_err(|_| invalid("invalid attempt")))
        .transpose()
}

pub(crate) async fn trust(secret: Option<&str>) -> Result<String, BuilderError> {
    let configured = Env::get("NIXCACHE_PUBLIC_KEY");
    let own = NixCli.get_own_public_key(secret).await;
    if secret.is_some() && (own.is_none() || (configured.is_some() && configured != own)) {
        return Err(invalid("signing key does not match trusted public key"));
    }
    match (configured.or(own), Env::get("NIXCACHE_UNSIGNED").as_deref()) {
        (Some(key), None | Some("false")) => {
            let (_, encoded) = key
                .split_once(':')
                .filter(|(name, _)| !name.is_empty())
                .ok_or_else(|| invalid("invalid public key"))?;
            if STANDARD.decode(encoded)?.len() != 32 {
                return Err(invalid("invalid Ed25519 key length"));
            }
            Ok(key)
        }
        _ => Err(invalid(
            "a trusted NIXCACHE_PUBLIC_KEY or signing key is required",
        )),
    }
}

// Nix 的指纹始终使用小端位序的 nix32。SHA-256 为 256 位，最高一组只占一位。
fn nix32(hash: &str) -> Result<String, BuilderError> {
    let bad = || invalid("invalid SHA256 in captured metadata");
    let bytes = if let Some(sri) = hash.strip_prefix("sha256-") {
        STANDARD.decode(sri)?
    } else {
        let text = hash.strip_prefix("sha256:").ok_or_else(bad)?;
        if text.len() == 52
            && text.as_bytes()[0] <= b'1'
            && text.bytes().all(|c| NIX_BASE32_ALPHABET.contains(&c))
        {
            return Ok(text.to_string());
        }
        if text.len() != 64 || !text.is_ascii() {
            return Err(bad());
        }
        (0..64)
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| bad()))
            .collect::<Result<Vec<_>, _>>()?
    };
    if bytes.len() != 32 {
        return Err(bad());
    }
    Ok((0..52)
        .rev()
        .map(|n| {
            let bit = n * 5;
            let word =
                u16::from_le_bytes([bytes[bit / 8], bytes.get(bit / 8 + 1).copied().unwrap_or(0)]);
            NIX_BASE32_ALPHABET[usize::from((word >> (bit % 8)) & 31)] as char
        })
        .collect())
}

pub(crate) fn fingerprint(
    path: &str,
    hash: &str,
    size: u64,
    refs: &[String],
) -> Result<String, BuilderError> {
    let mut refs = refs
        .iter()
        .map(|s| {
            if s.starts_with("/nix/store/") {
                s.clone()
            } else {
                format!("/nix/store/{s}")
            }
        })
        .collect::<Vec<_>>();
    refs.sort_unstable();
    if size == 0
        || validate_store_path(path).is_err()
        || refs.iter().any(|s| validate_store_path(s).is_err())
    {
        return Err(invalid("invalid path, references or raw NAR size"));
    }
    Ok(format!(
        "1;{path};sha256:{};{size};{}",
        nix32(hash)?,
        refs.join(",")
    ))
}

pub(crate) fn content(item: &NixPathInfoItem) -> Result<String, BuilderError> {
    fingerprint(&item.path, &item.nar_hash, item.nar_size, &item.references)
}

// Nix 手册 trusted-public-keys 的默认公钥。信任根不能由外部缓存或回执提供。
// https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys
pub(crate) const OFFICIAL_KEY: &str =
    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

fn verify_signature<'a>(
    key: &str,
    message: &str,
    sigs: &'a [String],
) -> Result<&'a str, BuilderError> {
    let (name, encoded) = key.split_once(':').ok_or_else(|| invalid("invalid key"))?;
    let pk = UnparsedPublicKey::new(&ED25519, STANDARD.decode(encoded)?);
    sigs.iter()
        .find(|sig| {
            sig.split_once(':').is_some_and(|(prefix, s)| {
                prefix == name
                    && STANDARD
                        .decode(s)
                        .is_ok_and(|sig| pk.verify(message.as_bytes(), &sig).is_ok())
            })
        })
        .map(String::as_str)
        .ok_or_else(|| invalid("invalid Nix signature for raw NAR and references"))
}

pub(crate) fn official_signature<'a>(message: &str, sigs: &'a [String]) -> Option<&'a str> {
    verify_signature(OFFICIAL_KEY, message, sigs).ok()
}

pub(crate) fn verify_private(item: &NixPathInfoItem, key: &str) -> Result<(), BuilderError> {
    verify_signature(key, &content(item)?, &item.signatures)?;
    Ok(())
}

pub(crate) fn check_entry(
    entry: &IndexEntry,
    expected: &str,
    key: &str,
    system: SystemArch,
) -> Result<(), BuilderError> {
    let m = &entry.narinfo_meta;
    if fingerprint(&m.store_path, &m.nar_hash, entry.nar_size, &m.references)? != expected {
        return Err(invalid(&format!(
            "content conflict for {system} {}",
            m.store_path
        )));
    }
    let hash = validate_store_path(&m.store_path)?;
    if m.nar_basename != format!("{hash}.nar.zst")
        || m.compression.as_deref() != Some("zstd")
        || m.file_size.unwrap_or(0) == 0
        || m.file_hash.as_deref() != Some(entry.nar_digest.as_str())
    {
        return Err(invalid(
            "compressed file metadata disagrees with OCI descriptor",
        ));
    }
    verify_signature(key, expected, &m.signatures)?;
    Ok(())
}

impl Submission {
    pub fn validate(&self, key: &str) -> Result<(), BuilderError> {
        let r = &self.receipt;
        let c = &self.capture;
        r.validate_structure()?;
        let observed = r
            .observed_paths
            .as_deref()
            .ok_or_else(|| invalid("missing observed paths"))?;
        let seen = observed.iter().collect::<HashSet<_>>();
        if r.upload_complete != Some(true)
            || r.stats.uploaded_blobs != r.new_entries.len()
            || r.stats.built_paths != r.new_entries.len()
            || r.stats.discovered_outputs != c.paths.len()
            || seen.len() != observed.len()
            || r.new_entries.keys().any(|h| !seen.contains(h))
        {
            return Err(invalid(
                "incomplete upload or inconsistent receipt statistics",
            ));
        }
        if r.public_key.as_deref() != Some(key)
            || Env::get("NIXCACHE_INPUT_ID").is_some_and(|s| Some(&s) != c.input.as_ref())
        {
            return Err(invalid(
                "untrusted public key or changed build input; rerun all jobs",
            ));
        }
        let mut candidates = HashSet::new();
        let mut substituted = 0;
        for item in &c.paths {
            let hash =
                validate_store_path(&item.path).map_err(|_| invalid("invalid captured path"))?;
            let message = content(item)?;
            if !seen.contains(&hash) {
                if official_signature(&message, &item.signatures).is_some() {
                    substituted += 1
                } else {
                    return Err(invalid("private path missing from observed paths"));
                }
            }
            if let Some(entry) = r.new_entries.get(&hash) {
                if entry.system != Some(r.system) {
                    return Err(invalid("unexpected source platform"));
                }
                check_entry(entry, &message, key, r.system)?;
            }
            if !candidates.insert(hash) {
                return Err(invalid("duplicate captured hash"));
            }
        }
        if substituted != r.stats.substituted_paths
            || observed.iter().any(|h| !candidates.contains(h))
        {
            return Err(invalid("observations disagree with capture"));
        }
        c.validate_probe()?;
        if let Some(probe) = &c.probe
            && !r
                .new_entries
                .values()
                .any(|e| &e.narinfo_meta.store_path == probe)
        {
            return Err(invalid("probe must be newly uploaded"));
        }
        c.validate_closure(&r.active_gc_roots)
    }
}

impl Capture {
    pub(crate) fn validate_probe(&self) -> Result<(), BuilderError> {
        if let Some(probe) = &self.probe
            && (self.roots.contains(probe)
                || self.runtime.contains(probe)
                || !self
                    .paths
                    .iter()
                    .any(|item| &item.path == probe && item.references.is_empty()))
        {
            return Err(invalid("probe must be independent and have no references"));
        }
        Ok(())
    }

    fn validate_closure(&self, gc_roots: &[StoreHash]) -> Result<(), BuilderError> {
        if self.roots.is_empty() {
            return Err(invalid("invalid capture scope or missing roots"));
        }
        let paths = self
            .paths
            .iter()
            .map(|i| (&i.path, i))
            .collect::<HashMap<_, _>>();
        let mut reachable = HashSet::new();
        let mut pending = self.roots.iter().collect::<Vec<_>>();
        let roots_only = self.build_json_mode == Some(CaptureMode::RootsOnly);
        // 运行时闭包从输出重新遍历。构建工具和独立探针不属于下载验收范围。
        while let Some(path) = pending.pop() {
            if reachable.insert(path) {
                let item = paths
                    .get(path)
                    .ok_or_else(|| invalid("missing runtime dependency"))?;
                if !roots_only {
                    pending.extend(&item.references);
                }
            }
        }
        let runtime = self.runtime.iter().collect::<HashSet<_>>();
        let valid_runtime = if roots_only {
            runtime.is_empty()
        } else {
            runtime == reachable
        };
        if !valid_runtime || runtime.len() != self.runtime.len() {
            return Err(invalid("runtime closure incomplete"));
        }
        let expected = if self.build_json_mode == Some(CaptureMode::BuildClosure) {
            ClosureEngine::extract_gc_roots(paths.keys().copied())
        } else {
            reachable.extend(&self.probe);
            if reachable.len() != paths.len() || paths.keys().any(|path| !reachable.contains(path))
            {
                return Err(invalid("paths outside the selected capture scope"));
            }
            ClosureEngine::extract_gc_roots(self.roots.iter().chain(&self.probe))
        };
        if gc_roots != expected {
            return Err(invalid("capture roots incomplete"));
        }
        Ok(())
    }
}

fn check_content(
    incoming: &mut HashMap<StoreHash, String>,
    hash: &StoreHash,
    message: &str,
) -> Result<(), BuilderError> {
    if incoming
        .entry(hash.clone())
        .or_insert_with(|| message.to_owned())
        != message
    {
        return Err(invalid("conflicting receipts for the same store hash"));
    }
    Ok(())
}

pub(crate) async fn read_all<T: OciTransport + Clone>(
    paths: &[PathBuf],
    oci: &OciClient<T>,
    snapshot: &Snapshot,
) -> Result<Vec<BuildReceipt>, BuilderError> {
    let mut receipts = Vec::new();
    let mut systems = Vec::new();
    let mut incoming = HashMap::new();
    let mut probes = HashSet::new();
    let mut blobs = HashMap::new();
    let current = attempt()?;
    let expected = Env::get("NIXCACHE_EXPECT_SYSTEMS");
    if expected.is_some() && Env::get("NIXCACHE_INPUT_ID").is_none() {
        return Err(invalid(
            "NIXCACHE_EXPECT_SYSTEMS requires NIXCACHE_INPUT_ID",
        ));
    }
    let key = trust(Env::get("NIXCACHE_SIGNING_KEY_FILE").as_deref()).await?;
    for path in collect_receipt_files(paths).await? {
        let submission: Submission = from_slice(&fs::read(path).await?).map_err(|err| {
            invalid(&format!(
                "incomplete or obsolete receipt; rerun all jobs: {err}"
            ))
        })?;
        if submission.receipt.upload_complete != Some(true) {
            return Err(invalid("incomplete upload"));
        }
        submission.validate(&key)?;
        let Submission {
            receipt: r,
            capture: c,
        } = submission;
        systems.push(r.system.to_string());
        if !r.repo.eq_ignore_ascii_case(oci.repo())
            || (!snapshot.root.public_key.is_empty() && snapshot.root.public_key != key)
        {
            return Err(invalid("repository or baseline key mismatch"));
        }
        if expected.is_some()
            && (!matches!(
                c.build_json_mode,
                Some(CaptureMode::RuntimeClosure | CaptureMode::BuildClosure)
            ) || c.roots.is_empty()
                || c.probe
                    .as_ref()
                    .is_none_or(|probe| !probes.insert(probe.clone()))
                || c.attempt.is_none_or(|attempt| attempt == 0)
                || c.attempt > current
                || Env::get("GITHUB_RUN_ID").is_some_and(|id| {
                    r.origin
                        .as_ref()
                        .and_then(|o| o.run_id)
                        .map(|n| n.to_string())
                        != Some(id)
                }))
        {
            return Err(invalid(
                "missing build evidence or unrelated run; rerun all jobs",
            ));
        }
        let observed = r.observed_paths.iter().flatten().collect::<HashSet<_>>();
        for item in &c.paths {
            let hash =
                validate_store_path(&item.path).map_err(|_| invalid("invalid captured path"))?;
            let message = content(item)?;
            check_content(&mut incoming, &hash, &message)?;
            let old = snapshot.entries.get(&hash);
            if let Some(entry) = old {
                check_entry(entry, &message, &key, r.system)?;
            }
            if observed.contains(&hash) {
                let entry = r
                    .new_entries
                    .get(&hash)
                    .or(old)
                    .ok_or_else(|| invalid("reused entry missing; rerun all jobs"))?;
                if current != c.attempt {
                    blobs.insert(entry.nar_digest.clone(), entry.narinfo_meta.file_size);
                }
            }
        }
        receipts.push(r);
    }
    if receipts.is_empty() {
        return Err(invalid("missing receipts"));
    }
    if let Some(expected) = expected {
        let mut wanted = expected.split(',').collect::<Vec<_>>();
        wanted.sort_unstable();
        systems.sort_unstable();
        if systems != wanted || systems.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("unexpected set of platforms"));
        }
    }
    // 只有跨尝试复用回执才需要额外 HEAD，限制注册表并发。
    stream::iter(blobs)
        .map(|(digest, size)| async move {
            if oci.blobs().head_size(digest.as_str()).await? != size {
                return Err(invalid("expired upload; rerun all jobs"));
            }
            Ok::<_, BuilderError>(())
        })
        .buffer_unordered(8)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use nixcache_core::{BuildStats, NarInfo};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    #[test]
    fn global_content_is_independent_of_platform_and_reference_order() {
        let hash = StoreHash::parse("00000000000000000000000000000000").unwrap();
        let path = format!("/nix/store/{hash}-one");
        let digest = format!("sha256:{}", "0".repeat(52));
        let mut refs = vec![
            "11111111111111111111111111111111-a".to_string(),
            "22222222222222222222222222222222-b".to_string(),
        ];
        let mut seen = HashMap::new();
        check_content(
            &mut seen,
            &hash,
            &fingerprint(&path, &digest, 9, &refs).unwrap(),
        )
        .unwrap();
        refs.reverse();
        check_content(
            &mut seen,
            &hash,
            &fingerprint(&path, &digest, 9, &refs).unwrap(),
        )
        .unwrap();
        for changed in [
            fingerprint(&format!("{path}-other"), &digest, 9, &refs),
            fingerprint(&path, &format!("sha256:{}", "1".repeat(52)), 9, &refs),
            fingerprint(&path, &digest, 10, &refs),
            fingerprint(&path, &digest, 9, &[]),
        ] {
            assert!(check_content(&mut seen, &hash, &changed.unwrap()).is_err());
        }
    }

    #[test]
    fn recheck_official_evidence_offline() {
        // 来自触发本次排查的 Linux 构建，保留 cache.nixos.org 的真实签名供离线复验。
        let info = NarInfo::parse(include_str!("nix/bun.narinfo")).unwrap();
        let mut receipt = BuildReceipt::new(
            SystemArch::from("x86_64-linux"),
            "owner/repo".into(),
            "2026-12-15T20:09:00Z".into(),
            None,
            HashMap::new(),
            vec![],
            BuildStats {
                discovered_outputs: 1,
                substituted_paths: 1,
                built_paths: 0,
                uploaded_blobs: 0,
                total_bytes_uploaded: 0,
            },
            None,
        )
        .unwrap();
        receipt.observed_paths = Some(vec![]);
        receipt.upload_complete = Some(true);
        let mut submission = Submission {
            receipt,
            capture: Capture {
                input: Env::get("NIXCACHE_INPUT_ID"),
                paths: vec![NixPathInfoItem {
                    path: info.store_path.clone(),
                    nar_hash: info.nar_hash.clone(),
                    nar_size: info.nar_size,
                    references: info.references.clone(),
                    signatures: info.signatures.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        // 单个官方条目只声明根产物，以免测试依赖整个外部闭包。
        submission.capture.build_json_mode = Some(CaptureMode::RootsOnly);
        submission.capture.roots = vec![info.store_path.clone()];
        submission.receipt.active_gc_roots =
            ClosureEngine::extract_gc_roots(&submission.capture.roots);
        submission.receipt.public_key = Some(OFFICIAL_KEY.into());
        submission.validate(OFFICIAL_KEY).unwrap();
        submission.capture.paths[0].nar_size += 1;
        assert!(submission.validate(OFFICIAL_KEY).is_err());
        submission.capture.paths[0].nar_size = info.nar_size;
        submission.capture.paths[0].signatures = vec!["cache.nixos.org-1:forged".into()];
        assert!(submission.validate(OFFICIAL_KEY).is_err());
    }

    #[test]
    fn runtime_receipts_exclude_build_inputs_but_keep_an_independent_probe() {
        let root = "/nix/store/00000000000000000000000000000000-root".to_owned();
        let dep = "/nix/store/11111111111111111111111111111111-dep".to_owned();
        let probe = "/nix/store/22222222222222222222222222222222-probe".to_owned();
        let tool = "/nix/store/33333333333333333333333333333333-compiler".to_owned();
        let mut c = Capture {
            build_json_mode: Some(CaptureMode::RuntimeClosure),
            paths: [&root, &dep, &probe]
                .into_iter()
                .map(|path| NixPathInfoItem {
                    path: path.clone(),
                    ..Default::default()
                })
                .collect(),
            roots: vec![root.clone()],
            runtime: vec![root.clone(), dep.clone()],
            probe: Some(probe.clone()),
            ..Default::default()
        };
        c.paths[0].references.push(dep.clone());
        c.validate_probe().unwrap();
        c.probe = Some(dep.clone());
        assert!(c.validate_probe().is_err());
        c.probe = Some(probe.clone());
        c.paths[2].references.push(dep.clone());
        assert!(c.validate_probe().is_err());
        c.paths[2].references.clear();
        let roots = ClosureEngine::extract_gc_roots(&[root.clone(), probe.clone()]);
        c.validate_closure(&roots).unwrap();
        c.paths.push(NixPathInfoItem {
            path: tool.clone(),
            ..Default::default()
        });
        assert!(c.validate_closure(&roots).is_err());
        let all = ClosureEngine::extract_gc_roots(&[root, dep, probe, tool]);
        assert!(c.validate_closure(&all).is_err());
        c.build_json_mode = Some(CaptureMode::BuildClosure);
        assert!(c.validate_closure(&roots).is_err());
        c.validate_closure(&all).unwrap();
        c.runtime.pop();
        assert!(c.validate_closure(&all).is_err());
    }

    #[test]
    fn signatures_cover_raw_size_and_sorted_references() {
        let signer = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let key = format!("test:{}", STANDARD.encode(signer.public_key().as_ref()));
        let path = "/nix/store/00000000000000000000000000000000-probe";
        let hash = format!("sha256-{}", STANDARD.encode([0; 32]));
        let refs = vec![
            "22222222222222222222222222222222-b".to_owned(),
            "11111111111111111111111111111111-a".to_owned(),
        ];
        let message = fingerprint(path, &hash, 38448, &refs).unwrap();
        assert_eq!(
            message,
            format!(
                "1;{path};sha256:{};38448;/nix/store/{},/nix/store/{}",
                "0".repeat(52),
                refs[1],
                refs[0]
            )
        );
        let sig = format!(
            "test:{}",
            STANDARD.encode(signer.sign(message.as_bytes()).as_ref())
        );
        let sigs = [sig];
        verify_signature(&key, &message, &sigs).unwrap();
        assert!(
            verify_signature(
                &key,
                &fingerprint(path, &hash, 38457, &refs).unwrap(),
                &sigs
            )
            .is_err()
        );
        assert!(
            verify_signature(&key, &fingerprint(path, &hash, 38448, &[]).unwrap(), &sigs).is_err()
        );
        assert!(nix32("sha256-AAAA").is_err());
        assert_eq!(
            nix32(&hash).unwrap(),
            nix32(&format!("sha256:{}", "0".repeat(64))).unwrap()
        );
    }
}
