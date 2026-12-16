use std::{collections::HashMap, env, path::Path, process::Stdio, time::Duration};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{IndexEntry, StoreHash, SystemArch};
use nixcache_oci::{OciClient, OciTransport, RegistryCredentials};
use tokio::{process::Child, time::sleep};
use tracing::{info, warn};

use crate::{
    env_injector::NixEnvInjector,
    error::{BuilderError, ProxyDaemonError},
    nix::{self, BuildConfig, CaptureMode, driver::get_own_public_key},
    session::{SessionCaptureOptions, init::find_proxy_binary, run_session_capture},
};

pub struct ProxyGuard {
    child: Option<Child>,
}

impl ProxyGuard {
    pub async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
    }
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

pub async fn setup_self_substituter(
    repo: &str,
    registry: &str,
    baseline_tag: &str,
    github_token: &str,
    registry_username: Option<&str>,
    signing_key_file: Option<&str>,
    strict: bool,
) -> Result<ProxyGuard, BuilderError> {
    let proxy_bin = find_proxy_binary();
    info!("Starting self-substituter proxy using {:?}", proxy_bin);

    let mut proxy_cmd = tokio::process::Command::new(&proxy_bin);
    proxy_cmd
        .env("NIXCACHE_REPO", repo)
        .env("NIXCACHE_REGISTRY", registry)
        .env("NIXCACHE_PORT", "37515")
        .env("NIXCACHE_LISTEN", "127.0.0.1")
        .env("NIXCACHE_UPSTREAM", "")
        .env("NIXCACHE_BASELINE_TAG", baseline_tag)
        .env("GITHUB_TOKEN", github_token)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(username) = registry_username {
        proxy_cmd.env("REGISTRY_USERNAME", username);
    }

    let (proxy_child, ready) = match proxy_cmd.spawn() {
        Ok(mut child) => {
            let mut ready = false;
            let client = reqwest::Client::new();
            for _ in 1..=15 {
                if let Ok(Some(status)) = child.try_wait() {
                    if strict {
                        return Err(ProxyDaemonError::Exited(format!(
                            "exited with code: {:?}",
                            status
                        ))
                        .into());
                    }
                    warn!(
                        "Self-substituter proxy exited prematurely with code: {:?}",
                        status
                    );
                    break;
                }
                if let Ok(res) = client
                    .get("http://127.0.0.1:37515/nix-cache-info")
                    .send()
                    .await
                    && res.status().is_success()
                {
                    ready = true;
                    break;
                }
                sleep(Duration::from_secs(1)).await;
            }
            (Some(child), ready)
        }
        Err(e) => {
            if strict {
                return Err(ProxyDaemonError::Startup(format!(
                    "Failed to spawn nixcache-proxy: {}",
                    e
                ))
                .into());
            }
            warn!(
                "Could not spawn nixcache-proxy ({}). Proceeding without self-substituter.",
                e
            );
            (None, false)
        }
    };

    if ready {
        info!("Self-substituter running on port 37515");
        let mut keys = Vec::new();
        let pub_key = get_own_public_key(signing_key_file).await;
        if let Some(ref k) = pub_key {
            keys.push(k.as_str());
            info!("Trusted own public key: {}", k);
        }
        let nix_config = NixEnvInjector::generate_nix_config(&["http://127.0.0.1:37515"], &keys);
        let _ = NixEnvInjector::export_to_github_env(&nix_config).await;
    } else if proxy_child.is_some() {
        if strict {
            if let Some(mut child) = proxy_child {
                let _ = child.kill().await;
            }
            return Err(ProxyDaemonError::HealthCheck(
                "Self-substituter proxy failed to become ready (timed out after 15s)".to_string(),
            )
            .into());
        }
        info!("Self-substituter failed to respond, proceeding without it");
    }

    Ok(ProxyGuard { child: proxy_child })
}

pub async fn fetch_baseline<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    system: &SystemArch,
    tag: &str,
) -> Result<HashMap<StoreHash, IndexEntry>, BuilderError> {
    let Some((root, _)) = oci.indexes().get_committed_root(tag, system).await? else {
        return Ok(HashMap::new());
    };
    // 不把分片读取失败解释为空缓存，否则会重复上传已有 NAR。
    let mut entries = HashMap::new();
    let mut reads = stream::iter(root.shards.iter().filter(|s| !s.is_empty()))
        .map(|shard| async move { oci.indexes().get_shard_data(shard, system).await })
        .buffer_unordered(oci.limits().max_parallel_index_reads() as usize);
    while let Some(shard) = reads.try_next().await? {
        entries.extend(shard.entries);
    }
    Ok(entries)
}

#[derive(Clone)]
pub struct BuildWorkerOptions<'a> {
    pub build_config: &'a BuildConfig,
    pub repo: &'a str,
    pub registry: &'a str,
    pub signing_key_file: Option<&'a str>,
    pub github_token: &'a str,
    pub credentials: RegistryCredentials,
    pub baseline_tag: &'a str,
    pub output_receipt_path: &'a Path,
    pub strict: bool,
    pub export_concurrency: usize,
    pub check_official_cache: bool,
}

/// 阶段 1: 编译构建阶段 (Worker / Matrix 节点)
pub async fn run_build_worker(opts: &BuildWorkerOptions<'_>) -> Result<(), BuilderError> {
    let system = match &opts.build_config.system {
        Some(s) if !s.trim().is_empty() => SystemArch::from(s.trim()),
        _ => SystemArch::from(nix::get_system().await?.as_str()),
    };

    info!(
        "Starting worker build for system: {} | Repo: {}/{}",
        system, opts.registry, opts.repo
    );
    // 1. 启动自替代代理并注入 NIX_CONFIG
    let mut proxy_guard = setup_self_substituter(
        opts.repo,
        opts.registry,
        opts.baseline_tag,
        opts.github_token,
        opts.credentials.username(),
        opts.signing_key_file,
        opts.strict,
    )
    .await?;

    // 2. 发现目标
    let discovered = nix::discover_outputs(opts.build_config).await?;
    info!("Discovered {} output target(s)", discovered.len());

    // 3. 构建目标
    let output_paths = nix::build_outputs(&discovered).await?;
    info!("Built {} top-level output path(s)", output_paths.len());

    let job = env::var("GITHUB_JOB").unwrap_or_else(|_| "build".to_string());
    let result = run_session_capture(&SessionCaptureOptions {
        build_json: None,
        probe: None,
        repo: opts.repo,
        registry: opts.registry,
        run_id: env::var("GITHUB_RUN_ID")
            .ok()
            .and_then(|id| id.parse().ok())
            .unwrap_or(0),
        job_id: &job,
        system_opt: Some(system.as_str()),
        signing_key_file: opts.signing_key_file,
        credentials: opts.credentials.clone(),
        baseline_tag: opts.baseline_tag,
        output_receipt_path: Some(opts.output_receipt_path),
        proxy_url: None,
        snapshot_before: None,
        export_concurrency: opts.export_concurrency,
        check_official_cache: opts.check_official_cache,
        explicit_paths: &output_paths,
        out_link_pattern: Some(""),
        targets_expr: None,
        capture_mode: CaptureMode::RuntimeClosure,
        strict_closure: true,
        workspace_root: Path::new("."),
    })
    .await;
    proxy_guard.stop().await;
    result
}

#[cfg(test)]
mod tests {
    use nixcache_core::{
        IndexEntry, ShardDataPayload, ShardedArchCacheIndexData, StoreHash, SystemArch,
    };
    use nixcache_oci::MockRouterTransport;

    use super::*;

    #[tokio::test]
    async fn test_fetch_baseline_empty() {
        let transport = MockRouterTransport::default();
        let client = OciClient::with_transport(
            "example.com",
            "test/repo",
            "",
            false,
            transport,
            Default::default(),
        )
        .unwrap();
        let hashes = fetch_baseline(&client, &SystemArch::X86_64Linux, "cache-index")
            .await
            .unwrap();
        assert!(hashes.is_empty());
    }

    #[tokio::test]
    async fn test_fetch_baseline_populated() {
        let transport = MockRouterTransport::default();
        let client = OciClient::with_transport(
            "example.com",
            "test/repo",
            "",
            true,
            transport,
            Default::default(),
        )
        .unwrap();

        let h1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let mut payload = ShardDataPayload::new(h1.shard_id()).unwrap();
        payload.entries.insert(
            h1.clone(),
            IndexEntry {
                name: "pkg".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: nixcache_core::NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg", h1),
                    nar_basename: "pkg.nar.xz".to_string(),
                    nar_hash:
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .to_string(),
                    ..Default::default()
                },
                nar_size: 100,
                added: "2026-08-29T00:00:00Z".to_string(),
                ..Default::default()
            },
        );

        let (shard_digest, comp_size, uncomp_size) =
            client.indexes().push_shard_data(&payload).await.unwrap();

        let mut root_data =
            ShardedArchCacheIndexData::new(SystemArch::X86_64Linux, "test/repo", "example.com");
        let sid = h1.shard_id() as usize;
        root_data.shards[sid].blob_digest = shard_digest;
        root_data.shards[sid].compressed_size = comp_size;
        root_data.shards[sid].uncompressed_size = uncomp_size;
        root_data.shards[sid].entry_count = 1;
        root_data.shards[sid].merkle_hash = payload.compute_merkle_hash().unwrap();
        root_data.recalculate_merkle_root().unwrap();

        client
            .indexes()
            .push_sharded_root("cache-index", &root_data)
            .await
            .unwrap();

        let hashes = fetch_baseline(&client, &SystemArch::X86_64Linux, "cache-index")
            .await
            .unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains_key(&h1));

        client
            .indexes()
            .push_sharded_root("cache-index-e2e", &root_data)
            .await
            .unwrap();
        let e2e_hashes = fetch_baseline(&client, &SystemArch::X86_64Linux, "cache-index-e2e")
            .await
            .unwrap();
        assert_eq!(e2e_hashes.len(), 1);
        assert!(e2e_hashes.contains_key(&h1));
    }
}
