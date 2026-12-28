// 只从调用方配置读取信任根。回执中的公钥、索引中的公钥都不能自行授信。
use std::collections::{HashMap, HashSet};

use base64::{Engine, engine::general_purpose::STANDARD};
use nixcache_core::{
    BuildReceipt, IndexEntry, NarDigest, PathOutcome, StoreHash, SystemArch,
    metadata::verified_content,
    signature::{self, OFFICIAL_KEY},
    validate_store_path,
};
use serde::{Deserialize, Serialize};
use serde_json::from_str;

use crate::{
    BuilderError,
    env::Env,
    nix::{CaptureMode, ClosureEngine, NixCli, filter::NixPathInfoItem},
    retention::invalid,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Submission {
    #[serde(flatten)]
    pub receipt: BuildReceipt,
    pub capture: Capture,
}

/// 新清单即使共用已有正文也属于待发布产物。实际发送字节另由上传日志计量。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivateCandidate {
    pub entry: IndexEntry,
    pub manifest_digest: NarDigest,
    pub staged: bool,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct Capture {
    /// 仅由 --build-json 产生，发布时据此检查捕获范围和保留根。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_json_mode: Option<CaptureMode>,
    /// 构建失败时保留原目标及其预期输出。空运行时闭包只能用于已核实的部分发布。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<PartialBuild>,
    pub input: Option<String>,
    pub attempt: Option<u64>,
    pub probe: Option<String>,
    pub paths: Vec<NixPathInfoItem>,
    /// 包括复用路径的私有归档、签名和受控清单身份。
    #[serde(default)]
    pub private: HashMap<StoreHash, PrivateCandidate>,
    /// 按路径记录本次补传前的归档摘要。仅供诊断，不参与验收归档选择。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub restores: HashMap<StoreHash, NarDigest>,
    pub roots: Vec<String>,
    pub runtime: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PartialBuild {
    pub derivations: Vec<String>,
    pub outputs: Vec<String>,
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

pub(crate) fn nix32(hash: &str) -> Result<String, BuilderError> {
    signature::nix32(hash).ok_or_else(|| invalid("invalid SHA256 in captured metadata"))
}

pub(crate) fn fingerprint(
    path: &str,
    hash: &str,
    size: u64,
    refs: &[String],
) -> Result<String, BuilderError> {
    signature::fingerprint(path, hash, size, refs)
        .ok_or_else(|| invalid("invalid path, references or raw NAR size"))
}

pub(crate) fn content(item: &NixPathInfoItem) -> Result<String, BuilderError> {
    fingerprint(&item.path, &item.nar_hash, item.nar_size, &item.references)
}

pub(crate) fn verify_signature<'a>(
    key: &str,
    message: &str,
    sigs: &'a [String],
) -> Result<&'a str, BuilderError> {
    signature::verify_signature(key, message, sigs)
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
        if let Some(raw) = Env::get("NIXCACHE_RECEIPT_ATTEMPTS") {
            let expected: HashMap<String, u64> = from_str(&raw)?;
            let original = expected.get(r.system.as_str()).copied();
            if original.is_none_or(|n| n == 0) || original != c.attempt || original > attempt()? {
                return Err(invalid("receipt does not match the selected build attempt"));
            }
        }
        if r.outcomes.len() != c.paths.len() {
            return Err(invalid("capture outcome count mismatch"));
        }
        if r.public_key.as_deref() != Some(key)
            || Env::get("NIXCACHE_INPUT_ID").is_some_and(|s| Some(&s) != c.input.as_ref())
        {
            return Err(invalid(
                "untrusted public key or changed build input; rerun all jobs",
            ));
        }
        let mut candidates = HashSet::new();
        let mut private_count = 0;
        let all = c.paths.iter().map(|p| &p.path).collect::<HashSet<_>>();
        for item in &c.paths {
            let hash =
                validate_store_path(&item.path).map_err(|_| invalid("invalid captured path"))?;
            let message = content(item)?;
            if c.build_json_mode == Some(CaptureMode::BuildClosure)
                && item
                    .references
                    .iter()
                    .any(|path| !all.contains(path) || Some(path) == c.probe.as_ref())
            {
                return Err(invalid("捕获集合缺少依赖或引用了独立探针"));
            }
            if !matches!(r.outcomes.get(&hash), Some(PathOutcome::Official)) {
                private_count += 1;
                let stored = c
                    .private
                    .get(&hash)
                    .ok_or_else(|| invalid("缺少私有归档身份"))?;
                if verified_content(&stored.entry, key) != Some((hash.clone(), message.clone()))
                    || stored
                        .entry
                        .manifest
                        .as_ref()
                        .is_none_or(|proof| proof.digest != stored.manifest_digest)
                {
                    return Err(invalid("私有归档、签名或清单身份不符"));
                }
            }
            match r.outcomes.get(&hash) {
                Some(PathOutcome::Official) => {
                    official_signature(&message, &item.signatures)
                        .ok_or_else(|| invalid("missing official evidence"))?;
                }
                Some(PathOutcome::Uploaded(entry)) => {
                    if entry.system != Some(r.system)
                        || c.private
                            .get(&hash)
                            .is_none_or(|candidate| !candidate.staged || candidate.entry != **entry)
                    {
                        return Err(invalid("unexpected source platform"));
                    }
                    check_entry(entry, &message, key, r.system)?;
                }
                Some(PathOutcome::Reused) => (),
                None => return Err(invalid("missing capture outcome")),
            }
            if !candidates.insert(hash) {
                return Err(invalid("duplicate captured hash"));
            }
        }
        if c.private.len() != private_count
            || c.restores.keys().any(|hash| !c.private.contains_key(hash))
        {
            return Err(invalid("回执包含范围外的私有归档"));
        }
        c.validate_probe()?;
        if let Some(probe) = &c.probe
            && !c
                .private
                .get(&validate_store_path(probe)?)
                .is_some_and(|candidate| candidate.staged)
        {
            return Err(invalid("探针必须是本轮独立的私有候选"));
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
        let paths = self
            .paths
            .iter()
            .map(|i| (&i.path, i))
            .collect::<HashMap<_, _>>();
        if let Some(partial) = &self.partial {
            if self.build_json_mode != Some(CaptureMode::BuildClosure)
                || self.probe.is_none()
                || paths.len() < 2
                || partial.derivations.is_empty()
                || partial
                    .derivations
                    .iter()
                    .any(|p| !p.ends_with(".drv") || validate_store_path(p).is_err())
                || partial.outputs.is_empty()
                || partial
                    .outputs
                    .iter()
                    .any(|p| validate_store_path(p).is_err())
                || partial
                    .outputs
                    .iter()
                    .filter(|p| paths.contains_key(*p))
                    .ne(&self.roots)
            {
                return Err(invalid("invalid partial build evidence"));
            }
        } else if self.roots.is_empty() {
            return Err(invalid("invalid capture scope or missing roots"));
        }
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

pub(crate) fn check_content(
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

#[cfg(test)]
mod tests {
    use nixcache_core::NarInfo;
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
        let receipt = BuildReceipt::new(
            SystemArch::from("x86_64-linux"),
            "owner/repo".into(),
            "2026-12-15T20:09:00Z".into(),
            None,
            HashMap::from([(
                validate_store_path(&info.store_path).unwrap(),
                PathOutcome::Official,
            )]),
            vec![],
            None,
        )
        .unwrap();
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
    fn partial_capture_requires_a_build_graph_real_outputs_and_a_separate_probe() {
        let dep = "/nix/store/11111111111111111111111111111111-dep".to_owned();
        let probe = "/nix/store/22222222222222222222222222222222-probe".to_owned();
        let missing = "/nix/store/33333333333333333333333333333333-root".to_owned();
        let mut c = Capture {
            build_json_mode: Some(CaptureMode::BuildClosure),
            paths: [&dep, &probe]
                .into_iter()
                .map(|path| NixPathInfoItem {
                    path: path.clone(),
                    ..Default::default()
                })
                .collect(),
            probe: Some(probe.clone()),
            ..Default::default()
        };
        let all = ClosureEngine::extract_gc_roots(&[dep.clone(), probe.clone()]);
        assert!(c.validate_closure(&all).is_err());
        c.partial = Some(PartialBuild {
            derivations: vec![format!("{missing}.drv")],
            outputs: vec![missing],
        });
        c.validate_closure(&all).unwrap();
        c.runtime.push(dep.clone());
        assert!(c.validate_closure(&all).is_err());
        c.roots.push(dep.clone());
        assert!(c.validate_closure(&all).is_err());
        c.partial.as_mut().unwrap().outputs.push(dep.clone());
        c.validate_closure(&all).unwrap();
        c.build_json_mode = Some(CaptureMode::RuntimeClosure);
        assert!(c.validate_closure(&all).is_err());
        c.build_json_mode = Some(CaptureMode::BuildClosure);
        c.probe = None;
        assert!(c.validate_closure(&all).is_err());
        c.probe = Some(probe.clone());
        c.paths.remove(0);
        c.roots.clear();
        c.runtime.clear();
        assert!(
            c.validate_closure(&ClosureEngine::extract_gc_roots(&[probe]))
                .is_err()
        );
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
