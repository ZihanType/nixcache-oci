// 仅供旧回执测试装载合成基线。不再提供账本编解码或时间回拨入口。
use std::{env, error::Error};

use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_ghcr::create_tokio_reqwest_client;
use time::UtcDateTime;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    if env::args().nth(1).as_deref() != Some("seed") {
        return Err("expected seed".into());
    }
    let port = env::var("NIXCACHE_TEST_GHCR_PORT")?.parse::<u16>()?;
    let registry = format!("127.0.0.1:{port}");
    let repo = env::var("NIXCACHE_REPO")?;
    let client =
        create_tokio_reqwest_client(&registry, &repo, "fixture", true, Default::default())?;
    let root = CacheIndexRoot::new(&repo, &registry);
    let ledger = UploadLedger::new(repo, registry, UtcDateTime::now());
    let layer = client.retention().write_ledger(&ledger).await?;
    client
        .indexes()
        .commit("cache-index", &root, &layer)
        .await?;
    Ok(())
}
