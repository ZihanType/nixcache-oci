use crate::error::challenge_error;
use crate::error::oci_error;
use crate::error::token_response_error;
use crate::error::{ChallengeError, TokenResponseError};
use error2::prelude::*;
use std::{fmt, str::Chars};

use http::{
    HeaderMap, HeaderValue, Uri,
    header::{InvalidHeaderValue, WWW_AUTHENTICATE},
};

use crate::error::OciError;

pub(crate) fn bearer_header(token: &str) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))?;
    header.set_sensitive(true);
    Ok(header)
}

#[derive(Debug, Error2, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum CredentialsError {
    #[error2(display("GitHub 令牌为空或包含非法字符"))]
    Token { backtrace: Backtrace },
    #[error2(display("GHCR 用户名为空或包含非法字符"))]
    Username { backtrace: Backtrace },
}

#[derive(Clone, PartialEq, Eq)]
struct Authenticated {
    username: Option<String>,
    secret: String,
}

/// 只有显式匿名才不带认证信息。提供用户名时，必须同时提供可用的令牌。
#[must_use = "请将解析后的凭据传递给客户端"]
#[derive(Clone, PartialEq, Eq)]
pub struct RegistryCredentials(Option<Authenticated>);

impl RegistryCredentials {
    pub fn anonymous() -> Self {
        Self(None)
    }

    pub fn new(secret: &str) -> Result<Self, CredentialsError> {
        Self::authenticated(None, secret).attach()
    }

    pub fn with_username(username: &str, secret: &str) -> Result<Self, CredentialsError> {
        if username.is_empty()
            || username.contains(':')
            || username.contains(char::is_whitespace)
            || username.contains(char::is_control)
        {
            return credentials_error::Username2.fail();
        }
        Self::authenticated(Some(username.to_owned()), secret).attach()
    }

    fn authenticated(username: Option<String>, secret: &str) -> Result<Self, CredentialsError> {
        // nco1_ 是个人代理的本地凭据前缀，不得作为 GitHub 令牌使用。
        if secret.is_empty()
            || secret.starts_with("nco1_")
            || !secret.bytes().all(|b| b.is_ascii_graphic())
        {
            return credentials_error::Token2.fail();
        }
        Ok(Self(Some(Authenticated {
            username,
            secret: secret.to_owned(),
        })))
    }

    /// `None` 表示没有显式用户名，由认证协议决定是否需要默认用户名。
    pub fn username(&self) -> Option<&str> {
        self.0.as_ref()?.username.as_deref()
    }

    pub fn has_secret(&self) -> bool {
        self.0.is_some()
    }

    /// `None` 表示未配置凭据，匿名请求无需认证头。
    pub(crate) fn secret(&self) -> Option<&str> {
        Some(&self.0.as_ref()?.secret)
    }
}

impl fmt::Debug for RegistryCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegistryCredentials")
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// 仅接受可以原样复用的认证头。HeaderValue 的敏感标记在克隆时保留。
#[must_use]
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(HeaderValue);

impl BearerToken {
    pub(crate) fn parse(token: &str) -> Result<Self, TokenResponseError> {
        if token.is_empty() {
            return token_response_error::Empty2.fail();
        }
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return token_response_error::Characters2.fail();
        }
        bearer_header(token)
            .map(Self)
            .context(token_response_error::Header2)
    }

    pub fn authorization(&self) -> &HeaderValue {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

/// Registry 返回的 Bearer challenge。
#[must_use]
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BearerChallenge {
    realm: Uri,
    service: Option<String>,
    scope: Option<String>,
}

impl BearerChallenge {
    pub fn realm(&self) -> &Uri {
        &self.realm
    }

    /// `None` 表示认证挑战未声明服务，使用目标注册表的默认服务。
    pub fn service(&self) -> Option<&str> {
        self.service.as_deref()
    }

    /// `None` 表示认证挑战未指定范围，由请求的仓库和操作提供。
    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    pub fn new(
        realm: impl Into<String>,
        service: Option<String>,
        scope: Option<String>,
    ) -> Result<Self, OciError> {
        let realm: Uri = realm
            .into()
            .parse::<Uri>()
            .map_err(|source| invalid_challenge(source.context(challenge_error::InvalidRealm2)))?;
        if !matches!(realm.scheme_str(), Some("http" | "https")) || realm.authority().is_none() {
            return Err(invalid_challenge(challenge_error::Realm2.build()));
        }
        Ok(Self {
            realm,
            service,
            scope,
        })
    }

    pub fn cache_key(&self, default_service: &str, default_scope: &str) -> (Uri, String, String) {
        (
            self.realm.clone(),
            self.service
                .as_deref()
                .unwrap_or(default_service)
                .to_string(),
            self.scope.as_deref().unwrap_or(default_scope).to_string(),
        )
    }

    pub(crate) fn token_url(&self, default_service: &str, default_scope: &str) -> String {
        let service = self.service.as_deref().unwrap_or(default_service);
        let scope = self.scope.as_deref().unwrap_or(default_scope);
        let mut url = self.realm.to_string();
        let separator = if url.contains('?') { '&' } else { '?' };
        url.push(separator);
        url.push_str("service=");
        url.push_str(&encode_query_component(service));
        url.push_str("&scope=");
        url.push_str(&encode_query_component(scope));
        url
    }
}

impl fmt::Debug for BearerChallenge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BearerChallenge")
            .field("authority", &self.realm.host())
            .finish_non_exhaustive()
    }
}

fn encode_query_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte >> 4));
            encoded.push(hex_digit(byte & 0x0f));
        }
    }
    encoded
}

fn hex_digit(value: u8) -> char {
    char::from(b"0123456789ABCDEF"[usize::from(value)])
}

/// 从一个或多个 `WWW-Authenticate` header 中选择 Bearer challenge。
pub fn parse_www_authenticate(headers: &HeaderMap) -> Result<Option<BearerChallenge>, OciError> {
    let mut bearer = None;
    for value in headers.get_all(WWW_AUTHENTICATE) {
        let value = value.to_str().map_err(|source| {
            source
                .context(challenge_error::Header2)
                .context(oci_error::AuthChallengeInvalid2)
        })?;
        if let Some(candidate) = parse_www_authenticate_value(value).attach()? {
            if let Some(existing) = &bearer
                && existing != &candidate
            {
                return Err(challenge_error::ConflictingChallenges2
                    .build()
                    .context(oci_error::AuthChallengeInvalid2));
            }
            bearer = Some(candidate);
        }
    }
    Ok(bearer)
}

/// 解析单个 `WWW-Authenticate` header 值，主要用于协议单元测试。
pub fn parse_www_authenticate_value(value: &str) -> Result<Option<BearerChallenge>, OciError> {
    let mut parser = ChallengeParser::new(value);
    let mut bearer = None;
    while parser.skip_separators() {
        let scheme = parser
            .token()
            .ok_or_else(|| invalid_challenge(challenge_error::MissingScheme2.build()))?;
        parser.skip_spaces();
        let params = if parser.peek() == Some(',') || parser.peek().is_none() {
            Vec::new()
        } else if parser.next_is_token68() {
            parser.consume_until_comma();
            Vec::new()
        } else {
            parser.auth_params().attach()?
        };

        if scheme.eq_ignore_ascii_case("bearer") {
            let challenge = BearerChallenge::new(
                find_param(&params, "realm")
                    .attach()?
                    .ok_or_else(|| invalid_challenge(challenge_error::NoRealm2.build()))?,
                find_param(&params, "service").attach()?,
                find_param(&params, "scope").attach()?,
            )
            .attach()?;
            if let Some(existing) = &bearer
                && existing != &challenge
            {
                return Err(invalid_challenge(challenge_error::Conflict2.build()));
            }
            bearer = Some(challenge);
        }
    }
    Ok(bearer)
}

fn find_param(params: &[(String, String)], name: &str) -> Result<Option<String>, OciError> {
    Ok(params
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone()))
}

fn invalid_challenge(details: ChallengeError) -> OciError {
    details.context(oci_error::AuthChallengeInvalid2)
}

struct ChallengeParser<'a> {
    chars: Chars<'a>,
    lookahead: Option<char>,
}

impl<'a> ChallengeParser<'a> {
    fn new(value: &'a str) -> Self {
        let mut chars = value.chars();
        let lookahead = chars.next();
        Self { chars, lookahead }
    }

    /// `None` 表示已到达输入末尾，预读不会消费字符。
    fn peek(&self) -> Option<char> {
        self.lookahead
    }

    /// `None` 表示输入已结束，语法上下文决定是否还要求字符。
    fn bump(&mut self) -> Option<char> {
        let current = self.lookahead;
        self.lookahead = self.chars.next();
        current
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_separators(&mut self) -> bool {
        self.skip_spaces();
        while self.peek() == Some(',') {
            self.bump();
            self.skip_spaces();
        }
        self.peek().is_some()
    }

    /// `None` 表示当前位置没有词元，由外层规则判断是否允许省略。
    fn token(&mut self) -> Option<String> {
        let mut token = String::new();
        while let Some(value) = self.peek()
            && is_token_char(value)
        {
            token.push(value);
            self.bump();
        }
        (!token.is_empty()).then_some(token)
    }

    fn next_is_token68(&self) -> bool {
        let mut clone = self.clone_for_peek();
        let Some(_) = clone.token() else {
            return false;
        };
        clone.skip_spaces();
        clone.peek() != Some('=')
    }

    fn clone_for_peek(&self) -> ChallengeParser<'a> {
        // `Chars` is cloneable; this keeps lookahead checks non-consuming.
        Self {
            chars: self.chars.clone(),
            lookahead: self.lookahead,
        }
    }

    fn consume_until_comma(&mut self) {
        let mut quoted = false;
        let mut escaped = false;
        while let Some(value) = self.peek() {
            if escaped {
                escaped = false;
            } else if value == '\\' && quoted {
                escaped = true;
            } else if value == '"' {
                quoted = !quoted;
            } else if value == ',' && !quoted {
                break;
            }
            self.bump();
        }
    }

    fn auth_params(&mut self) -> Result<Vec<(String, String)>, OciError> {
        let mut params: Vec<(String, String)> = Vec::new();
        loop {
            self.skip_spaces();
            let key = self
                .token()
                .ok_or_else(|| invalid_challenge(challenge_error::InvalidName2.build()))?;
            self.skip_spaces();
            if self.bump() != Some('=') {
                return Err(invalid_challenge(challenge_error::MissingEquals2.build()));
            }
            self.skip_spaces();
            let value = self.value().attach()?;
            if let Some((_, old)) = params
                .iter()
                .find(|(old_key, _)| old_key.eq_ignore_ascii_case(&key))
            {
                if old != &value {
                    return Err(invalid_challenge(challenge_error::Duplicate2.build()));
                }
            } else {
                params.push((key, value));
            }

            self.skip_spaces();
            if self.peek() != Some(',') {
                break;
            }
            let mut clone = self.clone_for_peek();
            clone.bump();
            clone.skip_spaces();
            let Some(_) = clone.token() else {
                return Err(invalid_challenge(challenge_error::TrailingComma2.build()));
            };
            clone.skip_spaces();
            if clone.peek() != Some('=') {
                break;
            }
            self.bump();
        }
        Ok(params)
    }

    fn value(&mut self) -> Result<String, OciError> {
        if self.peek() == Some('"') {
            self.bump();
            let mut value = String::new();
            let mut escaped = false;
            while let Some(current) = self.bump() {
                if escaped {
                    value.push(current);
                    escaped = false;
                } else if current == '\\' {
                    escaped = true;
                } else if current == '"' {
                    return Ok(value);
                } else {
                    value.push(current);
                }
            }
            return Err(invalid_challenge(challenge_error::Unterminated2.build()));
        }
        let value = self
            .token()
            .ok_or_else(|| invalid_challenge(challenge_error::Empty2.build()))?;
        Ok(value)
    }
}

fn is_token_char(value: char) -> bool {
    value.is_ascii_alphanumeric()
        || matches!(
            value,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '.'
                | '^'
                | '_'
                | '`'
                | '|'
                | '~'
        )
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};

    use super::{
        BearerChallenge, BearerToken, RegistryCredentials, parse_www_authenticate,
        parse_www_authenticate_value,
    };
    use crate::error::{ChallengeError, OciError, TokenResponseError};

    #[test]
    fn cached_authorization_is_sensitive_and_invalid_headers_retain_their_kind() {
        let token = BearerToken::parse("mock-token").unwrap();
        assert!(token.authorization().is_sensitive());
        assert_eq!(token.clone().authorization(), "Bearer mock-token");
        assert!(!format!("{token:?}").contains("mock-token"));
        for invalid in ["space token", "tab\t", " token", "令牌"] {
            assert!(matches!(
                BearerToken::parse(invalid),
                Err(TokenResponseError::Characters { .. })
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            "WWW-Authenticate",
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert!(matches!(
            parse_www_authenticate(&headers),
            Err(OciError::AuthChallengeInvalid {
                source: ChallengeError::Header { .. },
                ..
            })
        ));
        assert!(matches!(
            BearerChallenge::new("http://bad realm", None, None),
            Err(OciError::AuthChallengeInvalid {
                source: ChallengeError::InvalidRealm { .. },
                ..
            })
        ));
    }

    #[test]
    fn parses_bearer_parameters_with_quoted_commas_and_query_realm() {
        let challenge = parse_www_authenticate_value(
            r##"Basic realm="public", bEaReR ReAlM="https://auth.example/token?x=1", SERVICE="registry.example", scope="repository:org/cache:pull,push""##,
        )
        .unwrap()
        .unwrap();
        assert_eq!(challenge.realm, "https://auth.example/token?x=1");
        assert_eq!(
            challenge.scope.as_deref(),
            Some("repository:org/cache:pull,push")
        );
        assert_eq!(
            challenge.token_url("fallback", "fallback-scope"),
            "https://auth.example/token?x=1&service=registry.example&scope=repository%3Aorg%2Fcache%3Apull%2Cpush"
        );
    }

    #[test]
    fn rejects_invalid_bearer_challenges() {
        assert!(parse_www_authenticate_value("Bearer service=registry").is_err());
        assert!(parse_www_authenticate_value("Bearer realm=not-a-url").is_err());
        assert!(parse_www_authenticate_value("Bearer realm=\"https://a\"").is_ok());
        assert!(parse_www_authenticate_value("Bearer realm=\"https://a").is_err());
        assert!(
            parse_www_authenticate_value("Bearer realm=\"https://a\", realm=\"https://b\"")
                .is_err()
        );
    }

    #[test]
    fn selects_bearer_from_multiple_authenticate_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            "WWW-Authenticate",
            HeaderValue::from_static("Basic realm=\"public\""),
        );
        headers.append(
            "WWW-Authenticate",
            HeaderValue::from_static(
                "Bearer realm=\"https://auth.example/token\", scope=\"repository:a/b:pull\"",
            ),
        );

        let challenge = super::parse_www_authenticate(&headers).unwrap().unwrap();
        assert_eq!(challenge.realm, "https://auth.example/token");
        assert_eq!(challenge.scope.as_deref(), Some("repository:a/b:pull"));
    }

    #[test]
    fn anonymous_is_always_explicit() {
        use super::CredentialsError;
        for secret in ["", " ", "a\0b", "bad\ntoken", "nco1_local"] {
            assert!(matches!(
                RegistryCredentials::with_username("u", secret),
                Err(CredentialsError::Token { .. })
            ));
            assert!(matches!(
                RegistryCredentials::new(secret),
                Err(CredentialsError::Token { .. })
            ));
        }
        for username in ["", "u:x", "a b", "a\0b"] {
            assert!(matches!(
                RegistryCredentials::with_username(username, "fixture"),
                Err(CredentialsError::Username { .. })
            ));
        }
        assert!(!RegistryCredentials::anonymous().has_secret());
    }

    #[test]
    fn credentials_debug_is_redacted() {
        let credentials = RegistryCredentials::with_username("AWS", "secret-value").unwrap();
        let debug = format!("{credentials:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret-value"));
    }

    #[test]
    fn challenge_equality_is_structural() {
        let first = BearerChallenge::new("https://auth", None, None).unwrap();
        let second = BearerChallenge::new("https://auth", None, None).unwrap();
        assert_eq!(first, second);
    }
}
