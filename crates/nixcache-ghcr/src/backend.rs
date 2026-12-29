pub mod endpoint;
pub mod ghcr;
pub use endpoint::{RegistryEndpoint, RegistryEndpointError};
pub use ghcr::{
    GHCR_HOST, GitHubPackageVersion, GitHubPackagesClient, VersionId, Visibility,
    canonical_repository,
};
