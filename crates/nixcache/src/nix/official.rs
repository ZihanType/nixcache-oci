//! 捕获时只向官方缓存发送候选路径的哈希。保留可离线复验的签名，不下载 NAR。
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use nixcache_core::{NarInfo, StoreHash, metadata::OfficialEvidence, signature::OFFICIAL_KEY};
use reqwest::{Client, StatusCode, redirect::Policy, retry};

use super::filter::NixPathInfoItem;
use crate::receipt::{content, fingerprint, official_signature};

#[cfg(feature = "test-ghcr")]
use crate::env::Env;

// narinfo 是短文本，限制为 1 MiB，兼顾大型引用列表和异常响应的内存上限。
const MAX_NARINFO_BYTES: usize = 1024 * 1024;

fn only_third_party(item: &NixPathInfoItem, own_key: Option<&str>) -> bool {
    let own = own_key
        .and_then(|key| key.split_once(':'))
        .map(|(name, _)| name);
    let official = OFFICIAL_KEY.split_once(':').unwrap().0;
    // 第三方签名仅决定能否发起查询。Ed25519 签名长度为 64 字节，不能凭名字免上传。
    !item.signatures.is_empty()
        && item.signatures.iter().all(|s| {
            s.split_once(':').is_some_and(|(name, encoded)| {
                !name.is_empty()
                    && Some(name) != own
                    && name != official
                    && STANDARD
                        .decode(encoded)
                        .is_ok_and(|bytes| bytes.len() == 64)
            })
        })
}

pub(crate) async fn fetch(client: &Client, base: &str, hash: &StoreHash) -> Option<NarInfo> {
    let mut response = client
        .get(format!("{base}/{hash}.narinfo"))
        .send()
        .await
        .ok()?;
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > MAX_NARINFO_BYTES as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_NARINFO_BYTES - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    NarInfo::parse(std::str::from_utf8(&body).ok()?).ok()
}

/// 官方来源固定。回环测试构建绝不访问生产缓存。
pub(crate) fn origin() -> Option<String> {
    #[cfg(feature = "test-ghcr")]
    {
        let port = Env::get("NIXCACHE_TEST_GHCR_PORT")?.parse::<u16>().ok()?;
        Some(format!("http://127.0.0.1:{port}"))
    }
    #[cfg(not(feature = "test-ghcr"))]
    {
        Some("https://cache.nixos.org".into())
    }
}

/// 只有第三方签名的路径才查询官方缓存。已验签的不同内容也要交给发布服务记录冲突。
pub(crate) async fn evidence(item: &NixPathInfoItem, key: &str) -> Option<OfficialEvidence> {
    query(item, key, &origin()?).await
}

fn proof(item: &NixPathInfoItem, signature: &str) -> OfficialEvidence {
    OfficialEvidence {
        store_path: item.path.clone(),
        nar_hash: item.nar_hash.clone(),
        nar_size: item.nar_size,
        references: item.normalized_references(),
        signature: signature.to_owned(),
    }
}

/// 本地证明只取自 Store 已有的签名，不发送任何外部请求。
pub(crate) fn local(item: &NixPathInfoItem, expected: &str) -> Option<OfficialEvidence> {
    Some(proof(item, official_signature(expected, &item.signatures)?))
}

async fn query(item: &NixPathInfoItem, key: &str, base: &str) -> Option<OfficialEvidence> {
    let expected = content(item).ok()?;
    if let Some(evidence) = local(item, &expected) {
        return Some(evidence);
    }
    if !only_third_party(item, Some(key)) || item.is_ignored() {
        return None;
    }
    let client = Client::builder()
        .redirect(Policy::none())
        .retry(retry::never())
        // 单项请求沿用五秒上限，故障时按需上传。
        .timeout(Duration::from_secs(5))
        .build()
        .ok()?;
    let hash = item.store_hash()?;
    let info = fetch(&client, base, &hash).await?;
    // 其他哈希不构成证据。同哈希异名须先验签，交给 Worker 记录完整指纹冲突。
    if info.store_hash()? != hash {
        return None;
    }
    let message = fingerprint(
        &info.store_path,
        &info.nar_hash,
        info.nar_size,
        &info.references,
    )
    .ok()?;
    let signature = official_signature(&message, &info.signatures)?;
    if expected == message {
        return Some(proof(item, signature));
    }
    Some(OfficialEvidence {
        store_path: info.store_path.clone(),
        nar_hash: info.nar_hash.clone(),
        nar_size: info.nar_size,
        references: info.references.clone(),
        signature: signature.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;

    // 实际的官方 narinfo，测试不访问外网。第三方签名只用于选择查询候选。
    const BUN: &str = include_str!("bun.narinfo");

    fn candidate() -> NixPathInfoItem {
        let info = NarInfo::parse(BUN).unwrap();
        NixPathInfoItem {
            path: info.store_path.clone(),
            nar_hash: info.nar_hash.clone(),
            nar_size: info.nar_size,
            references: info
                .references
                .iter()
                .map(|r| format!("/nix/store/{r}"))
                .collect(),
            signatures: vec![format!("third-party:{}", STANDARD.encode([0; 64]))],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn official_evidence_must_match_content_and_be_verifiable_offline() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BUN))
            .mount(&server)
            .await;
        let item = candidate();
        let proof = query(&item, "owner:public", &server.uri()).await.unwrap();
        assert_eq!(proof.verify().unwrap().1, content(&item).unwrap());
        let mut other = item.clone();
        other.nar_size += 1;
        let conflict = query(&other, "owner:public", &server.uri()).await.unwrap();
        assert_ne!(conflict.verify().unwrap().1, content(&other).unwrap());
        let mut known = item;
        known.signatures = vec![proof.signature];
        assert!(query(&known, "owner:public", &server.uri()).await.is_some());
        known.signatures.clear();
        assert!(query(&known, "owner:public", &server.uri()).await.is_none());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|r| !r.headers.contains_key("authorization") && r.url.query().is_none())
        );
    }

    #[tokio::test]
    async fn unavailable_untrusted_and_oversize_responses_fall_back_without_redirects() {
        let server = MockServer::start().await;
        let url = server.uri();
        let responses = [
            ResponseTemplate::new(404),
            ResponseTemplate::new(503),
            ResponseTemplate::new(302).insert_header("Location", format!("{url}/redirected")),
            ResponseTemplate::new(200).set_body_string("broken"),
            ResponseTemplate::new(200).set_body_string(BUN.replace("Sig:", "Ignored:")),
            ResponseTemplate::new(200)
                .set_body_string(format!("{BUN}{}", " ".repeat(MAX_NARINFO_BYTES))),
        ];
        let count = responses.len();
        for response in responses {
            Mock::given(method("GET"))
                .respond_with(response)
                .up_to_n_times(1)
                .mount(&server)
                .await;
            assert!(query(&candidate(), "owner:public", &url).await.is_none());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), count);
    }
}
