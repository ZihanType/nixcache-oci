//! 捕获时只向官方缓存发送候选路径的哈希。保留可离线复验的签名，不下载 NAR。
use crate::error::builder_error;
use crate::validation::export_error;
use error2::prelude::*;
use nixcache_core::PublicKey;
use nixcache_core::diagnostic;
use nixcache_core::signature::fingerprint;
use nixcache_core::widen;
use std::time::Duration;

use nixcache_core::{
    NarInfo, NixSignature, StoreHash,
    metadata::{OfficialEvidence, OfficialEvidenceFields},
    signature::OFFICIAL_KEY,
};
use reqwest::{Client, ClientBuilder, StatusCode, redirect::Policy, retry};

use super::filter::NixPathInfoItem;
use crate::{
    BuilderError,
    receipt::{content, official_signature},
};

// narinfo 是短文本，限制为 1 MiB，兼顾大型引用列表和异常响应的内存上限。
const MAX_NARINFO_BYTES: usize = 1 << 20;

fn only_third_party(item: &NixPathInfoItem, own_key: Option<&PublicKey>) -> bool {
    let own = own_key.map(PublicKey::name);
    let official = OFFICIAL_KEY.name();
    // 第三方签名只决定能否发起查询。签名结构已在读取时解析，不能凭名字免上传。
    !item.signatures.is_empty()
        && item
            .signatures
            .iter()
            .all(|s| Some(s.name()) != own && s.name() != official)
}

// 只保留可用于诊断的分类。原始网络错误、响应头和正文不得传给日志或回执。
#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(crate) enum LookupError {
    #[error2(display("官方来源不可用"))]
    Origin { backtrace: Backtrace },
    #[error2(display("官方请求返回 {status}"))]
    Http {
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("官方请求超时"))]
    Timeout {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("官方请求传输失败"))]
    Transport {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("官方 narinfo 超出大小上限"))]
    TooLarge { backtrace: Backtrace },
    #[error2(display("官方 narinfo 格式无效"))]
    Metadata { backtrace: Backtrace },
    #[error2(display("官方路径哈希不符"))]
    Hash { backtrace: Backtrace },
    #[error2(display("官方路径签名无效"))]
    Signature { backtrace: Backtrace },
}

pub(crate) async fn lookup(
    client: &Client,
    base: &str,
    hash: &StoreHash,
) -> Result<NarInfo, LookupError> {
    let mut response = client
        .get(format!("{base}/{hash}.narinfo"))
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                error.without_url().context(lookup_error::Timeout2)
            } else {
                error.without_url().context(lookup_error::Transport2)
            }
        })?;
    if response.status() != StatusCode::OK {
        return lookup_error::Http2 {
            status: response.status(),
        }
        .fail();
    }
    if response
        .content_length()
        .is_some_and(|n| n > widen(MAX_NARINFO_BYTES))
    {
        return lookup_error::TooLarge2.fail();
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            error.without_url().context(lookup_error::Timeout2)
        } else {
            error.without_url().context(lookup_error::Transport2)
        }
    })? {
        if body
            .len()
            .checked_add(chunk.len())
            .is_none_or(|size| size > MAX_NARINFO_BYTES)
        {
            return lookup_error::TooLarge2.fail();
        }
        body.extend_from_slice(&chunk);
    }
    str::from_utf8(&body)
        .ok()
        .and_then(|text| NarInfo::parse(text).ok())
        .context(lookup_error::Metadata2)
}

async fn fetch(client: &Client, base: &str, hash: &StoreHash) -> Option<NarInfo> {
    match lookup(client, base, hash).await {
        Ok(info) => Some(info),
        Err(LookupError::Http {
            status: StatusCode::NOT_FOUND,
            ..
        }) => None,
        Err(error) => {
            diagnostic!(
                "未取得官方证明，继续按本地证据处理\n{}",
                error.backtrace().error_message()
            );
            None
        }
    }
}

fn builder() -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .retry(retry::never())
        // 官方签名查询统一采用五秒上限，不自动转发请求或凭据。
        .timeout(Duration::from_secs(5))
}

// 收尾补查只允许直连固定官方来源，不继承代理位置或代理凭据。
pub(crate) fn dependency_client() -> Option<Client> {
    builder().no_proxy().build().ok()
}

pub(crate) fn client() -> Result<Client, BuilderError> {
    builder().build().map_err(|_| {
        export_error::OfficialClient2
            .build()
            .context(builder_error::Export2)
    })
}

/// 重建可隔离缺证项，但权限、限流和断流必须让重建失败。
pub(crate) async fn recover(
    client: &Client,
    hash: &StoreHash,
) -> Result<Option<OfficialEvidence>, BuilderError> {
    use LookupError::*;
    match required(client, hash).await.attach() {
        Ok(proof) => Ok(Some(proof)),
        Err(
            Http {
                status: StatusCode::NOT_FOUND,
                ..
            }
            | TooLarge { .. }
            | Metadata { .. }
            | Hash { .. }
            | Signature { .. },
        ) => Ok(None),
        Err(Origin { .. }) => Err(export_error::MissingSource2
            .build()
            .context(builder_error::Export2)),
        Err(Http { .. }) => Err(export_error::OfficialStatus2
            .build()
            .context(builder_error::Export2)),
        Err(Timeout { .. } | Transport { .. }) => Err(export_error::OfficialTransport2
            .build()
            .context(builder_error::Export2)),
    }
}

/// 收尾时仅可从固定官方来源补查依赖。调用方还须核对本机完整指纹。
pub(crate) async fn required(
    client: &Client,
    hash: &StoreHash,
) -> Result<OfficialEvidence, LookupError> {
    let base = origin().context(lookup_error::Origin2)?;
    let info = lookup(client, &base, hash).await.attach()?;
    verified(&info, hash).attach()
}

fn verified(info: &NarInfo, hash: &StoreHash) -> Result<OfficialEvidence, LookupError> {
    if info.store_hash() != hash {
        return lookup_error::Hash2.fail();
    }
    let message = fingerprint(
        &info.store_path,
        &info.nar_hash,
        info.nar_size,
        &info.references,
    );
    OfficialEvidence::try_from(OfficialEvidenceFields {
        store_path: info.store_path.clone(),
        nar_hash: info.nar_hash.clone(),
        nar_size: info.nar_size,
        references: info.references.clone(),
        signature: official_signature(&message, &info.signatures)
            .context(lookup_error::Signature2)?
            .to_owned(),
    })
    .map_err(|_| lookup_error::Metadata2.build())
}

/// 官方来源固定。回环测试构建绝不访问生产缓存。
pub(crate) fn origin() -> Option<String> {
    #[cfg(feature = "test-ghcr")]
    {
        use crate::fixtures;

        let port = fixtures::get().test_ghcr_port?;
        Some(format!("http://127.0.0.1:{port}"))
    }
    #[cfg(not(feature = "test-ghcr"))]
    {
        Some("https://cache.nixos.org".into())
    }
}

/// 图内仅第三方签名的路径才查询官方缓存。已验签的不同内容也要交给捕获端核对。
pub(crate) async fn evidence(item: &NixPathInfoItem, key: &PublicKey) -> Option<OfficialEvidence> {
    query(item, key, &origin()?).await
}

fn proof(item: &NixPathInfoItem, signature: &NixSignature) -> Option<OfficialEvidence> {
    OfficialEvidence::try_from(OfficialEvidenceFields {
        store_path: item.path.clone(),
        nar_hash: item.nar_hash.clone(),
        nar_size: item.nar_size,
        references: item.normalized_references(),
        signature: signature.to_owned(),
    })
    .ok()
}

/// 本地证明只取自 Store 已有的签名，不发送任何外部请求。
pub(crate) fn local(item: &NixPathInfoItem, expected: &str) -> Option<OfficialEvidence> {
    proof(item, official_signature(expected, &item.signatures)?)
}

/// 同名签名无法用于免传时，区分本机没有官方签名和已有签名验签失败。
pub(crate) fn claims_official(item: &NixPathInfoItem) -> bool {
    let name = OFFICIAL_KEY.name();
    item.signatures.iter().any(|s| s.name() == name)
}

async fn query(item: &NixPathInfoItem, key: &PublicKey, base: &str) -> Option<OfficialEvidence> {
    let expected = content(item);
    if let Some(evidence) = local(item, &expected) {
        return Some(evidence);
    }
    if !only_third_party(item, Some(key)) || item.is_ignored() {
        return None;
    }
    let client = client().ok()?;
    let hash = item.store_hash();
    let info = fetch(&client, base, hash).await?;
    let evidence = verified(&info, hash).ok()?;
    if evidence.verify()?.1 == expected {
        return proof(item, &evidence.signature);
    }
    Some(evidence)
}

#[cfg(test)]
mod tests {
    use crate::nix::filter::NixPathInfoFields;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;

    // 实际的官方 narinfo，测试不访问外网。第三方签名只用于选择查询候选。
    const BUN: &str = include_str!("bun.narinfo");

    fn candidate() -> NixPathInfoItem {
        let info = NarInfo::parse(BUN).unwrap();
        NixPathInfoItem::try_from(NixPathInfoFields {
            path: info.store_path.clone(),
            nar_hash: info.nar_hash.clone(),
            nar_size: info.nar_size,
            references: info.references.iter().map(|r| r.to_path()).collect(),
            signatures: vec![
                format!("third-party:{}", STANDARD.encode([0; 64]))
                    .parse()
                    .unwrap(),
            ],
            ca: None,
            deriver: None,
            registration_time: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn official_evidence_must_match_content_and_be_verifiable_offline() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BUN))
            .mount(&server)
            .await;
        let item = candidate();
        let proof = query(
            &item,
            &"owner:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
            &server.uri(),
        )
        .await
        .unwrap();
        assert_eq!(proof.verify().unwrap().1, content(&item));
        let mut other = item.clone().into_fields();
        other.nar_size = other.nar_size.checked_add(1).unwrap();
        let other = NixPathInfoItem::try_from(other).unwrap();
        let conflict = query(
            &other,
            &"owner:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
            &server.uri(),
        )
        .await
        .unwrap();
        assert_ne!(conflict.verify().unwrap().1, content(&other));
        let mut known = item;
        known.set_signatures(vec![proof.signature.clone()]);
        assert!(
            query(
                &known,
                &"owner:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                    .parse()
                    .unwrap(),
                &server.uri()
            )
            .await
            .is_some()
        );
        known.set_signatures(vec![]);
        assert!(
            query(
                &known,
                &"owner:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                    .parse()
                    .unwrap(),
                &server.uri()
            )
            .await
            .is_none()
        );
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
            assert!(
                query(
                    &candidate(),
                    &"owner:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                        .parse()
                        .unwrap(),
                    &url
                )
                .await
                .is_none()
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), count);
    }
}
