use super::GHCR_HOST;
use error2::prelude::*;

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
    authority: String,
    origin: String,
}

impl RegistryEndpoint {
    pub fn parse(input: &str) -> Result<Self, RegistryEndpointError> {
        if input == GHCR_HOST {
            return Ok(Self {
                authority: GHCR_HOST.into(),
                origin: format!("https://{GHCR_HOST}"),
            });
        }
        #[cfg(feature = "test-ghcr")]
        if let Some(text) = input
            .strip_prefix("http://")
            .unwrap_or(input)
            .strip_prefix("127.0.0.1:")
            && let Ok(port) = text.parse::<u16>()
            && port != 0
        {
            let authority = format!("127.0.0.1:{port}");
            return Ok(Self {
                origin: format!("http://{authority}"),
                authority,
            });
        }
        registry_endpoint_error::InvalidRegistry2.fail()
    }

    pub fn authority(&self) -> &str {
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
