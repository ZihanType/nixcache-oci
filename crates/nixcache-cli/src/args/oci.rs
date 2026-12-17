use std::env;

use clap::Args;
use nixcache_oci::canonical_repository;

#[cfg(not(feature = "test-ghcr"))]
use nixcache_oci::GHCR_HOST;

use crate::CliError;

pub const DEFAULT_NIXCACHE_REPO: &str = "shaogme/nixcache-oci";

#[derive(Args, Debug, Clone, Default)]
pub struct OciTargetArgs {
    #[arg(long, env = "NIXCACHE_REPO", help = "GitHub repository (owner/repo)")]
    pub repo: Option<String>,
}

impl OciTargetArgs {
    pub fn validate_environment() -> Result<(), CliError> {
        for key in ["NIXCACHE_REGISTRY", "NIXCACHE_REGISTRY_KIND"] {
            if env::var_os(key).is_some() {
                return Err(CliError::RemovedSetting(key));
            }
        }
        Ok(())
    }

    pub fn resolve(&self, default_repo: &str) -> Result<(String, String), CliError> {
        Self::validate_environment()?;
        let repo = canonical_repository(self.repo.as_deref().unwrap_or(default_repo))?;
        Ok((repo, registry_host()?))
    }
}

#[cfg(not(feature = "test-ghcr"))]
fn registry_host() -> Result<String, CliError> {
    if env::var_os("NIXCACHE_TEST_GHCR_PORT").is_some() {
        return Err(CliError::RemovedSetting("NIXCACHE_TEST_GHCR_PORT"));
    }
    Ok(GHCR_HOST.into())
}

#[cfg(feature = "test-ghcr")]
fn registry_host() -> Result<String, CliError> {
    // 未指定有效端口时也拒绝运行，测试工具永远不会回退到生产缓存。
    let port = env::var("NIXCACHE_TEST_GHCR_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or(CliError::MissingTestPort)?;
    Ok(format!("127.0.0.1:{port}"))
}

#[cfg(test)]
mod tests {
    use super::OciTargetArgs;

    #[test]
    fn resolves_github_repository() {
        #[cfg(not(feature = "test-ghcr"))]
        {
            let args = OciTargetArgs {
                repo: Some("Team/Nix-Cache".into()),
            };
            assert_eq!(
                args.resolve(super::DEFAULT_NIXCACHE_REPO).unwrap(),
                ("team/nix-cache".into(), "ghcr.io".into())
            );
        }
        for repo in [
            "",
            "team",
            "/repo",
            "team/",
            "team/../repo",
            "team/repo/nix-cache",
            "team/name?tag",
            "team/..",
        ] {
            assert!(OciTargetArgs::default().resolve(repo).is_err());
        }
    }
}
