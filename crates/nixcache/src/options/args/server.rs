use std::net::{AddrParseError, SocketAddr};

use clap::Args;

pub const DEFAULT_SERVER_LISTEN: &str = "127.0.0.1";
pub const DEFAULT_SERVER_PORT: u16 = 37515;

/// 网络监听与绑定参数组
#[derive(Args, Debug, Clone, Default)]
pub struct ServerBindArgs {
    #[arg(long, help = "Address to listen on")]
    pub listen: Option<String>,

    #[arg(long, help = "Port to listen on")]
    pub port: Option<u16>,
}

impl ServerBindArgs {
    /// 解析监听地址（默认 127.0.0.1）
    pub fn resolve_listen(&self) -> String {
        self.listen
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| DEFAULT_SERVER_LISTEN.to_string())
    }

    /// 解析监听端口（默认 37515）
    pub fn resolve_port(&self) -> u16 {
        self.port.unwrap_or(DEFAULT_SERVER_PORT)
    }

    /// 同时解析 (listen, port)
    pub fn resolve(&self, default_listen: &str, default_port: u16) -> (String, u16) {
        let listen = self
            .listen
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| default_listen.to_string());

        let port = self.port.unwrap_or(default_port);

        (listen, port)
    }

    /// 解析为 SocketAddr
    pub fn socket_addr(&self) -> Result<SocketAddr, AddrParseError> {
        let (listen, port) = self.resolve(DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT);
        format!("{}:{}", listen, port).parse()
    }
}

#[cfg(test)]
mod tests {

    use super::{DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT, ServerBindArgs};

    #[test]
    fn test_server_bind_resolution() {
        let empty = ServerBindArgs::default();
        let (l, p) = empty.resolve(DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT);
        assert_eq!(l, DEFAULT_SERVER_LISTEN);
        assert_eq!(p, DEFAULT_SERVER_PORT);

        let explicit = ServerBindArgs {
            listen: Some("0.0.0.0".to_string()),
            port: Some(8080),
        };
        let (l, p) = explicit.resolve(DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT);
        assert_eq!(l, "0.0.0.0");
        assert_eq!(p, 8080);
    }
}
