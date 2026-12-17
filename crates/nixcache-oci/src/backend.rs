pub mod endpoint;
pub mod ghcr;
pub use endpoint::{RegistryEndpoint, RegistryEndpointError};
pub use ghcr::{
    GHCR_HOST, GitHubContainerMetadata, GitHubPackageVersion, GitHubPackageVersionMetadata,
    GitHubPackagesClient, canonical_repository,
};
