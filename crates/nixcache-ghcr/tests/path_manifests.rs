use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::STANDARD};
use nixcache_ghcr::{
    ContentDigest, IndexEntry, MockRouterTransport, NarDigest, NarInfoMeta, OciClient, ZstdCodec,
    client::PathCandidate,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, from_str, json, to_string};

fn client(repo: &str, transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport("ghcr.io", repo, "", true, transport, Default::default()).unwrap()
}

fn sign(pair: &Ed25519KeyPair, message: &str) -> String {
    format!("fixture:{}", STANDARD.encode(pair.sign(message.as_bytes())))
}

const HASH: &str = "s66mzxpvicwk07gjbjfw9izjfa797vsw";

async fn sample(
    oci: &OciClient<MockRouterTransport>,
    refs: usize,
) -> (Ed25519KeyPair, String, IndexEntry) {
    // 固定测试密钥仅用于回环客户端，标准签名的独立互操作验证在真实 Nix 端到端测试执行。
    let pair = Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();
    let key = format!("fixture:{}", STANDARD.encode(pair.public_key().as_ref()));
    let raw = b"fixture";
    let compressed = ZstdCodec::compress(raw, 3).unwrap();
    let size = compressed.len() as u64;
    let digest = oci.blobs().push_bytes(compressed).await.unwrap();
    let mut entry = IndexEntry {
        name: "sample".into(),
        narinfo_meta: NarInfoMeta {
            store_path: format!("/nix/store/{HASH}-sample"),
            nar_basename: format!("{HASH}.nar.zst"),
            compression: Some("zstd".into()),
            file_hash: Some(digest.to_string()),
            file_size: Some(size),
            nar_hash: ContentDigest::from_bytes(raw).to_string(),
            references: (0..refs).map(|i| format!("{i:032}-dependency")).collect(),
            ..Default::default()
        },
        nar_digest: NarDigest::parse(digest.as_str()).unwrap(),
        nar_size: raw.len() as u64,
        added: "2026-12-01T00:00:00Z".into(),
        ..Default::default()
    };
    entry.narinfo_meta.signatures = vec![sign(&pair, &entry.fingerprint().unwrap())];
    (pair, key, entry)
}

#[tokio::test]
async fn recovers_long_signed_narinfo_without_any_index_or_ledger() {
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    // 覆盖独立 GHCR 包实测的最大档。每个引用占 44 字节，连同分隔空格。
    let (pair, key, mut entry) = sample(&oci, 1_048_576 / 44).await;
    let text = entry.to_narinfo_string();
    assert!(text.len() >= 1_048_576);
    oci.paths()
        .publish(&mut entry, &key, |message| sign(&pair, message))
        .await
        .unwrap();
    let tag = format!(
        "nixcache-path-{HASH}-{}",
        entry.nar_digest.strip_prefix("sha256:").unwrap()
    );
    let independent = client("test/cache", router);
    let recovered = independent.paths().read(&tag, &key).await.unwrap().unwrap();
    assert_eq!(recovered.to_narinfo_string(), text);
    assert_eq!(recovered.manifest, entry.manifest);
    assert_eq!(recovered.nar_digest, entry.nar_digest);
}

#[tokio::test]
async fn legacy_manifest_cannot_supply_path_metadata_or_trigger_a_write() {
    let router = MockRouterTransport::default();
    let oci = client("test/cache", router.clone());
    // 旧版按压缩摘要共享清单，没有 Store 路径或归属签名。
    let hex = "1".repeat(64);
    let tag = format!("nixcache-nar-{hex}");
    let raw = json!({
        "schemaVersion": 2,
        "mediaType":"application/vnd.oci.image.manifest.v1+json",
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json",
                  "digest":ContentDigest::from_bytes(b"{}").to_string(),"size":2},
        "annotations":{"org.nixos.nixcache.managed":"nar-v1"},
        "layers":[{"mediaType":"application/vnd.nixcache.nar.v1",
                   "digest":format!("sha256:{hex}"),"size":42}]
    })
    .to_string();
    for tags in [BTreeSet::new(), BTreeSet::from([tag.clone()])] {
        assert!(matches!(
            oci.paths().candidate(&raw, &tags, "fixture:unused"),
            PathCandidate::Other
        ));
    }
    assert!(oci.paths().read(&tag, "fixture:unused").await.is_err());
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
    );
    oci.paths()
        .publish(&mut entry, &key, |message| sign(&pair, message))
        .await
        .unwrap();
    let foreign = client("test/other", router.clone());
    assert!(foreign.paths().verify(&entry, &key).is_err());
    assert!(foreign.paths().read(&tag, &key).await.is_err());

    let mut unbound = entry.clone();
    unbound.manifest = None;
    assert!(oci.paths().verify(&unbound, &key).is_err());
    let mut changed = entry.clone();
    changed.manifest.as_mut().unwrap().digest = NarDigest::default();
    assert!(oci.paths().verify(&changed, &key).is_err());

    let raw = oci.manifests().get(&tag).await.unwrap().unwrap();
    let original: Value = from_str(&raw).unwrap();
    assert_eq!(raw, to_string(&original).unwrap());
    let info = entry.to_narinfo_string();
    let binding = &entry.manifest.as_ref().unwrap().binding;
    assert_eq!(
        binding,
        &sign(
            &pair,
            &format!("nixcache/path-manifest/v1\nghcr.io/test/cache/nix-cache\n{info}")
        )
    );
    let size = entry.narinfo_meta.file_size.unwrap();
    let narinfo = "/annotations/org.nixos.nixcache.narinfo";
    let signature = "/annotations/org.nixos.nixcache.binding";
    for (field, value) in [
        ("/annotations/org.nixos.nixcache.managed", json!("nar-v1")),
        (narinfo, json!(info.trim_end())),
        (narinfo, json!(info.replace("zstd", "xz"))),
        (narinfo, json!(info.replace("dependency", "other"))),
        (narinfo, json!(info.replace("-sample", "-forged"))),
        (signature, json!(&entry.narinfo_meta.signatures[0])),
        ("/layers/0/size", json!(size + 1)),
        ("/layers/0/digest", json!(NarDigest::default())),
        ("/layers/0/mediaType", json!("foreign")),
        (
            "/layers",
            json!([original["layers"][0], original["layers"][0]]),
        ),
        ("/config/size", json!(100)),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(field).unwrap() = value;
        oci.manifests()
            .put(&tag, &to_string(&bad).unwrap())
            .await
            .unwrap();
        assert!(oci.paths().read(&tag, &key).await.is_err(), "{field}");
    }
    // 重新签署绑定仍必须独立核验 Nix 指纹。
    let forged = info.replace("dependency", "other");
    let mut bad = original.clone();
    *bad.pointer_mut(narinfo).unwrap() = json!(forged);
    *bad.pointer_mut(signature).unwrap() = json!(sign(
        &pair,
        &format!("nixcache/path-manifest/v1\nghcr.io/test/cache/nix-cache\n{forged}")
    ));
    oci.manifests()
        .put(&tag, &to_string(&bad).unwrap())
        .await
        .unwrap();
    assert!(oci.paths().read(&tag, &key).await.is_err());
    // 压缩大小和层同时变动时，标准 Nix 签名仍有效，只能由独立绑定检出。
    let mut bad = original;
    *bad.pointer_mut(narinfo).unwrap() =
        json!(info.replace(&format!("FileSize: {size}"), "FileSize: 999"));
    bad["layers"][0]["size"] = json!(999);
    oci.manifests()
        .put(&tag, &to_string(&bad).unwrap())
        .await
        .unwrap();
    assert!(oci.paths().read(&tag, &key).await.is_err());
    let puts = router.put_requests.len();
    assert!(
        oci.paths()
            .publish(&mut entry, &key, |m| sign(&pair, m))
            .await
            .is_err()
    );
    assert_eq!(router.put_requests.len(), puts);
}
