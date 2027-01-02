use error2::prelude::*;

use crate::error::{challenge_error, oci_error, token_error, token_response_error};
#[cfg(nixcache_loom)]
pub mod sync;

#[cfg(not(nixcache_loom))]
mod sync;

use std::{
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use http::{HeaderMap, HeaderValue};
use nixcache_core::{Repository, json::from_slice, timestamp};
use serde::{Deserialize, Deserializer};
use sync::{FlightOutcome, FlightRegistry, Leader, Waiter};
use time::UtcDateTime;
use url::Url;

use crate::{
    auth::{BearerChallenge, BearerToken, RegistryCredentials},
    backend::{RegistryEndpoint, ghcr::PACKAGE_SUFFIX},
    error::{OciError, TokenError, TokenResponseError, TransportError},
    transport::OciTransport,
};

// 只传递可公开的失败类别和实际状态。原始来源保留在发起请求者的错误链中。
fn transport_outcome(error: &TransportError) -> FlightOutcome {
    use TransportError::*;
    match error {
        Timeout { .. } => FlightOutcome::Timeout(error.io_kind()),
        ConnectionFailed { .. } => FlightOutcome::Connection(error.io_kind()),
        Io { source, .. } => FlightOutcome::Io(source.kind()),
        HttpStatus { status, .. } | RequestStatus { status, .. } => {
            FlightOutcome::ExchangeFailed(*status)
        }
        LengthOverflow { .. }
        | RequestBudgetExhausted { .. }
        | InvalidUri { .. }
        | ContentLength { .. }
        | ResponseTooLarge { .. } => FlightOutcome::Failed,
    }
}

const MAX_TOKEN_RESPONSE_BYTES: u64 = 1 << 20;

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default, deserialize_with = "present")]
    token: Option<String>,
    #[serde(default, deserialize_with = "present")]
    access_token: Option<String>,
    #[serde(default, deserialize_with = "present")]
    expires_in: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "present")]
    issued_at: Option<String>,
}

// 字段省略时才可使用另一个令牌字段或默认有效期，显式 null 不合法。
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

// 保留双权限的请求顺序，使每种质询的请求与缓存身份一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Action {
    Pull,
    Push,
    PullPush,
    PushPull,
}

impl Action {
    fn scope(self, repo: &Repository) -> String {
        let verb = match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::PullPush => "pull,push",
            Self::PushPull => "push,pull",
        };
        format!("repository:{repo}/{PACKAGE_SUFFIX}:{verb}")
    }
}

/// 已绑定注册表、目标仓库和客户端权限的质询，同时用作并发请求和缓存的键。
#[must_use]
#[derive(Clone, PartialEq, Eq, Hash)]
struct ChallengeKey {
    realm: Url,
    service: String,
    repo: Repository,
    action: Action,
}

impl ChallengeKey {
    fn token_url(&self) -> Url {
        let mut url = self.realm.clone();
        url.query_pairs_mut()
            .append_pair("service", &self.service)
            .append_pair("scope", &self.action.scope(&self.repo));
        url
    }
}

/// OCI 注册表鉴权令牌管理器。
#[derive(Clone)]
pub struct TokenManager {
    endpoint: RegistryEndpoint,
    repo: Repository,
    credentials: RegistryCredentials,
    write_access: bool,
    flights: FlightRegistry,
    clock: Arc<dyn Clock>,
}

impl TokenManager {
    pub fn new(
        endpoint: &RegistryEndpoint,
        repo: &Repository,
        credentials: RegistryCredentials,
        write_access: bool,
    ) -> Self {
        Self::new_with_clock(
            endpoint,
            repo.clone(),
            credentials,
            write_access,
            Arc::new(SystemClock),
        )
    }

    fn new_with_clock(
        endpoint: &RegistryEndpoint,
        repo: Repository,
        credentials: RegistryCredentials,
        write_access: bool,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            endpoint: endpoint.clone(),
            repo,
            credentials,
            write_access,
            flights: FlightRegistry::new(),
            clock,
        }
    }

    pub(crate) fn repo(&self) -> &Repository {
        &self.repo
    }

    pub(crate) fn credentials(&self) -> &RegistryCredentials {
        &self.credentials
    }

    fn default_action(&self) -> Action {
        if self.write_access {
            Action::PullPush
        } else {
            Action::Pull
        }
    }

    pub(crate) fn default_scope(&self) -> String {
        self.default_action().scope(&self.repo)
    }

    pub(crate) fn default_service(&self) -> &str {
        self.endpoint.authority()
    }

    /// `None` 表示没有可直接使用的最近令牌，认证流程仍可按挑战取得新令牌。
    pub(crate) async fn cached_token(&self) -> Option<BearerToken> {
        self.flights.load_last(self.clock.now())
    }

    /// 按 Registry 返回的 challenge 获取 token，并以 realm/service/scope 隔离缓存。
    pub async fn get_token_for_challenge<T: OciTransport>(
        &self,
        transport: &T,
        challenge: &BearerChallenge,
    ) -> Result<BearerToken, OciError> {
        let key = self.bind(challenge).attach()?;
        self.get_token_for_key(transport, key).await.attach()
    }

    /// 使当前 challenge 的 token 失效，并只获取新一代请求的 token。
    pub async fn refresh_token<T: OciTransport>(
        &self,
        transport: &T,
        challenge: &BearerChallenge,
    ) -> Result<BearerToken, OciError> {
        let key = self.bind(challenge).attach()?;
        self.flights.invalidate(key.clone());
        self.get_token_for_key(transport, key).await.attach()
    }

    fn bind(&self, challenge: &BearerChallenge) -> Result<ChallengeKey, OciError> {
        let realm = challenge.realm().to_string();
        if !self.endpoint.same_origin(&realm) {
            return Err(challenge_error::ForeignRealm2
                .build()
                .context(oci_error::AuthChallengeInvalid2));
        }
        let realm = Url::parse(&realm)
            .context(challenge_error::RealmUrl2)
            .context(oci_error::AuthChallengeInvalid2)?;
        // 已有查询不得另行指定服务或权限，检查时先解码参数名。
        if realm.query_pairs().any(|(name, _)| {
            name.eq_ignore_ascii_case("scope") || name.eq_ignore_ascii_case("service")
        }) {
            return Err(challenge_error::Scope2
                .build()
                .context(oci_error::AuthChallengeInvalid2));
        }
        let action = match challenge.scope() {
            None => self.default_action(),
            Some(scope) => {
                let target = format!("repository:{}/{PACKAGE_SUFFIX}:", self.repo);
                match scope.strip_prefix(&target) {
                    Some("pull") => Action::Pull,
                    Some("push") if self.write_access => Action::Push,
                    Some("pull,push") if self.write_access => Action::PullPush,
                    Some("push,pull") if self.write_access => Action::PushPull,
                    _ => {
                        return Err(challenge_error::Scope2
                            .build()
                            .context(oci_error::AuthChallengeInvalid2));
                    }
                }
            }
        };
        let service = challenge
            .service()
            .unwrap_or_else(|| self.default_service())
            .to_owned();
        Ok(ChallengeKey {
            realm,
            service,
            repo: self.repo.clone(),
            action,
        })
    }

    async fn get_token_for_key<T: OciTransport>(
        &self,
        transport: &T,
        key: ChallengeKey,
    ) -> Result<BearerToken, OciError> {
        loop {
            if let Some(token) = self.flights.load(&key, self.clock.now()) {
                return Ok(token);
            }

            match self.flights.acquire(key.clone()) {
                Leader(leader) => {
                    // acquire 已经在同一个同步临界区内创建了 Guard；这里之后的每个 await
                    // 都受 Guard 保护，包括这个必要的二次缓存检查。
                    if let Some(token) = self.flights.load(&key, self.clock.now()) {
                        leader.finish(FlightOutcome::Succeeded);
                        return Ok(token);
                    }

                    match self.fetch_token_network(transport, &key).await.attach() {
                        Ok((token, ttl)) => {
                            let Some(expires_at) = self.clock.now().checked_add(ttl) else {
                                leader.finish(FlightOutcome::Failed);
                                return Err(token_response_error::Lifetime2
                                    .build()
                                    .context(token_error::InvalidResponse2 {
                                        realm: key.realm.to_string(),
                                    })
                                    .context(oci_error::Token2));
                            };
                            if self.flights.store_if_current(
                                key.clone(),
                                leader.generation(),
                                token.clone(),
                                expires_at,
                            ) {
                                leader.finish(FlightOutcome::Succeeded);
                                return Ok(token);
                            }
                            // invalidate/refresh 已经推进了 generation；旧结果不能回填或
                            // 满足当前请求，丢弃后重新读取当前状态。
                            leader.finish(FlightOutcome::Cancelled);
                        }
                        Err(error) => {
                            // 一次交换的所有等待者使用同一传输裁定，不共享令牌、响应正文或认证头。
                            let outcome = match &error {
                                OciError::Token {
                                    source: TokenError::ExchangeFailed { status, .. },
                                    ..
                                } => FlightOutcome::ExchangeFailed(*status),
                                OciError::Transport { source, .. } => transport_outcome(source),
                                _ => FlightOutcome::Failed,
                            };
                            leader.finish(outcome);
                            return Err(error);
                        }
                    }
                }
                Waiter(waiter) => match waiter.wait().await {
                    FlightOutcome::Succeeded | FlightOutcome::Cancelled => continue,
                    FlightOutcome::ExchangeFailed(status) => {
                        return Err(token_error::ExchangeFailed2 {
                            realm: key.realm.to_string(),
                            status,
                        }
                        .build()
                        .context(oci_error::Token2));
                    }
                    FlightOutcome::Timeout(kind) => {
                        return Err(token_error::FlightTimeout2 { kind }
                            .build()
                            .context(oci_error::Token2));
                    }
                    FlightOutcome::Connection(kind) => {
                        return Err(token_error::FlightConnection2 { kind }
                            .build()
                            .context(oci_error::Token2));
                    }
                    FlightOutcome::Io(kind) => {
                        return Err(token_error::FlightIo2 { kind }
                            .build()
                            .context(oci_error::Token2));
                    }
                    FlightOutcome::Failed => {
                        return Err(token_error::FlightFailed2
                            .build()
                            .context(oci_error::Token2));
                    }
                },
            }
        }
    }

    /// 基于调用方已获得的 Bearer challenge 获取 token。
    pub async fn get_token<T: OciTransport>(
        &self,
        transport: &T,
        challenge: &BearerChallenge,
    ) -> Result<BearerToken, OciError> {
        self.get_token_for_challenge(transport, challenge)
            .await
            .attach()
    }

    async fn fetch_token_network<T: OciTransport>(
        &self,
        transport: &T,
        key: &ChallengeKey,
    ) -> Result<(BearerToken, Duration), OciError> {
        let token_url = key.token_url();
        let mut headers = HeaderMap::new();
        if let Some(secret) = self.credentials.secret() {
            let username = self.credentials.username().unwrap_or("token");
            let auth_str = format!("{}:{}", username, secret);
            let b64 = STANDARD.encode(auth_str);
            let mut auth = HeaderValue::from_str(&format!("Basic {}", b64)).map_err(|source| {
                source
                    .context(challenge_error::Basic2)
                    .context(oci_error::AuthChallengeInvalid2)
            })?;
            auth.set_sensitive(true);
            headers.insert("Authorization", auth);
        }

        let (status, _response_headers, bytes) = transport
            .get(token_url.as_str(), headers, MAX_TOKEN_RESPONSE_BYTES)
            .await
            .context(oci_error::Transport2)?;
        if !status.is_success() {
            return Err(token_error::ExchangeFailed2 {
                realm: key.realm.to_string(),
                status,
            }
            .build()
            .context(oci_error::Token2));
        }

        let invalid = |details: TokenResponseError| {
            details
                .context(token_error::InvalidResponse2 {
                    realm: key.realm.to_string(),
                })
                .context(oci_error::Token2)
        };
        let response: TokenResponse = from_slice(&bytes)
            .map_err(|source| invalid(source.context(token_response_error::Json2)))?;
        let token = match (response.token, response.access_token) {
            (Some(left), Some(right)) if left != right => {
                return Err(invalid(token_response_error::Conflict2.build()));
            }
            (Some(token), _) | (None, Some(token)) if !token.trim().is_empty() => token,
            (Some(_), _) | (None, _) => return Err(invalid(token_response_error::Empty2.build())),
        };
        let token = BearerToken::parse(&token).map_err(invalid)?;
        // 未声明有效期时沿用客户端 5 分钟上限，预留 30 秒刷新窗口。
        let lifetime_secs = response.expires_in.map_or(300, NonZeroU64::get);
        let elapsed_secs = match response.issued_at {
            None => 0,
            Some(raw) => {
                let issued_at = timestamp::parse(&raw)
                    .ok_or_else(|| invalid(token_response_error::IssuedAt2.build()))?;
                // 允许签发方的时钟略快，未来签发时间按已过零秒计算。
                let now = UtcDateTime::now().unix_timestamp_nanos();
                let elapsed = now.saturating_sub(issued_at.unix_timestamp_nanos()).max(0);
                u64::try_from(elapsed.div_euclid(1_000_000_000))
                    .map_err(|_| invalid(token_response_error::IssuedAt2.build()))?
            }
        };
        let lifetime = Duration::from_secs(lifetime_secs.saturating_sub(elapsed_secs).max(1));
        let skew = lifetime.min(Duration::from_secs(30));
        let ttl = lifetime.saturating_sub(skew).max(Duration::from_secs(1));
        Ok((token, ttl))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex, atomic::Ordering},
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use http::{HeaderMap, StatusCode};

    use super::{OciError, TokenError, TokenManager, TransportError};
    use crate::error::transport_error;
    use crate::{
        RegistryCredentials,
        auth::BearerChallenge,
        backend::RegistryEndpoint,
        mock::{MockResponse, MockRouterTransport, MockTokenGate},
    };
    use error2::prelude::*;
    use std::io::{Error as IoError, ErrorKind};

    #[derive(Clone)]
    struct FakeClock {
        now: Arc<Mutex<Instant>>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(Instant::now())),
            }
        }

        fn advance(&self, duration: Duration) {
            let mut now = self
                .now
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *now = now.checked_add(duration).expect("测试时钟");
        }
    }

    impl super::Clock for FakeClock {
        fn now(&self) -> Instant {
            *self
                .now
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    fn test_challenge() -> BearerChallenge {
        BearerChallenge::new(
            "https://ghcr.io/token",
            Some("ghcr.io".to_string()),
            Some("repository:test/repo/nix-cache:pull".to_string()),
        )
        .unwrap()
    }

    fn make_test_transport() -> MockRouterTransport {
        let transport = MockRouterTransport::default();
        transport.add_route(
            "GET",
            "/token",
            MockResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(r#"{"token": "singleflight-jwt-token"}"#),
            },
        );
        transport
    }

    fn test_endpoint() -> RegistryEndpoint {
        RegistryEndpoint::parse("ghcr.io").unwrap()
    }

    #[tokio::test]
    async fn test_token_manager_singleflight_concurrent_storm() {
        let transport = Arc::new(make_test_transport());
        let token_mgr = Arc::new(TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        ));

        let mut handles = Vec::new();
        for _ in 0..50 {
            let mgr = token_mgr.clone();
            let tr = transport.clone();
            handles.push(tokio::spawn(async move {
                mgr.get_token(&*tr, &test_challenge()).await
            }));
        }

        let mut tokens = Vec::new();
        for h in handles {
            let res = h.await.unwrap();
            assert!(res.is_ok());
            tokens.push(res.unwrap());
        }

        // 验证 1: 50 个高并发请求下，网络 token fetch 仅仅发生了 1 次（CAS 完美单飞）
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);

        // 验证 2: 所有 50 个协程获取到的 Token 必定一致且正确
        for tok in &tokens {
            assert_eq!(tok.authorization(), "Bearer singleflight-jwt-token");
        }
    }

    #[tokio::test]
    async fn test_token_manager_fast_path_cache_and_double_check() {
        let transport = make_test_transport();
        let token_mgr = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            true,
        );

        // 第一次调用：执行网络 Fetch
        let t1 = token_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();
        assert_eq!(t1.authorization(), "Bearer singleflight-jwt-token");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);

        // 第二次调用：0 锁快路径原子快照直接返回（网络调用次数依然为 1）
        let t2 = token_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();
        assert_eq!(t2.authorization(), "Bearer singleflight-jwt-token");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_token_manager_failure_recovery_and_liveness() {
        let transport = MockRouterTransport::default();
        transport.add_route(
            "GET",
            "/token",
            MockResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                headers: HeaderMap::new(),
                body: Bytes::new(),
            },
        );

        let token_mgr = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("fallback_token").unwrap(),
            false,
        );

        // 首次调用网络失败时直接返回错误，不把长期凭据冒充成 Bearer token。
        assert!(
            token_mgr
                .get_token(&transport, &test_challenge())
                .await
                .is_err()
        );

        // 路由恢复正常
        transport.add_route(
            "GET",
            "/token",
            MockResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(r#"{"token": "recovered-token"}"#),
            },
        );

        // 随后的请求能够重新竞选 Leader 并成功获取新 Token
        let t2 = token_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();
        assert_eq!(t2.authorization(), "Bearer recovered-token");
    }

    #[tokio::test]
    async fn test_token_manager_error_wakes_waiter_and_allows_retry() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::FORBIDDEN,
        ] {
            shared_failure(Some(status)).await;
        }
        shared_failure(None).await;
    }

    async fn shared_failure(status: Option<StatusCode>) {
        let transport = Arc::new(MockRouterTransport::default());
        if let Some(status) = status {
            transport.add_token_response(MockResponse {
                status,
                headers: HeaderMap::new(),
                body: Bytes::new(),
            });
        } else {
            transport.add_token_error(
                IoError::from(ErrorKind::ConnectionReset).context(transport_error::Io2),
            );
        }
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(r#"{"token":"recovered-after-error","expires_in":300}"#),
        });
        let gate = MockTokenGate::new();
        transport.set_token_gate(gate.clone());
        let token_mgr = Arc::new(TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        ));

        let leader = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        gate.wait_until_entered().await;
        let waiter = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        tokio::task::yield_now().await;
        gate.release();

        let primary = leader.await.expect("leader task must not panic");
        let waiter_result = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must be woken by failed flight")
            .expect("waiter task must not panic");
        if let Some(status) = status {
            for result in [primary, waiter_result] {
                assert!(matches!(result, Err(OciError::Token {
                source: TokenError::ExchangeFailed { status: actual, .. }, ..
            }) if status == actual));
            }
        } else {
            assert!(
                matches!(primary,Err(OciError::Transport{source: TransportError::Io{source,..},..}) if source.kind()==ErrorKind::ConnectionReset)
            );
            assert!(matches!(
                waiter_result,
                Err(OciError::Token {
                    source: TokenError::FlightIo {
                        kind: ErrorKind::ConnectionReset,
                        ..
                    },
                    ..
                })
            ));
        }

        let recovered = token_mgr
            .get_token(&*transport, &test_challenge())
            .await
            .expect("next request must be able to create a new flight");
        assert_eq!(recovered.authorization(), "Bearer recovered-after-error");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_token_manager_leader_abort_releases_waiters() {
        let transport = Arc::new(make_test_transport());
        let gate = MockTokenGate::new();
        transport.set_token_gate(gate.clone());
        let token_mgr = Arc::new(TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        ));

        let leader = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        gate.wait_until_entered().await;

        let waiter = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        tokio::task::yield_now().await;
        leader.abort();
        gate.release();
        assert!(leader.await.is_err());

        let result = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must not remain blocked")
            .expect("waiter task must not panic")
            .expect("waiter must recover after leader cancellation");
        assert_eq!(result.authorization(), "Bearer singleflight-jwt-token");
    }

    #[tokio::test]
    async fn test_token_manager_leader_panic_releases_flight() {
        let transport = make_test_transport();
        transport.set_panic_on_token(true);
        let token_mgr = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        );

        let task = {
            let mgr = token_mgr.clone();
            let tr = transport.clone();
            tokio::spawn(async move { mgr.get_token(&tr, &test_challenge()).await })
        };
        assert!(task.await.is_err(), "panic must be isolated to leader task");

        transport.set_panic_on_token(false);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            token_mgr.get_token(&transport, &test_challenge()),
        )
        .await
        .expect("post-panic request must not remain blocked")
        .expect("post-panic request must recover");
        assert_eq!(result.authorization(), "Bearer singleflight-jwt-token");
    }

    #[tokio::test]
    async fn test_token_manager_waiter_abort_does_not_release_leader() {
        let transport = Arc::new(make_test_transport());
        let gate = MockTokenGate::new();
        transport.set_token_gate(gate.clone());
        let token_mgr = Arc::new(TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        ));

        let leader = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        gate.wait_until_entered().await;

        let waiter = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        let mut waiter = waiter;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiter)
                .await
                .is_err()
        );
        waiter.abort();

        gate.release();
        let result = tokio::time::timeout(Duration::from_secs(2), leader)
            .await
            .expect("leader must finish")
            .expect("leader task must not panic")
            .expect("leader must retain ownership after waiter cancellation");
        assert_eq!(result.authorization(), "Bearer singleflight-jwt-token");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rejects_invalid_tokens_dates_and_duplicate_fields() {
        let manager = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::anonymous(),
            false,
        );
        for raw in [
            r#"{"token":"one","token":"one"}"#,
            r#"{"token":"one","access_token":"two"}"#,
            r#"{"token":"one","access_token":null}"#,
            r#"{"token":null,"access_token":"two"}"#,
            r#"{"token":"one","expires_in":null}"#,
            r#"{"token":"one","issued_at":null}"#,
            r#"{"token":" "}"#,
            r#"{"token":"one","expires_in":0}"#,
            r#"{"token":"one","expires_in":18446744073709551615}"#,
            r#"{"token":"one","issued_at":"invalid"}"#,
            r#"{"token":"one\ntwo"}"#,
        ] {
            let transport = MockRouterTransport::default();
            transport.add_token_response(MockResponse {
                status: StatusCode::OK,
                body: Bytes::from_static(raw.as_bytes()),
                ..Default::default()
            });
            assert!(
                manager
                    .get_token(&transport, &test_challenge())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn issued_at_reduces_ttl_without_extending_it_for_clock_skew() {
        let manager = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        );
        for (issued_at, expected) in [
            ("2000-01-01T08:00:00.100+08:00", 1),
            ("2100-01-01T00:00:00Z", 270),
        ] {
            let transport = MockRouterTransport::default();
            transport.add_token_response(MockResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(format!(
                    r#"{{"token":"example","expires_in":300,"issued_at":"{issued_at}"}}"#
                )),
            });
            let (_, ttl) = manager
                .fetch_token_network(&transport, &manager.bind(&test_challenge()).unwrap())
                .await
                .unwrap();
            // 已过期的令牌最少保留 1 秒，其余最多保留 300 秒减去 30 秒提前失效窗口。
            assert_eq!(ttl, Duration::from_secs(expected));
        }
    }

    #[tokio::test]
    async fn test_token_manager_ttl_expires_with_fake_clock() {
        let transport = MockRouterTransport::default();
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(r#"{"token":"before-expiry","expires_in":300}"#),
        });
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(r#"{"token":"after-expiry","expires_in":300}"#),
        });
        let clock = Arc::new(FakeClock::new());
        let token_mgr = TokenManager::new_with_clock(
            &test_endpoint(),
            "test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
            clock.clone(),
        );

        let first = token_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();
        assert_eq!(first.authorization(), "Bearer before-expiry");
        assert_eq!(
            token_mgr.cached_token().await.unwrap().authorization(),
            "Bearer before-expiry"
        );

        // expires_in=300 减去 30 秒提前失效窗口后，TTL 为 270 秒。
        clock.advance(Duration::from_secs(270));
        let second = token_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();
        assert_eq!(second.authorization(), "Bearer after-expiry");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_refresh_token_does_not_return_old_generation() {
        let transport = Arc::new(MockRouterTransport::default());
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(r#"{"token":"old-generation","expires_in":300}"#),
        });
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(r#"{"token":"new-generation","expires_in":300}"#),
        });
        let gate = MockTokenGate::new();
        transport.set_token_gate(gate.clone());
        let token_mgr = Arc::new(TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("secret_tok").unwrap(),
            false,
        ));

        let initial = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.get_token(&*tr, &test_challenge()).await })
        };
        gate.wait_until_entered().await;

        let refresh = {
            let mgr = Arc::clone(&token_mgr);
            let tr = Arc::clone(&transport);
            tokio::spawn(async move { mgr.refresh_token(&*tr, &test_challenge()).await })
        };
        tokio::task::yield_now().await;
        gate.release();

        let refreshed = tokio::time::timeout(Duration::from_secs(2), refresh)
            .await
            .expect("refresh must not remain blocked")
            .expect("refresh task must not panic")
            .expect("refresh must succeed");
        assert_eq!(refreshed.authorization(), "Bearer new-generation");
        let initial = initial.await.expect("initial task must not panic").unwrap();
        assert_eq!(initial.authorization(), "Bearer new-generation");
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn read_challenge_cannot_request_write_or_another_package() {
        let transport = make_test_transport();
        let manager = TokenManager::new(
            &test_endpoint(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("token").unwrap(),
            false,
        );
        for scope in [
            "repository:test/repo/nix-cache:pull,push",
            "repository:test/other/nix-cache:pull",
            "repository:test/repo/nix-cache:pull repository:test/other:push",
        ] {
            let challenge =
                BearerChallenge::new("https://ghcr.io/token", None, Some(scope.to_owned()))
                    .unwrap();
            assert!(manager.get_token(&transport, &challenge).await.is_err());
            assert!(manager.refresh_token(&transport, &challenge).await.is_err());
        }
        let injected = BearerChallenge::new(
            "https://ghcr.io/token?%73cope=repository:test/repo/nix-cache:push",
            None,
            None,
        )
        .unwrap();
        assert!(manager.get_token(&transport, &injected).await.is_err());
        assert!(transport.request_urls.is_empty());
    }

    #[tokio::test]
    async fn test_token_manager_scope_and_write_access() {
        let transport = make_test_transport();
        let ghcr_endpoint = RegistryEndpoint::parse("ghcr.io").unwrap();
        let write_mgr = TokenManager::new(
            &ghcr_endpoint,
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("token").unwrap(),
            true,
        );
        let read_mgr = TokenManager::new(
            &ghcr_endpoint,
            &"test/repo".parse().unwrap(),
            RegistryCredentials::new("token").unwrap(),
            false,
        );

        let write = BearerChallenge::new(
            "https://ghcr.io/token",
            None,
            Some(write_mgr.default_scope()),
        )
        .unwrap();
        let t_write = write_mgr.get_token(&transport, &write).await.unwrap();
        let t_read = read_mgr
            .get_token(&transport, &test_challenge())
            .await
            .unwrap();

        assert_eq!(t_write.authorization(), "Bearer singleflight-jwt-token");
        assert_eq!(t_read.authorization(), "Bearer singleflight-jwt-token");
    }

    #[test]
    fn request_and_cache_use_the_same_grant() {
        let manager = TokenManager::new(
            &RegistryEndpoint::parse("ghcr.io").unwrap(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
        );
        let challenge =
            |scope| BearerChallenge::new("https://ghcr.io/token?x=1", None, scope).unwrap();
        let key = manager.bind(&challenge(None)).unwrap();
        assert!(
            key == manager
                .bind(&challenge(Some(manager.default_scope())))
                .unwrap()
        );
        assert_eq!(
            key.token_url().as_str(),
            "https://ghcr.io/token?x=1&service=ghcr.io&scope=repository%3Atest%2Frepo%2Fnix-cache%3Apull%2Cpush"
        );
        let reversed = manager
            .bind(&challenge(Some(
                "repository:test/repo/nix-cache:push,pull".into(),
            )))
            .unwrap();
        assert!(key != reversed);
        assert!(reversed.token_url().as_str().ends_with("push%2Cpull"));
        let bad = BearerChallenge::new("https://ghcr.io/token?%53CoPe=x", None, None).unwrap();
        assert!(manager.bind(&bad).is_err());
    }

    #[test]
    fn repository_named_nix_cache_still_has_a_package_suffix() {
        let endpoint = RegistryEndpoint::parse("ghcr.io").unwrap();
        let manager = TokenManager::new(
            &endpoint,
            &"team/nix-cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
        );
        assert_eq!(manager.default_service(), "ghcr.io");
        assert_eq!(
            manager.default_scope(),
            "repository:team/nix-cache/nix-cache:pull,push"
        );
    }
}
