//! 捕获时只向官方缓存发送候选路径的哈希。保留可离线复验的签名，不下载 NAR。
use std::{collections::BTreeMap, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream};
use nixcache_core::{
    NarInfo, StoreHash, metadata::OfficialEvidence, signature::OFFICIAL_KEY, validate_store_path,
};
use reqwest::{Client, StatusCode, redirect::Policy, retry};
use tokio::time::{Instant, timeout_at};
use tracing::warn;

#[cfg(feature = "test-ghcr")]
use crate::env::Env;

use super::filter::{NixArtifactFilterContext, NixPathInfoItem};
use crate::{
    BuilderError,
    receipt::{content, fingerprint, official_signature},
    retention::invalid,
    summary::OfficialChecks,
};

// 沿用元数据读取的八路并发。单请求最多五秒，全部查询最多占用一分钟。
const CONCURRENCY: usize = 8;
const OFFICIAL: OfficialCache<'static> = OfficialCache {
    url: "https://cache.nixos.org",
    request_timeout: Duration::from_secs(5),
    batch_timeout: Duration::from_secs(60),
};
// narinfo 是短文本，限制为 1 MiB，兼顾大型引用列表和异常响应的内存上限。
const MAX_NARINFO_BYTES: usize = 1024 * 1024;

struct OfficialCache<'a> {
    url: &'a str,
    request_timeout: Duration,
    batch_timeout: Duration,
}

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

async fn fetch(client: &Client, base: &str, hash: &StoreHash) -> Option<NarInfo> {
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

/// 只有第三方签名的路径才查询官方缓存。已验签的不同内容也要交给发布服务记录冲突。
pub(crate) async fn evidence(item: &NixPathInfoItem, key: &str) -> Option<OfficialEvidence> {
    let expected = content(item).ok()?;
    let local = |signature: &str| OfficialEvidence {
        store_path: item.path.clone(),
        nar_hash: item.nar_hash.clone(),
        nar_size: item.nar_size,
        references: item.normalized_references(),
        signature: signature.to_owned(),
    };
    if let Some(signature) = official_signature(&expected, &item.signatures) {
        return Some(local(signature));
    }
    if !only_third_party(item, Some(key)) || item.is_ignored() {
        return None;
    }
    #[cfg(feature = "test-ghcr")]
    let base = {
        let port = Env::get("NIXCACHE_TEST_GHCR_PORT")?.parse::<u16>().ok()?;
        format!("http://127.0.0.1:{port}")
    };

    #[cfg(not(feature = "test-ghcr"))]
    let base = OFFICIAL.url.to_string();

    let client = Client::builder()
        .redirect(Policy::none())
        .retry(retry::never())
        .timeout(OFFICIAL.request_timeout)
        .build()
        .ok()?;
    let info = fetch(&client, &base, &item.store_hash()?).await?;
    if info.store_path != item.path {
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
        return Some(local(signature));
    }
    Some(OfficialEvidence {
        store_path: info.store_path.clone(),
        nar_hash: info.nar_hash.clone(),
        nar_size: info.nar_size,
        references: info.references.clone(),
        signature: signature.to_owned(),
    })
}

fn confirm(info: &NarInfo, item: &mut NixPathInfoItem) -> Result<bool, BuilderError> {
    // 先对官方内容验签，才能区分“无法确认”和“同一路径有两份不同内容”。
    if info.store_path != item.path {
        return Ok(false);
    }
    let Ok(message) = fingerprint(
        &info.store_path,
        &info.nar_hash,
        info.nar_size,
        &info.references,
    ) else {
        return Ok(false);
    };
    let Some(signature) = official_signature(&message, &info.signatures) else {
        return Ok(false);
    };
    if message != content(item)? {
        return Err(invalid(&format!(
            "official cache content conflict for {}",
            item.path
        )));
    }
    item.signatures.push(signature.to_owned());
    Ok(true)
}

pub(crate) async fn check(
    items: &mut [NixPathInfoItem],
    ctx: &NixArtifactFilterContext<'_>,
    probe: Option<&str>,
    enabled: bool,
) -> Result<OfficialChecks, BuilderError> {
    if !enabled {
        return Ok(OfficialChecks::default());
    }
    OFFICIAL.lookup(items, ctx, probe).await
}

impl OfficialCache<'_> {
    async fn lookup(
        &self,
        items: &mut [NixPathInfoItem],
        ctx: &NixArtifactFilterContext<'_>,
        probe: Option<&str>,
    ) -> Result<OfficialChecks, BuilderError> {
        let mut pending = BTreeMap::<StoreHash, Vec<_>>::new();
        for item in items {
            if item.is_ignored() || Some(item.path.as_str()) == probe {
                continue;
            }
            let hash = validate_store_path(&item.path)?;
            if !ctx.remote_cached_hashes.contains(&hash)
                && only_third_party(item, ctx.own_public_key)
            {
                pending.entry(hash).or_default().push(item);
            }
        }
        let mut stats = OfficialChecks {
            fallback: pending.len(),
            ..Default::default()
        };
        if pending.is_empty() {
            return Ok(stats);
        }
        // 创建独立的匿名客户端，禁用重定向和隐式重试，不复用 OCI 认证或代理回退配置。
        let deadline = Instant::now() + self.batch_timeout;
        let Ok(client) = Client::builder()
            .redirect(Policy::none())
            .retry(retry::never())
            .timeout(self.request_timeout)
            .build()
        else {
            warn!("无法初始化官方缓存查询，保留待上传路径");
            return Ok(stats);
        };
        let client = &client;
        let mut requests = stream::iter(pending)
            .map(|(hash, group)| {
                stats.queried += 1;
                async move { (fetch(client, self.url, &hash).await, group) }
            })
            .buffer_unordered(CONCURRENCY);
        // 超时后直接丢弃未完成的请求，已验签的结果仍保留，其余候选照常上传。
        while Instant::now() < deadline
            && let Ok(Some((response, group))) = timeout_at(deadline, requests.next()).await
        {
            let Some(info) = response else { continue };
            let mut matched = false;
            for item in group {
                matched |= confirm(&info, item)?;
            }
            if matched {
                stats.skipped += 1;
                stats.fallback -= 1;
            }
        }
        drop(requests);
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::*;
    use crate::nix::filter::NixArtifactFilter;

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

    fn context(cached: &HashSet<StoreHash>) -> NixArtifactFilterContext<'_> {
        NixArtifactFilterContext {
            own_public_key: Some("owner:public"),
            remote_cached_hashes: cached,
            trusted_upstream_prefixes: &[],
        }
    }

    #[tokio::test]
    async fn deduplicate_and_keep_only_the_verified_signature_for_offline_use() {
        let server = MockServer::start().await;
        let url = server.uri();
        let cache = OfficialCache {
            url: &url,
            ..OFFICIAL
        };
        let item = candidate();
        let hash = item.store_hash().unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/{hash}.narinfo")))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "Sig: cache.nixos.org-1:forged\n{BUN}\nSig: other:unused\n"
            )))
            .expect(1)
            .mount(&server)
            .await;
        let mut items = [item.clone(), item.clone()];
        let cached = HashSet::new();
        let ctx = NixArtifactFilterContext {
            trusted_upstream_prefixes: &["cache.nixos.org-1".into()],
            ..context(&cached)
        };
        assert_eq!(
            cache.lookup(&mut items, &ctx, None).await.unwrap(),
            OfficialChecks {
                queried: 1,
                skipped: 1,
                fallback: 0
            }
        );
        for enriched in items {
            assert_eq!(enriched.signatures[0], item.signatures[0]);
            assert_eq!(
                enriched.signatures[1..],
                NarInfo::parse(BUN).unwrap().signatures
            );
            let report = NixArtifactFilter::classify_and_filter(vec![enriched], &ctx);
            assert!(report.to_export.is_empty());
            assert_eq!(report.substituted_count, 1);
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("authorization"));
        assert!(requests[0].url.query().is_none());
    }

    #[tokio::test]
    async fn do_not_request_private_cached_official_ignored_or_probe_paths() {
        let server = MockServer::start().await;
        let url = server.uri();
        let cache = OfficialCache {
            url: &url,
            ..OFFICIAL
        };
        let mut items = vec![candidate(); 6];
        items[0].signatures.clear();
        let own = items[1].signatures[0].replace("third-party", "owner");
        items[1].signatures[0] = own.clone();
        items[2].signatures.push(own);
        items[3]
            .signatures
            .extend(NarInfo::parse(BUN).unwrap().signatures.clone());
        items[4].signatures.push("cache.nixos.org-1:forged".into());
        items[5].path.push_str(".drv");
        let empty = HashSet::new();
        let ctx = context(&empty);
        assert_eq!(
            cache.lookup(&mut items, &ctx, None).await.unwrap(),
            OfficialChecks::default()
        );
        let mut probe = [candidate()];
        let name = probe[0].path.clone();
        assert_eq!(
            cache.lookup(&mut probe, &ctx, Some(&name)).await.unwrap(),
            OfficialChecks::default()
        );
        let known = HashSet::from([probe[0].store_hash().unwrap()]);
        assert_eq!(
            cache
                .lookup(&mut probe, &context(&known), None)
                .await
                .unwrap(),
            OfficialChecks::default()
        );
        assert_eq!(
            check(&mut probe, &ctx, None, false).await.unwrap(),
            OfficialChecks::default()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn only_authenticated_conflicts_for_the_same_store_path_stop_capture() {
        let info = NarInfo::parse(BUN).unwrap();
        let mut item = candidate();
        item.nar_size += 1;
        assert!(confirm(&info, &mut item).is_err());
        item = candidate();
        item.references.clear();
        assert!(confirm(&info, &mut item).is_err());
        item = candidate();
        item.nar_hash = format!("sha256:{}", "0".repeat(52));
        assert!(confirm(&info, &mut item).is_err());
        item.path.push_str("-different");
        assert!(!confirm(&info, &mut item).unwrap());
        let mut forged = info;
        forged.nar_size += 1;
        assert!(!confirm(&forged, &mut candidate()).unwrap());
    }

    #[tokio::test]
    async fn unavailable_untrusted_and_oversize_responses_fall_back_without_redirects() {
        let server = MockServer::start().await;
        let url = server.uri();
        let cache = OfficialCache {
            url: &url,
            ..OFFICIAL
        };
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
            let mut items = [candidate()];
            let stats = cache
                .lookup(&mut items, &context(&HashSet::new()), None)
                .await
                .unwrap();
            assert_eq!(
                stats,
                OfficialChecks {
                    queried: 1,
                    skipped: 0,
                    fallback: 1
                }
            );
            assert_eq!(items[0], candidate());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), count);
    }

    #[tokio::test]
    async fn time_limits_leave_unchecked_candidates_for_upload() {
        let server = MockServer::start().await;
        let url = server.uri();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(BUN)
                    .set_delay(Duration::from_secs(2)),
            )
            .mount(&server)
            .await;
        // 用短预算分别触发单次和整批超时。整批测试的第九项应留在队列中。
        let short = Duration::from_millis(100);
        let cache = OfficialCache {
            url: &url,
            request_timeout: short,
            ..OFFICIAL
        };
        let cached = HashSet::new();
        let ctx = context(&cached);
        let stats = cache.lookup(&mut [candidate()], &ctx, None).await.unwrap();
        assert_eq!(
            stats,
            OfficialChecks {
                queried: 1,
                skipped: 0,
                fallback: 1
            }
        );
        let cache = OfficialCache {
            url: &url,
            batch_timeout: short,
            ..OFFICIAL
        };
        let mut items = (0..=CONCURRENCY)
            .map(|i| NixPathInfoItem {
                path: format!("/nix/store/{i:032}-item"),
                ..candidate()
            })
            .collect::<Vec<_>>();
        let stats = cache.lookup(&mut items, &ctx, None).await.unwrap();
        assert_eq!(
            stats,
            OfficialChecks {
                queried: CONCURRENCY,
                skipped: 0,
                fallback: CONCURRENCY + 1
            }
        );
    }
}
