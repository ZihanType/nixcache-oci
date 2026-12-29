#[cfg(feature = "test-ghcr")]
use crate::fixtures;

use clap::Args;
use nixcache_ghcr::{RegistryCredentials, canonical_repository};

#[cfg(not(feature = "test-ghcr"))]
use nixcache_ghcr::GHCR_HOST;

use crate::options::{AuthTokenArgs, CliError};

#[derive(Args, Debug, Clone, Default)]
pub struct OciTargetArgs {
    #[arg(long, required = true, help = "GitHub repository (owner/repo)")]
    pub repo: Option<String>,
}

impl OciTargetArgs {
    pub fn authenticated(
        &self,
        auth: &AuthTokenArgs,
    ) -> Result<(String, String, RegistryCredentials), CliError> {
        let (repo, registry) = self.resolve()?;
        Ok((repo, registry, auth.resolve_credentials()?))
    }

    pub fn resolve(&self) -> Result<(String, String), CliError> {
        let repo = canonical_repository(self.repo.as_deref().unwrap_or_default())?;
        Ok((repo, registry_host()?))
    }
}

#[cfg(not(feature = "test-ghcr"))]
fn registry_host() -> Result<String, CliError> {
    Ok(GHCR_HOST.into())
}

#[cfg(feature = "test-ghcr")]
fn registry_host() -> Result<String, CliError> {
    // 未指定有效端口时也拒绝运行，测试工具永远不会回退到生产缓存。
    let port = fixtures::get()
        .test_ghcr_port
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
                args.resolve().unwrap(),
                ("team/nix-cache".into(), "ghcr.io".into())
            );
        }
        assert!(OciTargetArgs::default().resolve().is_err());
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
            assert!(
                OciTargetArgs {
                    repo: Some(repo.to_owned())
                }
                .resolve()
                .is_err()
            );
        }
    }
}
