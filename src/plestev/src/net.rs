//! Host names as the command line and the configuration take them.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, ensure};
use tokio::net::lookup_host;

const MODBUS_PORT: u16 = 502;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Endpoint {
    Ip(SocketAddr),
    Name(String, u16),
}

impl Endpoint {
    /// Parses HOST or HOST:PORT without DNS. An IPv6 address needs brackets to carry a port.
    fn parse(host: &str, default_port: u16) -> Result<Self> {
        if let Ok(address) = host.parse::<SocketAddr>() {
            ensure!(address.port() != 0, "{host} has an invalid port");
            return Ok(Self::Ip(address));
        }
        let bare = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(ip) = bare.parse::<IpAddr>() {
            ensure!(default_port != 0, "{host} has an invalid default port");
            return Ok(Self::Ip(SocketAddr::new(ip, default_port)));
        }
        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (
                name,
                port.parse()
                    .with_context(|| format!("{host} has an invalid port"))?,
            ),
            None => (host, default_port),
        };
        ensure!(port != 0, "{host} has an invalid port");
        ensure!(
            !name.is_empty()
                && !name.contains([':', '[', ']'])
                && !name.contains(char::is_whitespace),
            "{host:?} has an invalid host name"
        );
        Ok(Self::Name(name.to_ascii_lowercase(), port))
    }

    pub(crate) async fn resolve(&self) -> Result<Vec<SocketAddr>> {
        match self {
            Self::Ip(address) => Ok(vec![*address]),
            Self::Name(host, port) => Ok(lookup_host((host.as_str(), *port))
                .await
                .with_context(|| format!("resolve {self}"))?
                .collect()),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(address) => address.fmt(formatter),
            Self::Name(host, port) => write!(formatter, "{host}:{port}"),
        }
    }
}

pub(crate) fn modbus_endpoint(host: &str) -> Result<Endpoint> {
    Endpoint::parse(host, MODBUS_PORT)
}

/// Resolves HOST or HOST:PORT. Callers pick the address family they need.
pub(crate) async fn resolve(host: &str, default_port: u16) -> Result<Vec<SocketAddr>> {
    Endpoint::parse(host, default_port)?.resolve().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_addresses_and_names_with_or_without_a_port() {
        let resolve = async |host| resolve(host, 502).await.unwrap();
        assert_eq!(
            resolve("192.0.2.1").await,
            ["192.0.2.1:502".parse().unwrap()]
        );
        assert_eq!(
            resolve("192.0.2.1:1092").await,
            ["192.0.2.1:1092".parse().unwrap()]
        );
        assert_eq!(resolve("::1").await, ["[::1]:502".parse().unwrap()]);
        assert_eq!(resolve("[::1]").await, ["[::1]:502".parse().unwrap()]);
        assert_eq!(resolve("[::1]:1092").await, ["[::1]:1092".parse().unwrap()]);
        assert!(
            resolve("localhost")
                .await
                .iter()
                .all(|address| address.port() == 502 && address.ip().is_loopback())
        );
        assert!(
            resolve("localhost:1092")
                .await
                .contains(&"127.0.0.1:1092".parse().unwrap())
        );
        assert!(super::resolve("localhost:port", 502).await.is_err());
        assert!(super::resolve("::1", 0).await.is_err());
    }
}
