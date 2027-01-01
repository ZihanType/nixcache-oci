//! Token single-flight 的代际状态机和同步适配器。
//!
//! 该模块只传播 flight 的完成状态。token 永远只从带有当前 generation
//! 且未过期的 cache 读取，通知本身不保存也不携带 token。

use crate::BearerToken;
use http::{StatusCode, Uri};
use std::{collections::HashMap, io::ErrorKind, time::Instant};

#[cfg(not(nixcache_loom))]
use std::sync::{Arc as SharedArc, Mutex as StateMutex, MutexGuard};
#[cfg(not(nixcache_loom))]
use tokio::sync::Notify;

#[cfg(nixcache_loom)]
use loom::sync::{Arc as SharedArc, Condvar, Mutex as StateMutex, MutexGuard};
#[cfg(nixcache_loom)]
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ChallengeKey {
    pub(super) realm: Uri,
    pub(super) service: String,
    pub(super) scope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FlightOutcome {
    Succeeded,
    ExchangeFailed(StatusCode),
    Timeout(Option<ErrorKind>),
    Connection(Option<ErrorKind>),
    Io(ErrorKind),
    Failed,
    Cancelled,
}

// 代际仅需判断是否相同。旧请求持有旧标记时，新标记的身份不会被复用，
// 避免数字序号在饱和后允许旧请求写回。
#[derive(Clone, Debug)]
pub struct Generation(SharedArc<()>);

impl Default for Generation {
    fn default() -> Self {
        Self(SharedArc::new(()))
    }
}

impl PartialEq for Generation {
    fn eq(&self, other: &Self) -> bool {
        SharedArc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Generation {}

#[derive(Clone, Debug)]
pub(super) struct CachedToken {
    pub(super) token: BearerToken,
    pub(super) generation: Generation,
    pub(super) expires_at: Instant,
}

pub(super) enum Acquire {
    Leader(LeaderGuard),
    Waiter(FlightWaiter),
}

struct FlightState {
    outcome: Option<FlightOutcome>,
}

#[cfg(not(nixcache_loom))]
struct Flight {
    state: StateMutex<FlightState>,
    notify: Notify,
}

#[cfg(nixcache_loom)]
struct Flight {
    channel: SharedArc<(StateMutex<FlightState>, Condvar)>,
}

impl Flight {
    #[cfg(not(nixcache_loom))]
    fn new() -> Self {
        Self {
            state: StateMutex::new(FlightState { outcome: None }),
            notify: Notify::new(),
        }
    }

    #[cfg(nixcache_loom)]
    fn new() -> Self {
        Self {
            channel: SharedArc::new((
                StateMutex::new(FlightState { outcome: None }),
                Condvar::new(),
            )),
        }
    }

    #[cfg(not(nixcache_loom))]
    fn state(&self) -> MutexGuard<'_, FlightState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(nixcache_loom)]
    fn state(&self) -> MutexGuard<'_, FlightState> {
        self.channel.0.lock().unwrap()
    }

    /// `None` 表示本次令牌请求还没有完成，等待者需要继续等待。
    fn outcome(&self) -> Option<FlightOutcome> {
        self.state().outcome
    }

    fn complete(&self, outcome: FlightOutcome) {
        #[cfg(not(nixcache_loom))]
        {
            let changed = {
                let mut state = self.state();
                if state.outcome.is_none() {
                    state.outcome = Some(outcome);
                    true
                } else {
                    false
                }
            };
            if changed {
                self.notify.notify_waiters();
            }
        }

        #[cfg(nixcache_loom)]
        {
            let mut state = self.state();
            if state.outcome.is_none() {
                state.outcome = Some(outcome);
                self.channel.1.notify_all();
            }
        }
    }

    #[cfg(not(nixcache_loom))]
    async fn wait(&self) -> FlightOutcome {
        let notified = self.notify.notified();
        let mut notified = std::pin::pin!(notified);
        notified.as_mut().enable();
        if let Some(outcome) = self.outcome() {
            return outcome;
        }
        notified.await;
        self.outcome().unwrap_or(FlightOutcome::Cancelled)
    }

    #[cfg(nixcache_loom)]
    async fn wait(&self) -> FlightOutcome {
        let mut state = self.state();
        while state.outcome.is_none() {
            state = self.channel.1.wait(state).unwrap();
        }
        state.outcome.unwrap_or(FlightOutcome::Cancelled)
    }
}

#[derive(Clone)]
pub(super) struct FlightRegistry {
    inner: SharedArc<StateMutex<RegistryState>>,
}

struct RegistryState {
    cache: HashMap<ChallengeKey, CachedToken>,
    flights: HashMap<ChallengeKey, SharedArc<Flight>>,
    generations: HashMap<ChallengeKey, Generation>,
    last_key: Option<ChallengeKey>,
}

impl FlightRegistry {
    pub(super) fn new() -> Self {
        Self {
            inner: SharedArc::new(StateMutex::new(RegistryState {
                cache: HashMap::new(),
                flights: HashMap::new(),
                generations: HashMap::new(),
                last_key: None,
            })),
        }
    }

    #[cfg(not(nixcache_loom))]
    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(nixcache_loom)]
    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.inner.lock().unwrap()
    }

    /// `None` 表示当前代际没有仍有效的令牌，调用方可以发起或等待交换。
    pub(super) fn load(&self, key: &ChallengeKey, now: Instant) -> Option<BearerToken> {
        let mut state = self.state();
        let generation = state.generations.get(key);
        let valid = state
            .cache
            .get(key)
            .is_some_and(|entry| Some(&entry.generation) == generation && entry.expires_at > now);
        if valid {
            return state.cache.get(key).map(|entry| entry.token.clone());
        }
        state.cache.remove(key);
        None
    }

    /// `None` 表示最近使用的范围内没有可用令牌，不能直接复用认证结果。
    pub(super) fn load_last(&self, now: Instant) -> Option<BearerToken> {
        let mut state = self.state();
        let key = state.last_key.clone()?;
        let generation = state.generations.get(&key);
        let valid = state
            .cache
            .get(&key)
            .is_some_and(|entry| Some(&entry.generation) == generation && entry.expires_at > now);
        if valid {
            return state.cache.get(&key).map(|entry| entry.token.clone());
        }
        state.cache.remove(&key);
        None
    }

    pub(super) fn acquire(&self, key: ChallengeKey) -> Acquire {
        let mut state = self.state();
        let generation = state.generations.entry(key.clone()).or_default().clone();
        if let Some(flight) = state.flights.get(&key) {
            return Acquire::Waiter(FlightWaiter {
                flight: SharedArc::clone(flight),
            });
        }

        let flight = SharedArc::new(Flight::new());
        state.flights.insert(key.clone(), SharedArc::clone(&flight));
        Acquire::Leader(LeaderGuard {
            registry: self.clone(),
            key: Some(key),
            generation,
            flight,
        })
    }

    pub(super) fn store_if_current(
        &self,
        key: ChallengeKey,
        generation: Generation,
        token: BearerToken,
        expires_at: Instant,
    ) -> bool {
        let mut state = self.state();
        let current_generation = state.generations.get(&key);
        if current_generation != Some(&generation) {
            return false;
        }
        state.cache.insert(
            key.clone(),
            CachedToken {
                token,
                generation,
                expires_at,
            },
        );
        state.last_key = Some(key);
        true
    }

    pub(super) fn invalidate(&self, key: ChallengeKey) {
        let flight = {
            let mut state = self.state();
            state.generations.remove(&key);
            state.cache.remove(&key);
            state.flights.remove(&key)
        };
        if let Some(flight) = flight {
            flight.complete(FlightOutcome::Cancelled);
        }
    }

    fn finish(
        &self,
        key: ChallengeKey,
        generation: &Generation,
        flight: &SharedArc<Flight>,
        outcome: FlightOutcome,
    ) {
        let remove = {
            let mut state = self.state();
            let same_flight = state
                .flights
                .get(&key)
                .is_some_and(|current| SharedArc::ptr_eq(current, flight));
            let same_generation = state.generations.get(&key) == Some(generation);
            same_flight && same_generation && state.flights.remove(&key).is_some()
        };
        if remove || flight.outcome().is_none() {
            flight.complete(outcome);
        }
    }
}

pub(super) struct FlightWaiter {
    flight: SharedArc<Flight>,
}

impl FlightWaiter {
    pub(super) async fn wait(self) -> FlightOutcome {
        self.flight.wait().await
    }
}

pub(super) struct LeaderGuard {
    registry: FlightRegistry,
    key: Option<ChallengeKey>,
    generation: Generation,
    flight: SharedArc<Flight>,
}

impl LeaderGuard {
    pub(super) fn generation(&self) -> Generation {
        self.generation.clone()
    }

    pub(super) fn finish(mut self, outcome: FlightOutcome) {
        self.finish_inner(outcome);
    }

    fn finish_inner(&mut self, outcome: FlightOutcome) {
        let Some(key) = self.key.take() else {
            return;
        };
        self.registry
            .finish(key, &self.generation, &self.flight, outcome);
    }
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        self.finish_inner(FlightOutcome::Cancelled);
    }
}

pub(super) use Acquire::{Leader, Waiter};

#[cfg(nixcache_loom)]
#[doc(hidden)]
#[derive(Clone)]
pub struct LoomTestRegistry {
    registry: FlightRegistry,
    key: ChallengeKey,
    base: Instant,
    tick: SharedArc<StateMutex<u64>>,
}

#[cfg(nixcache_loom)]
impl LoomTestRegistry {
    pub fn new() -> Self {
        Self {
            registry: FlightRegistry::new(),
            key: ChallengeKey {
                realm: "https://auth.example.test/token".parse().unwrap(),
                service: "registry.example.test".to_string(),
                scope: "repository:test/repo:pull".to_string(),
            },
            base: Instant::now(),
            tick: SharedArc::new(StateMutex::new(0)),
        }
    }

    pub fn acquire(&self) -> LoomTestAcquire {
        match self.registry.acquire(self.key.clone()) {
            Acquire::Leader(leader) => LoomTestAcquire::Leader(LoomTestLeader { leader }),
            Acquire::Waiter(_) => LoomTestAcquire::Waiter,
        }
    }

    pub fn invalidate(&self) {
        self.registry.invalidate(self.key.clone());
    }

    pub fn advance(&self, ticks: u64) {
        let mut tick = self.tick.lock().unwrap();
        *tick = tick.checked_add(ticks).expect("测试时钟");
    }

    /// `None` 表示并发模型当前代际没有可用令牌，测试继续模拟获取流程。
    pub fn load(&self) -> Option<BearerToken> {
        self.registry.load(&self.key, self.now())
    }

    fn now(&self) -> Instant {
        let tick = *self.tick.lock().unwrap();
        self.base.checked_add(Duration::from_millis(tick)).unwrap()
    }

    fn store(&self, generation: Generation, token: &str, ttl_ticks: u64) -> bool {
        self.registry.store_if_current(
            self.key.clone(),
            generation,
            BearerToken::parse(token).unwrap(),
            self.now()
                .checked_add(Duration::from_millis(ttl_ticks))
                .unwrap(),
        )
    }
}

#[cfg(nixcache_loom)]
#[doc(hidden)]
pub enum LoomTestAcquire {
    Leader(LoomTestLeader),
    Waiter,
}

#[cfg(nixcache_loom)]
#[doc(hidden)]
pub struct LoomTestLeader {
    leader: LeaderGuard,
}

#[cfg(nixcache_loom)]
impl LoomTestLeader {
    pub fn generation(&self) -> Generation {
        self.leader.generation()
    }

    pub fn store(&self, registry: &LoomTestRegistry, token: &str, ttl_ticks: u64) -> bool {
        registry.store(self.generation(), token, ttl_ticks)
    }

    pub fn finish(self) {
        self.leader.finish(FlightOutcome::Succeeded);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Acquire, BearerToken, CachedToken, ChallengeKey, FlightOutcome, FlightRegistry};

    fn key(scope: &str) -> ChallengeKey {
        ChallengeKey {
            realm: "https://auth.example.test/token".parse().unwrap(),
            service: "registry.example.test".to_string(),
            scope: scope.to_string(),
        }
    }

    #[test]
    fn stale_generation_cannot_overwrite_current_cache() {
        let registry = FlightRegistry::new();
        let key = key("pull");
        let now = Instant::now();
        let leader = match registry.acquire(key.clone()) {
            Acquire::Leader(leader) => leader,
            Acquire::Waiter(_) => panic!("first caller must be leader"),
        };
        registry.invalidate(key.clone());
        assert!(!registry.store_if_current(
            key,
            leader.generation(),
            BearerToken::parse("old").unwrap(),
            now.checked_add(Duration::from_secs(300)).unwrap(),
        ));
        leader.finish(FlightOutcome::Succeeded);
    }

    #[test]
    fn expired_cache_is_a_miss() {
        let registry = FlightRegistry::new();
        let key = key("pull");
        let now = Instant::now();
        let Acquire::Leader(leader) = registry.acquire(key.clone()) else {
            panic!("首次读取")
        };
        assert!(registry.store_if_current(
            key.clone(),
            leader.generation(),
            BearerToken::parse("expired").unwrap(),
            now,
        ));
        assert!(registry.load(&key, now).is_none());
        let state = registry.state();
        assert!(state.cache.is_empty());
    }

    #[test]
    fn guard_drop_does_not_remove_new_flight() {
        let registry = FlightRegistry::new();
        let key = key("pull");
        let old = match registry.acquire(key.clone()) {
            Acquire::Leader(leader) => leader,
            Acquire::Waiter(_) => panic!("first caller must be leader"),
        };
        registry.invalidate(key.clone());
        let new = match registry.acquire(key.clone()) {
            Acquire::Leader(leader) => leader,
            Acquire::Waiter(_) => panic!("invalidated caller must be leader"),
        };
        drop(old);
        assert!(matches!(registry.acquire(key), Acquire::Waiter(_)));
        drop(new);
    }

    #[test]
    fn cache_entry_carries_generation_and_expiry() {
        let generation = super::Generation::default();
        let entry = CachedToken {
            token: BearerToken::parse("token").unwrap(),
            generation: generation.clone(),
            expires_at: Instant::now().checked_add(Duration::from_secs(1)).unwrap(),
        };
        assert_eq!(entry.generation, generation);
        assert!(entry.expires_at > Instant::now());
    }
}
