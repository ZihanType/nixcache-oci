use nixcache_oci::RegistryCredentials;
use nixcache_oci_backend::create_tokio_reqwest_client;
use tracing::info;

use crate::{
    cli::{GcArgs, GcPolicy},
    error::BuilderError,
    purge::run_purge,
    retention::{invalid, run_retained_gc},
};

/// 阶段 3: 跨平台垃圾回收阶段 (统一复用 purge 执行引擎)
pub async fn run_gc(
    args: &GcArgs,
    repo: &str,
    registry: &str,
    credentials: impl Into<RegistryCredentials>,
) -> Result<(), BuilderError> {
    // 在两种清理策略分流之前退出。探测不读取缓存索引，也不创建 GC 报告。
    if args.check_permissions {
        if args.resolve_dry_run() {
            return Err(invalid(
                "--check-permissions cannot be combined with --dry-run",
            ));
        }
        let oci =
            create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
        oci.retention().check_delete_permission().await?;
        info!("NAR package-version deletion permission verified using an empty probe");
        return Ok(());
    }
    if args.policy == GcPolicy::LastUploaded {
        return run_retained_gc(args, repo, registry, credentials).await;
    }
    let purge_args = args.to_purge_args();
    info!(
        "Running multi-arch garbage collection via purge engine for {}/{} (retention: {} days, dry_run: {})",
        registry,
        repo,
        args.resolve_retention_days(),
        purge_args.dry_run,
    );

    run_purge(&purge_args, repo, registry, credentials).await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nixcache_core::{
        IndexEntry, NarDigest, NarInfoMeta, StoreHash, SystemArch, evaluate_multi_arch_gc,
        timestamp,
    };
    use nixcache_oci::EMPTY_CONFIG_DIGEST;
    use time::{SignedDuration, UtcDateTime};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::{GcArgs, GcPolicy, run_gc};

    #[tokio::test]
    async fn permission_check_never_enters_either_gc_policy() {
        for policy in [GcPolicy::Reachable, GcPolicy::LastUploaded] {
            let server = MockServer::start().await;
            Mock::given(method("HEAD"))
                .and(path(format!(
                    "/v2/team/nix-cache/nix-cache/blobs/{EMPTY_CONFIG_DIGEST}"
                )))
                .respond_with(ResponseTemplate::new(403))
                .expect(1)
                .mount(&server)
                .await;
            let mut args = GcArgs {
                policy,
                check_permissions: true,
                dry_run: true,
                ..Default::default()
            };
            assert!(
                run_gc(&args, "Team/Nix-Cache", &server.uri(), "")
                    .await
                    .is_err()
            );
            assert!(server.received_requests().await.unwrap().is_empty());
            args.dry_run = false;
            assert!(
                run_gc(&args, "Team/Nix-Cache", &server.uri(), "")
                    .await
                    .is_err()
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[test]
    fn test_gc_multi_arch_aggregation() {
        let hash_x86_live = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let hash_arm_live = StoreHash::parse("00000000000000000000000000000002").unwrap();
        let hash_dead_old = StoreHash::parse("00000000000000000000000000000003").unwrap();
        let hash_dead_recent = StoreHash::parse("00000000000000000000000000000004").unwrap();

        let mut gc_roots = HashMap::new();
        gc_roots.insert(SystemArch::X86_64Linux, vec![hash_x86_live.clone()]);
        gc_roots.insert(SystemArch::Aarch64Linux, vec![hash_arm_live.clone()]);

        let now = UtcDateTime::now();
        let sixty_days_ago = timestamp::precise_offset(now - SignedDuration::days(60));
        let five_days_ago = timestamp::precise_offset(now - SignedDuration::days(5));

        let entry_x86_live = IndexEntry {
            name: "pkg-x86".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", hash_x86_live),
                nar_basename: "pkg-x86.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 100,
            added: sixty_days_ago.clone(),
            origin: None,
        };
        let entry_arm_live = IndexEntry {
            name: "pkg-arm".to_string(),
            system: Some(SystemArch::Aarch64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", hash_arm_live),
                nar_basename: "pkg-arm.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 100,
            added: sixty_days_ago.clone(),
            origin: None,
        };
        let entry_dead_old = IndexEntry {
            name: "pkg-dead-old".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", hash_dead_old),
                nar_basename: "pkg-dead-old.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 100,
            added: sixty_days_ago.clone(),
            origin: None,
        };
        let entry_dead_recent = IndexEntry {
            name: "pkg-dead-recent".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", hash_dead_recent),
                nar_basename: "pkg-dead-recent.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 100,
            added: five_days_ago.clone(),
            origin: None,
        };

        let mut entries = HashMap::new();
        entries.insert(hash_x86_live.clone(), entry_x86_live);
        entries.insert(hash_arm_live.clone(), entry_arm_live);
        entries.insert(hash_dead_old.clone(), entry_dead_old);
        entries.insert(hash_dead_recent.clone(), entry_dead_recent);

        let cutoff = now - SignedDuration::days(30);
        let result = evaluate_multi_arch_gc(&entries, &gc_roots, &cutoff).unwrap();

        assert_eq!(result.deleted_hashes, vec![hash_dead_old]);
        assert_eq!(result.kept_entries.len(), 3);
        assert!(result.kept_entries.contains_key(&hash_x86_live));
        assert!(result.kept_entries.contains_key(&hash_arm_live));
        assert!(result.kept_entries.contains_key(&hash_dead_recent));
    }

    #[test]
    fn test_gc_reachability_graph_algorithm() {
        let hash_shared_libc = StoreHash::parse("00000000000000000000000000000010").unwrap();
        let hash_x86_server = StoreHash::parse("00000000000000000000000000000011").unwrap();
        let hash_arm_server = StoreHash::parse("00000000000000000000000000000012").unwrap();
        let hash_darwin_client = StoreHash::parse("00000000000000000000000000000013").unwrap();
        let hash_orphan_ancient = StoreHash::parse("00000000000000000000000000000014").unwrap();
        let hash_orphan_recent = StoreHash::parse("00000000000000000000000000000015").unwrap();

        let mut gc_roots = HashMap::new();
        gc_roots.insert(
            SystemArch::X86_64Linux,
            vec![hash_shared_libc.clone(), hash_x86_server.clone()],
        );
        gc_roots.insert(
            SystemArch::Aarch64Linux,
            vec![hash_shared_libc.clone(), hash_arm_server.clone()],
        );
        gc_roots.insert(SystemArch::Aarch64Darwin, vec![hash_darwin_client.clone()]);

        let now = UtcDateTime::now();
        let ninety_days_ago = timestamp::precise_offset(now - SignedDuration::days(90));
        let one_hour_ago = timestamp::precise_offset(now - SignedDuration::hours(1));

        let entries_def = vec![
            (hash_shared_libc.clone(), "glibc", ninety_days_ago.clone()),
            (
                hash_x86_server.clone(),
                "server-x86",
                ninety_days_ago.clone(),
            ),
            (
                hash_arm_server.clone(),
                "server-arm",
                ninety_days_ago.clone(),
            ),
            (
                hash_darwin_client.clone(),
                "client-mac",
                ninety_days_ago.clone(),
            ),
            (
                hash_orphan_ancient.clone(),
                "old-tool",
                ninety_days_ago.clone(),
            ),
            (hash_orphan_recent.clone(), "ci-temp", one_hour_ago),
        ];

        let mut entries = HashMap::new();
        for (h, name, added) in entries_def {
            entries.insert(
                h.clone(),
                IndexEntry {
                    name: name.to_string(),
                    system: Some(SystemArch::X86_64Linux),
                    narinfo_meta: NarInfoMeta {
                        store_path: format!("/nix/store/{}-{}", h, name),
                        nar_basename: format!("{}.nar.xz", name),
                        nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0".to_string(),
                        ..Default::default()
                    },
                    nar_digest: NarDigest::new_sha256("0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0").unwrap(),
                    nar_size: 100,
                    added,
                origin: None,
                },
            );
        }

        let cutoff = now - SignedDuration::days(30);
        let result = evaluate_multi_arch_gc(&entries, &gc_roots, &cutoff).unwrap();

        assert_eq!(result.deleted_hashes, vec![hash_orphan_ancient]);
        assert_eq!(result.kept_entries.len(), 5);
        assert!(result.kept_entries.contains_key(&hash_shared_libc));
        assert!(result.kept_entries.contains_key(&hash_orphan_recent));
    }
}
