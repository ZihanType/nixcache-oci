use std::fmt::Debug;

use nixcache_ghcr::{GitHubPackagesClient, MockRouterTransport, OciClient, TokenManager};
use static_assertions::assert_not_impl_any;

// 只验证类型约束，避免依赖 stable 与 nightly 不同的编译诊断排版。
assert_not_impl_any!(TokenManager: Debug);
assert_not_impl_any!(OciClient<MockRouterTransport>: Debug);
assert_not_impl_any!(GitHubPackagesClient<MockRouterTransport>: Debug);
