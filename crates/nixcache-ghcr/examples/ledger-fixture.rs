// 仅供生命周期测试装载和回拨合成数据，不给正式工具添加绕过时间检查的选项。
use std::{
    env,
    error::Error,
    io::{self, Read, Write},
};

use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_ghcr::{
    codec::{decode_metadata, encode_metadata},
    create_tokio_reqwest_client,
};
use serde_json::{from_slice, to_writer};
use time::UtcDateTime;

// 旧生命周期用例在独立的回环模拟包里装载旧格式基线。正式 init 不再生成 GHCR 索引。
async fn seed() -> Result<(), Box<dyn Error>> {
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    if env::args().nth(1).as_deref() == Some("seed") {
        return seed().await;
    }
    let mut buf = Vec::new();
    io::stdin().read_to_end(&mut buf)?;
    match env::args().nth(1).as_deref() {
        Some("decode") => to_writer(io::stdout(), &decode_metadata::<UploadLedger>(&buf)?)?,
        Some("encode") => {
            let ledger: UploadLedger = from_slice(&buf)?;
            io::stdout().write_all(&encode_metadata(&ledger)?)?;
        }
        _ => return Err("expected encode, decode or seed".into()),
    }
    Ok(())
}
