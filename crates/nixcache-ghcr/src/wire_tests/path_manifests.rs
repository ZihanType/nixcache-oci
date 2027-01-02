use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use nixcache_core::{
    Compression, IndexEntryFields, NarInfoFields, OriginMetadata, PathManifest, PublicKey,
    SystemArch, json::from_str, widen,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::to_string;

use crate::{
    ContentDigest, EMPTY_CONFIG_DIGEST, IndexEntry, MockResponse, MockRouterTransport, NarDigest,
    NarInfoMeta, OciClient, OciImageManifest, OciTag, RawManifest, RegistryCredentials, ZstdCodec,
    client::PathCandidate,
};

fn client(repo: &str, transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        &repo.parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap()
}

fn sign(pair: &Ed25519KeyPair, message: &str) -> String {
    format!("fixture:{}", STANDARD.encode(pair.sign(message.as_bytes())))
}

const HASH: &str = "s66mzxpvicwk07gjbjfw9izjfa797vsw";
// v14.0.3 (e99f08a) 的 sample(&oci, 2) 在模拟仓库 test/cache 发布的原文，不能重新排版。
const PATH_V1: &str = include_str!("../../tests/fixtures/path-v1.oci");
const PATH_DIGEST: &str = "sha256:7efb8f9117bf5c6468f4b796515e26a67e654e1023228c4d5387844fdcc8d842";

async fn sample(
    oci: &OciClient<MockRouterTransport>,
    refs: usize,
) -> (Ed25519KeyPair, PublicKey, IndexEntry) {
    // 固定测试密钥仅用于回环客户端，标准签名的独立互操作验证在真实 Nix 端到端测试执行。
    let pair = Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();
    let key = format!("fixture:{}", STANDARD.encode(pair.public_key().as_ref()));
    let raw = b"fixture";
    let compressed = ZstdCodec::compress(raw, 3).unwrap();
    let size = widen(compressed.len());
    let digest = oci.blobs().push_bytes(compressed).await.unwrap();
    let mut entry = IndexEntry::try_from(IndexEntryFields {
        name: "sample".into(),
        narinfo_meta: NarInfoMeta::from(NarInfoFields {
            store_path: format!("/nix/store/{HASH}-sample").parse().unwrap(),
            nar_basename: format!("{HASH}.nar.zst").parse().unwrap(),
            compression: Some(Compression::Zstd),
            file_hash: Some(digest.as_str().parse().unwrap()),
            file_size: Some(size.try_into().unwrap()),
            nar_hash: ContentDigest::from_bytes(raw).as_str().parse().unwrap(),
            references: (0..refs)
                .map(|i| format!("{i:032}-dependency").parse().unwrap())
                .collect(),
            ca: None,
            deriver: None,
            signatures: vec![],
        }),
        nar_digest: NarDigest::parse(digest.as_str()).unwrap(),
        nar_size: (widen(raw.len())).try_into().unwrap(),
        added: "2026-12-01T00:00:00Z".parse().unwrap(),
        system: Some(SystemArch::X86_64Linux),
        origin: Some(OriginMetadata {
            run_id: 1.try_into().unwrap(),
            run_attempt: 1.try_into().unwrap(),
            runner_id: "test".parse().unwrap(),
            job_id: "build".parse().unwrap(),
        }),
        manifest: None,
    })
    .unwrap();
    entry
        .add_signature(sign(&pair, &entry.fingerprint()).parse().unwrap())
        .unwrap();
    (pair, key.parse().unwrap(), entry)
}

#[tokio::test]
async fn recovers_and_reuses_signed_path_v1_without_resigning_or_publishing() {
    let key = &"fixture:7UkoxijRwsbq6QM4kFmVYSlZJzpcY/k2NsFGFKyHN9E="
        .parse()
        .unwrap();
    let tag = "nixcache-path-s66mzxpvicwk07gjbjfw9izjfa797vsw-c0916b5cf6083b4713eda8c89d25f2db2fe29d4ab809c9325bf7cb737195fc15";
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    let labels = BTreeSet::from([tag.parse().unwrap()]);
    let PathCandidate::Verified(verified) =
        oci.paths()
            .candidate(&RawManifest::new(PATH_V1.to_owned()), &labels, key)
    else {
        panic!("应从 path-v1 独立验签并恢复路径");
    };
    let (hash, recovered) = verified.into_parts();
    assert_eq!(hash.as_str(), HASH);
    assert_eq!(
        recovered.manifest.as_ref().unwrap().digest.as_str(),
        PATH_DIGEST
    );
    assert!(recovered.system().is_none() && recovered.origin().is_none());
    assert_eq!(oci.paths().verify(&recovered, key).unwrap().hash(), &hash);
    let foreign = client("test/other", router.clone());
    assert!(foreign.paths().verify(&recovered, key).is_err());

    router
        .stored_manifests
        .insert_sync(
            tag.to_owned(),
            (
                Bytes::from_static(PATH_V1.as_bytes()),
                PATH_DIGEST.to_owned(),
            ),
        )
        .unwrap();
    let (_, _, mut entry) = sample(&oci, 2).await;
    let puts = router.put_requests.len();
    oci.paths()
        .publish(&mut entry, key, |_| panic!("已有可信清单，不应重新签署"))
        .await
        .unwrap();
    assert_eq!(entry.manifest, recovered.manifest);
    assert_eq!(entry.to_narinfo_string(), recovered.to_narinfo_string());
    assert_eq!(router.put_requests.len(), puts);
    assert!(router.delete_requests.is_empty());
}

#[tokio::test]
async fn recovers_long_signed_narinfo_without_any_index_or_ledger() {
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    // 覆盖独立 GHCR 包实测的最大档。每个引用占 44 字节，连同分隔空格。
    let (pair, key, mut entry) = sample(&oci, 1_048_576usize.div_euclid(44)).await;
    let text = entry.to_narinfo_string();
    assert!(text.len() >= 1_048_576);
    oci.paths()
        .publish(&mut entry, &key, |message| {
            sign(&pair, message).parse().unwrap()
        })
        .await
        .unwrap();
    let tag = format!(
        "nixcache-path-{HASH}-{}",
        entry.nar_digest.strip_prefix("sha256:").unwrap()
    )
    .parse::<OciTag>()
    .unwrap();
    let independent = client("test/cache", router);
    let recovered = independent.paths().read(&tag, &key).await.unwrap().unwrap();
    assert_eq!(recovered.to_narinfo_string(), text);
    assert_eq!(recovered.manifest, entry.manifest);
    assert_eq!(recovered.nar_digest, entry.nar_digest);
}

#[tokio::test]
async fn unsigned_manifest_cannot_supply_path_metadata_or_trigger_a_write() {
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    // 只有压缩摘要，缺少 Store 路径或归属签名。
    let hex = "1".repeat(64);
    let tag = format!("nixcache-nar-{hex}").parse::<OciTag>().unwrap();
    let raw = format!(
        r#"{{
        "schemaVersion": 2,
        "mediaType":"application/vnd.oci.image.manifest.v1+json",
        "config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{EMPTY_CONFIG_DIGEST}","size":2}},
        "annotations":{{"org.nixos.nixcache.managed":"unknown"}},
        "layers":[{{"mediaType":"application/vnd.nixcache.nar.v1","digest":"sha256:{hex}","size":42}}]
    }}"#
    );
    let raw = RawManifest::new(raw);
    for tags in [BTreeSet::new(), BTreeSet::from([tag.clone()])] {
        assert!(matches!(
            oci.paths().candidate(
                &raw,
                &tags,
                &"fixture:7UkoxijRwsbq6QM4kFmVYSlZJzpcY/k2NsFGFKyHN9E="
                    .parse()
                    .unwrap()
            ),
            PathCandidate::Other
        ));
    }
    assert!(
        oci.paths()
            .read(
                &tag,
                &"fixture:7UkoxijRwsbq6QM4kFmVYSlZJzpcY/k2NsFGFKyHN9E="
                    .parse()
                    .unwrap()
            )
            .await
            .is_err()
    );
    assert!(router.put_requests.is_empty() && router.delete_requests.is_empty());
}

#[tokio::test]
async fn refuses_tampering_and_cross_package_replay_without_overwriting_a_tag() {
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    let (pair, key, mut entry) = sample(&oci, 2).await;
    let tag = format!(
        "nixcache-path-{HASH}-{}",
        entry.nar_digest.strip_prefix("sha256:").unwrap()
    )
    .parse::<OciTag>()
    .unwrap();
    oci.paths()
        .publish(&mut entry, &key, |message| {
            sign(&pair, message).parse().unwrap()
        })
        .await
        .unwrap();
    let foreign = client("test/other", router.clone());
    assert!(foreign.paths().verify(&entry, &key).is_err());
    assert!(foreign.paths().read(&tag, &key).await.is_err());

    let unbound = IndexEntry::try_from(IndexEntryFields {
        manifest: None,
        ..IndexEntryFields::from(&entry)
    })
    .unwrap();
    assert!(oci.paths().verify(&unbound, &key).is_err());
    let proof = entry.manifest.as_ref().unwrap();
    let changed = IndexEntry::try_from(IndexEntryFields {
        manifest: Some(
            PathManifest::try_new(
                NarDigest::new_sha256(&"0".repeat(64)).unwrap(),
                proof.binding.to_string(),
            )
            .unwrap(),
        ),
        ..IndexEntryFields::from(&entry)
    })
    .unwrap();
    assert!(oci.paths().verify(&changed, &key).is_err());

    let response = oci
        .manifests()
        .get_with_digest(&tag)
        .await
        .unwrap()
        .unwrap();
    let raw = response.body();
    let tamper = |body: &str| {
        router.add_route(
            "GET",
            &format!("/manifests/{tag}"),
            MockResponse {
                status: http::StatusCode::OK,
                body: Bytes::copy_from_slice(body.as_bytes()),
                ..Default::default()
            },
        )
    };
    let original: OciImageManifest = from_str(raw).unwrap();
    assert_eq!(
        original.layers()[0].digest.as_str(),
        entry.nar_digest.as_str()
    );
    assert_eq!(response.digest().as_str(), proof.digest.as_str());
    // 固定测试密钥、归档及两个引用产生的原始 OCI 清单和绑定签名。
    assert_eq!(raw, PATH_V1);
    assert_eq!(proof.digest.as_str(), PATH_DIGEST);
    assert_eq!(
        proof.binding,
        "fixture:rsKD5CI/ql09uHlBbBEgewl0/mj0zBCFHargv8H1Oo5NgHqJ+7mxhfQfD7kqQ8nPkap9BfaNNeIz4Cm5w6glCw=="
    );
    let info = entry.to_narinfo_string();
    let binding = &entry.manifest.as_ref().unwrap().binding;
    assert_eq!(
        binding,
        &sign(
            &pair,
            &format!("nixcache/path-manifest/v1\nghcr.io/test/cache/nix-cache\n{info}")
        )
    );
    let size = entry.narinfo_meta.file_size.unwrap().get();
    // 在原文替换局部字节，确保失败来自篡改，而非重新编码导致的字段顺序变化。
    let encoded = to_string(&info).unwrap();
    let replace_info = |value: &str| raw.replace(&encoded, &to_string(value).unwrap());
    let layer = raw
        .split_once(r#""layers":["#)
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    let wrong_size =
        |text: &str, n: u64| text.replace(&format!(r#""size":{size}"#), &format!(r#""size":{n}"#));
    for bad in [
        raw.replace("path-v1", "unknown"),
        replace_info(info.trim_end()),
        replace_info(&info.replace("zstd", "xz")),
        replace_info(&info.replace("dependency", "other")),
        replace_info(&info.replace("-sample", "-forged")),
        raw.replace(binding.as_str(), &entry.narinfo_meta.signatures[0]),
        wrong_size(raw, size.checked_add(1).unwrap()),
        raw.replace(entry.nar_digest.as_str(), EMPTY_CONFIG_DIGEST),
        raw.replace("application/vnd.nixcache.nar.v1", "foreign"),
        raw.replace(layer, &format!("{layer},{layer}")),
        raw.replacen(r#""size":2"#, r#""size":100"#, 1),
    ] {
        assert_ne!(bad, raw);
        tamper(&bad);
        assert!(oci.paths().read(&tag, &key).await.is_err());
    }
    // 重新签署绑定仍必须独立核验 Nix 指纹。
    let forged = info.replace("dependency", "other");
    let signature = sign(
        &pair,
        &format!("nixcache/path-manifest/v1\nghcr.io/test/cache/nix-cache\n{forged}"),
    );
    let bad = replace_info(&forged).replace(binding.as_str(), &signature);
    tamper(&bad);
    assert!(oci.paths().read(&tag, &key).await.is_err());
    // 压缩大小和层同时变动时，标准 Nix 签名仍有效，只能由独立绑定检出。
    let bad = replace_info(&info.replace(&format!("FileSize: {size}"), "FileSize: 999"));
    tamper(&wrong_size(&bad, 999));
    assert!(oci.paths().read(&tag, &key).await.is_err());
    let puts = router.put_requests.len();
    assert!(
        oci.paths()
            .publish(&mut entry, &key, |m| sign(&pair, m).parse().unwrap())
            .await
            .is_err()
    );
    assert_eq!(router.put_requests.len(), puts);
}
