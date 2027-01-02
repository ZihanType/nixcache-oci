use error2::prelude::*;
use nixcache_core::RegistryHost;

use super::GHCR_HOST;

#[derive(Debug, Clone, PartialEq, Eq, Error2)]
#[error2(module, vis(pub))]
pub enum RegistryEndpointError {
    #[error2(display("Only https://ghcr.io is supported"))]
    InvalidRegistry { backtrace: Backtrace },
    #[error2(display("Upload location must use the GHCR origin"))]
    InvalidLocation { backtrace: Backtrace },
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct RegistryEndpoint {
    authority: RegistryHost,
    origin: String,
}

impl RegistryEndpoint {
    pub fn parse(input: &str) -> Result<Self, RegistryEndpointError> {
        #[cfg(feature = "test-ghcr")]
        let input = input
            .strip_prefix("http://127.0.0.1:")
            .map_or(input, |_| &input["http://".len()..]);
        let authority = RegistryHost::parse(input)
            .map_err(|_| registry_endpoint_error::InvalidRegistry2.build())?;
        let scheme = if authority == GHCR_HOST {
            "https"
        } else {
            #[cfg(not(feature = "test-ghcr"))]
            return registry_endpoint_error::InvalidRegistry2.fail();
            #[cfg(feature = "test-ghcr")]
            "http"
        };
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            authority,
        })
    }

    pub fn authority(&self) -> &RegistryHost {
        &self.authority
    }

    pub(crate) fn api_url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    pub(crate) fn same_origin(&self, url: &str) -> bool {
        url.strip_prefix(&self.origin)
            .is_some_and(|path| path.starts_with('/'))
    }

    /// 上传会话会携带 Bearer 凭据，只能使用同源地址。
    pub(crate) fn resolve_location(&self, location: &str) -> Result<String, RegistryEndpointError> {
        if self.same_origin(location) {
            Ok(location.into())
        } else if location.starts_with('/') && !location.starts_with("//") {
            Ok(self.api_url(location))
        } else {
            registry_endpoint_error::InvalidLocation2.fail()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RegistryEndpoint;

    #[test]
    fn authenticated_uploads_stay_on_ghcr() {
        let endpoint = RegistryEndpoint::parse("ghcr.io").unwrap();
        let url = "https://ghcr.io/upload?state=abc";
        assert_eq!(endpoint.resolve_location("/upload?state=abc").unwrap(), url);
        assert_eq!(endpoint.resolve_location(url).unwrap(), url);
        for location in [
            "//other.example/upload",
            "http://ghcr.io/upload",
            "https://ghcr.io.example/upload",
            "https://ghcr.io@other.example/upload",
        ] {
            assert!(endpoint.resolve_location(location).is_err());
        }
    }
}
