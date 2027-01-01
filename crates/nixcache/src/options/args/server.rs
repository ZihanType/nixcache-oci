use std::{
    net::{AddrParseError, IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU16,
};

use clap::Args;

pub const DEFAULT_SERVER_LISTEN: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const DEFAULT_SERVER_PORT: u16 = 37515;

// 单独传入地址和端口。方括号仅适用于 IPv6，避免把损坏的值回退成默认地址。
fn address(raw: &str) -> Result<IpAddr, AddrParseError> {
    let raw = raw.trim();
    if let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().map(IpAddr::V6);
    }
    raw.parse()
}

#[derive(Args, Debug, Clone, Default)]
pub struct ServerBindArgs {
    #[arg(long, value_parser=address, help = "Address to listen on")]
    listen: Option<IpAddr>,
    #[arg(long, help = "Port to listen on")]
    port: Option<u16>,
}

impl ServerBindArgs {
    pub(crate) fn loopback(port: NonZeroU16) -> Self {
        Self {
            listen: Some(DEFAULT_SERVER_LISTEN),
            port: Some(port.get()),
        }
    }

    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(
            self.listen.unwrap_or(DEFAULT_SERVER_LISTEN),
            self.port.unwrap_or(DEFAULT_SERVER_PORT),
        )
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::Cli;

    #[test]
    fn only_omitted_addresses_receive_the_default() {
        assert_eq!(
            ServerBindArgs::default().socket_addr(),
            SocketAddr::new(DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT)
        );
        for invalid in ["", "  ", "[127.0.0.1]", "0.0.0.0:1234"] {
            assert!(
                Cli::try_parse_from([
                    "nixcache",
                    "proxy",
                    "--repo",
                    "user/name",
                    "--listen",
                    invalid
                ])
                .is_err()
            );
        }
        for valid in ["::1", "[::1]"] {
            assert_eq!(address(valid).unwrap(), IpAddr::V6(Ipv6Addr::LOCALHOST));
        }
    }
}
