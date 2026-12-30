#[cfg(feature = "test-ghcr")]
use crate::fixtures;

use crate::options::error::cli_error;
use error2::prelude::*;
use nixcache_ghcr::error::oci_error;

use clap::Args;
use nixcache_core::Repository;
use nixcache_ghcr::{RegistryCredentials, canonical_repository};

#[cfg(not(feature = "test-ghcr"))]
use nixcache_ghcr::GHCR_HOST;

use crate::options::{AuthTokenArgs, CliError};

#[derive(Args, Debug, Clone)]
pub struct OciTargetArgs {
    #[arg(long, value_parser=canonical_repository, help = "GitHub repository (owner/repo)")]
    repo: Repository,
}

impl OciTargetArgs {
    pub(crate) fn from_target(target: Option<&Repository>) -> Result<Self, CliError> {
        let raw = target
            .context(oci_error::InvalidRepository2)
            .context(cli_error::Oci2)?;
        Ok(Self { repo: raw.clone() })
    }

    pub fn authenticated(
        &self,
        auth: &AuthTokenArgs,
    ) -> Result<(Repository, String, RegistryCredentials), CliError> {
        let (repo, registry) = self.resolve().attach()?;
        Ok((repo, registry, auth.resolve_credentials().attach()?))
    }

    pub fn resolve(&self) -> Result<(Repository, String), CliError> {
        Ok((self.repo.clone(), registry_host().attach()?))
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
        .context(cli_error::MissingTestPort2)?;
    Ok(format!("127.0.0.1:{port}"))
}

#[cfg(test)]
mod tests {
    use super::OciTargetArgs;

    #[test]
    fn resolves_github_repository() {
        #[cfg(not(feature = "test-ghcr"))]
        {
            let args =
                OciTargetArgs::from_target(Some(&"Team/Nix-Cache".parse().unwrap())).unwrap();
            assert_eq!(
                args.resolve().unwrap(),
                ("team/nix-cache".parse().unwrap(), "ghcr.io".into())
            );
        }
        assert!(OciTargetArgs::from_target(None).is_err());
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
            assert!(super::canonical_repository(repo).is_err());
        }
    }
}
