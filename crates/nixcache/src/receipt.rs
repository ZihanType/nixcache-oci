// 只从调用方配置读取信任根。回执中的公钥、索引中的公钥都不能自行授信。
use error2::prelude::*;
use nixcache_core::PublicKey;
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    ops::Deref,
};

use nixcache_core::{
    BuildReceipt, IndexEntry, NarDigest, NixHash, NixSignature, PathOutcome, RunAttempt,
    StoreBasename, StoreHash, StorePath, SystemArch,
    metadata::verified_content,
    signature::{self, OFFICIAL_KEY},
};
use serde::{Deserialize, Serialize};

use crate::{
    BuilderError,
    nix::{ClosureEngine, filter::NixPathInfoItem},
    validation::ReceiptError,
};

#[must_use]
#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "SubmissionWire")]
pub(crate) struct Submission(SubmissionFields);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmissionWire {
    #[serde(flatten)]
    receipt: BuildReceipt,
    capture: Capture,
}

#[derive(Debug, Serialize)]
pub(crate) struct SubmissionFields {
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

/// 回执必须显式声明捕获整个构建闭包，无法识别的范围在解码时拒绝。
#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CaptureMode {
    #[default]
    BuildClosure,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    pub build_json_mode: CaptureMode,
    /// 构建失败时保留原目标及其预期输出。空运行时闭包只能用于已核实的部分发布。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<PartialBuild>,
    pub input: Option<String>,
    pub attempt: Option<RunAttempt>,
    pub probe: Option<StorePath>,
    pub paths: Vec<NixPathInfoItem>,
    /// 包括复用路径的私有归档、签名和受控清单身份。
    #[serde(default)]
    pub private: HashMap<StoreHash, PrivateCandidate>,
    /// 按路径记录本次补传前的归档摘要。仅供诊断，不参与验收归档选择。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub restores: HashMap<StoreHash, NarDigest>,
    pub roots: Vec<StorePath>,
    pub runtime: Vec<StorePath>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PartialBuild {
    pub derivations: Vec<StorePath>,
    pub outputs: Vec<StorePath>,
}

pub(crate) fn nix32(hash: &str) -> Result<String, BuilderError> {
    signature::nix32(hash).ok_or(BuilderError::Receipt(ReceiptError::CapturedDigest))
}

pub(crate) fn fingerprint(
    path: &StorePath,
    hash: &NixHash,
    size: NonZeroU64,
    refs: &[impl AsRef<StoreBasename>],
) -> Result<String, BuilderError> {
    Ok(signature::fingerprint(path, hash, size, refs))
}

pub(crate) fn content(item: &NixPathInfoItem) -> Result<String, BuilderError> {
    fingerprint(&item.path, &item.nar_hash, item.nar_size, &item.references)
}

pub(crate) fn verify_signature<'a>(
    key: &PublicKey,
    message: &str,
    sigs: &'a [NixSignature],
) -> Result<&'a NixSignature, BuilderError> {
    signature::verify_signature(key, message, sigs)
        .ok_or(BuilderError::Receipt(ReceiptError::Signature))
}

pub(crate) fn official_signature<'a>(
    message: &str,
    sigs: &'a [NixSignature],
) -> Option<&'a NixSignature> {
    verify_signature(&OFFICIAL_KEY, message, sigs).ok()
}

pub(crate) fn verify_private(item: &NixPathInfoItem, key: &PublicKey) -> Result<(), BuilderError> {
    verify_signature(key, &content(item)?, &item.signatures)?;
    Ok(())
}

pub(crate) fn check_entry(
    entry: &IndexEntry,
    expected: &str,
    key: &PublicKey,
    system: SystemArch,
) -> Result<(), BuilderError> {
    let m = &entry.narinfo_meta;
    if fingerprint(&m.store_path, &m.nar_hash, entry.nar_size, &m.references)? != expected {
        return Err(BuilderError::Receipt(ReceiptError::Conflict {
            system,
            path: m.store_path.to_string(),
            expected: expected.to_owned(),
            actual: fingerprint(&m.store_path, &m.nar_hash, entry.nar_size, &m.references)?,
        }));
    }
    let hash = m.store_path.hash();
    if m.nar_basename != format!("{hash}.nar.zst")
        || m.compression.as_deref() != Some("zstd")
        || m.file_size.is_none()
        || m.file_hash.as_deref() != Some(entry.nar_digest.as_str())
    {
        return Err(BuilderError::Receipt(ReceiptError::Compression));
    }
    verify_signature(key, expected, &m.signatures)?;
    Ok(())
}

impl Deref for Submission {
    type Target = SubmissionFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl TryFrom<SubmissionWire> for Submission {
    type Error = BuilderError;
    fn try_from(fields: SubmissionWire) -> Result<Self, Self::Error> {
        let submission = Self(SubmissionFields {
            receipt: fields.receipt,
            capture: fields.capture,
        });
        if submission.capture.attempt != Some(submission.receipt.origin.run_attempt)
            || submission.capture.probe.is_none()
        {
            return Err(ReceiptError::Identity.into());
        }
        // 结构校验只证明各字段彼此一致，使用方仍须对照独立配置的信任根。
        let key = submission
            .receipt
            .public_key
            .as_ref()
            .ok_or(ReceiptError::Identity)?;
        submission.validate(key)?;
        Ok(submission)
    }
}
impl Submission {
    pub(crate) fn try_new(
        receipt: BuildReceipt,
        capture: Capture,
        key: &PublicKey,
    ) -> Result<Self, BuilderError> {
        if receipt.public_key.as_ref() != Some(key) {
            return Err(ReceiptError::Identity.into());
        }
        SubmissionWire { receipt, capture }.try_into()
    }
    pub fn validate(&self, key: &PublicKey) -> Result<(), BuilderError> {
        let r = &self.receipt;
        let c = &self.capture;
        r.validate_structure().attach()?;
        // 来源轮次和输入由统一发布结合已选平台逐项核对。
        if r.outcomes.len() != c.paths.len() {
            return Err(BuilderError::Receipt(ReceiptError::OutcomeCount));
        }
        if r.public_key.as_ref() != Some(key)
            || c.input
                .as_ref()
                .is_none_or(|v| v.trim().is_empty() || v.trim() != v || v.contains(['\n', '\r']))
        {
            return Err(BuilderError::Receipt(ReceiptError::Identity));
        }
        let mut candidates = HashSet::new();
        let mut private_count = 0usize;
        let all = c.paths.iter().map(|p| &p.path).collect::<HashSet<_>>();
        for item in &c.paths {
            let hash = item.path.hash().clone();
            let message = content(item)?;
            if item
                .references
                .iter()
                .any(|path| !all.contains(path) || Some(path) == c.probe.as_ref())
            {
                return Err(BuilderError::Receipt(ReceiptError::Dependency));
            }
            if !matches!(r.outcomes.get(&hash), Some(PathOutcome::Official)) {
                private_count = private_count
                    .checked_add(1)
                    .ok_or(ReceiptError::CountOverflow)?;
                let stored = c
                    .private
                    .get(&hash)
                    .ok_or(BuilderError::Receipt(ReceiptError::MissingArchive))?;
                // 新建路径清单可以复用已有正文，仍须绑定本平台和出具回执的尝试。
                if stored.staged
                    && (stored.entry.system != Some(r.system)
                        || stored.entry.origin.as_ref() != Some(&r.origin))
                {
                    return Err(ReceiptError::Source.into());
                }
                if verified_content(&stored.entry, key) != Some((hash.clone(), message.clone()))
                    || stored
                        .entry
                        .manifest
                        .as_ref()
                        .is_none_or(|proof| proof.digest != stored.manifest_digest)
                {
                    return Err(BuilderError::Receipt(ReceiptError::ArchiveIdentity));
                }
            }
            match r.outcomes.get(&hash) {
                Some(PathOutcome::Official) => {
                    official_signature(&message, &item.signatures)
                        .ok_or(BuilderError::Receipt(ReceiptError::MissingProof))?;
                }
                Some(PathOutcome::Uploaded(entry)) => {
                    if entry.system != Some(r.system)
                        || c.private
                            .get(&hash)
                            .is_none_or(|candidate| !candidate.staged || candidate.entry != **entry)
                    {
                        return Err(BuilderError::Receipt(ReceiptError::Source));
                    }
                    check_entry(entry, &message, key, r.system)?;
                }
                Some(PathOutcome::Reused) => (),
                None => return Err(BuilderError::Receipt(ReceiptError::MissingOutcome)),
            }
            if !candidates.insert(hash) {
                return Err(BuilderError::Receipt(ReceiptError::Duplicate));
            }
        }
        if c.private.len() != private_count
            || c.restores.keys().any(|hash| !c.private.contains_key(hash))
        {
            return Err(BuilderError::Receipt(ReceiptError::ExtraPrivate));
        }
        c.validate_probe()?;
        if let Some(probe) = &c.probe
            && !c
                .private
                .get(probe.hash())
                .is_some_and(|candidate| candidate.staged)
        {
            return Err(BuilderError::Receipt(ReceiptError::ProbeCandidate));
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
            return Err(BuilderError::Receipt(ReceiptError::ProbeReferences));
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
            if self.probe.is_none()
                || paths.len() < 2
                || partial.derivations.is_empty()
                || partial.derivations.iter().any(|p| !p.ends_with(".drv"))
                || partial.outputs.is_empty()
                || partial
                    .outputs
                    .iter()
                    .filter(|p| paths.contains_key(*p))
                    .ne(&self.roots)
            {
                return Err(BuilderError::Receipt(ReceiptError::Partial));
            }
        } else if self.roots.is_empty() {
            return Err(BuilderError::Receipt(ReceiptError::Scope));
        }
        let mut reachable = HashSet::new();
        let mut pending = self.roots.iter().collect::<Vec<_>>();
        // 运行时闭包从输出重新遍历。构建工具和独立探针不属于下载验收范围。
        while let Some(path) = pending.pop() {
            if reachable.insert(path) {
                let item = paths
                    .get(path)
                    .ok_or(BuilderError::Receipt(ReceiptError::MissingDependency))?;
                pending.extend(item.references.iter());
            }
        }
        let runtime = self.runtime.iter().collect::<HashSet<_>>();
        if runtime != reachable || runtime.len() != self.runtime.len() {
            return Err(BuilderError::Receipt(ReceiptError::IncompleteClosure));
        }
        let expected = ClosureEngine::extract_gc_roots(self.paths.iter().map(|item| &item.path));
        if gc_roots != expected {
            return Err(BuilderError::Receipt(ReceiptError::MissingRoots));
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
        return Err(BuilderError::Receipt(ReceiptError::ConflictAcrossReceipts));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::nix::filter::NixPathInfoFields;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use nixcache_core::NarInfo;
    use nixcache_core::json::from_str;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::to_string;
    fn item(path: &StorePath, references: Vec<StorePath>) -> NixPathInfoItem {
        NixPathInfoItem::try_from(NixPathInfoFields {
            path: path.clone(),
            nar_size: 1.try_into().unwrap(),
            nar_hash: format!("sha256:{}", "0".repeat(52)).parse().unwrap(),
            references,
            ca: None,
            deriver: None,
            registration_time: None,
            signatures: Vec::new(),
        })
        .unwrap()
    }

    use super::*;
    fn fingerprint(
        path: &str,
        hash: &str,
        size: u64,
        refs: &[String],
    ) -> Result<String, BuilderError> {
        let refs = refs
            .iter()
            .map(|s| StoreBasename::parse(s))
            .collect::<Result<Vec<_>, _>>()?;
        super::fingerprint(
            &path.parse()?,
            &hash.parse()?,
            size.try_into().unwrap(),
            &refs,
        )
    }
    fn roots_from(paths: &[StorePath]) -> Vec<StoreHash> {
        ClosureEngine::extract_gc_roots(paths)
    }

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
        let info = NarInfo::parse(include_str!("nix/bun.narinfo")).unwrap();
        let mut item = NixPathInfoItem::try_from(NixPathInfoFields {
            path: info.store_path.clone(),
            nar_hash: info.nar_hash.clone(),
            nar_size: info.nar_size,
            references: info.references.iter().map(|r| r.to_path()).collect(),
            signatures: info.signatures.clone(),
            ca: None,
            deriver: None,
            registration_time: None,
        })
        .unwrap();
        let verified = |item: &NixPathInfoItem| {
            official_signature(&content(item).unwrap(), &item.signatures).is_some()
        };
        assert!(verified(&item));
        let mut changed = item.clone().into_fields();
        changed.nar_size = changed.nar_size.checked_add(1).unwrap();
        assert!(!verified(&NixPathInfoItem::try_from(changed).unwrap()));
        item.set_signatures(vec!["cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".parse().unwrap()]);
        assert!(!verified(&item));
    }

    #[test]
    fn receipts_require_an_explicit_build_closure() {
        let json = to_string(&Capture::default()).unwrap();
        let mode = r#""build_json_mode":"build-closure","#;
        assert!(json.contains(mode));
        assert!(from_str::<Capture>(&json).is_ok());
        for invalid in [
            json.replacen('{', r#"{"last_promoted_run":null,"#, 1),
            json.replace("build-closure", "unknown"),
            json.replace(mode, ""),
        ] {
            assert!(from_str::<Capture>(&invalid).is_err());
        }
    }

    #[test]
    fn retention_includes_build_tools_but_runtime_excludes_tools_and_probes() {
        let root: StorePath = "/nix/store/00000000000000000000000000000000-root"
            .parse()
            .unwrap();
        let dep: StorePath = "/nix/store/11111111111111111111111111111111-dep"
            .parse()
            .unwrap();
        let probe: StorePath = "/nix/store/22222222222222222222222222222222-probe"
            .parse()
            .unwrap();
        let tool: StorePath = "/nix/store/33333333333333333333333333333333-compiler"
            .parse()
            .unwrap();
        let mut c = Capture {
            paths: [&root, &dep, &probe]
                .into_iter()
                .map(|path| item(path, vec![]))
                .collect(),
            roots: vec![root.clone()],
            runtime: vec![root.clone(), dep.clone()],
            probe: Some(probe.clone()),
            ..Default::default()
        };
        c.paths[0] = item(&root, vec![dep.clone()]);
        c.validate_probe().unwrap();
        c.probe = Some(dep.clone());
        assert!(c.validate_probe().is_err());
        c.probe = Some(probe.clone());
        c.paths[2] = item(&probe, vec![dep.clone()]);
        assert!(c.validate_probe().is_err());
        c.paths[2] = item(&probe, vec![]);
        let roots = roots_from(&[root.clone(), dep.clone(), probe.clone()]);
        c.validate_closure(&roots).unwrap();
        c.paths.push(item(&tool, vec![]));
        assert!(c.validate_closure(&roots).is_err());
        let all = roots_from(&[root, dep, probe, tool]);
        c.validate_closure(&all).unwrap();
        c.runtime.pop();
        assert!(c.validate_closure(&all).is_err());
    }

    #[test]
    fn partial_capture_requires_a_build_graph_real_outputs_and_a_separate_probe() {
        let dep: StorePath = "/nix/store/11111111111111111111111111111111-dep"
            .parse()
            .unwrap();
        let probe: StorePath = "/nix/store/22222222222222222222222222222222-probe"
            .parse()
            .unwrap();
        let missing: StorePath = "/nix/store/33333333333333333333333333333333-root"
            .parse()
            .unwrap();
        let mut c = Capture {
            paths: [&dep, &probe]
                .into_iter()
                .map(|path| item(path, vec![]))
                .collect(),
            probe: Some(probe.clone()),
            ..Default::default()
        };
        let all = roots_from(&[dep.clone(), probe.clone()]);
        assert!(c.validate_closure(&all).is_err());
        c.partial = Some(PartialBuild {
            derivations: vec![format!("{missing}.drv").parse().unwrap()],
            outputs: vec![missing],
        });
        c.validate_closure(&all).unwrap();
        c.runtime.push(dep.clone());
        assert!(c.validate_closure(&all).is_err());
        c.roots.push(dep.clone());
        assert!(c.validate_closure(&all).is_err());
        c.partial.as_mut().unwrap().outputs.push(dep.clone());
        c.validate_closure(&all).unwrap();
        c.probe = None;
        assert!(c.validate_closure(&all).is_err());
        c.probe = Some(probe.clone());
        assert_eq!(c.paths.remove(0).path, dep);
        c.roots.clear();
        c.runtime.clear();
        assert!(c.validate_closure(&roots_from(&[probe])).is_err());
    }

    #[test]
    fn signatures_cover_raw_size_and_sorted_references() {
        let signer = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let key = format!("test:{}", STANDARD.encode(signer.public_key().as_ref()))
            .parse()
            .unwrap();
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
        let sigs = [sig.parse().unwrap()];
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
