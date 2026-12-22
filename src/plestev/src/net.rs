//! Host names as the command line and the configuration take them.

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result};
use tokio::net::lookup_host;

/// Resolves HOST or HOST:PORT; a bare host gets `default_port`. An IPv6 address needs
/// brackets to carry a port, as in `[::1]:502`. Callers pick the address family they need.
pub async fn resolve(host: &str, default_port: u16) -> Result<Vec<SocketAddr>> {
    if let Ok(address) = host.parse::<SocketAddr>() {
        return Ok(vec![address]);
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, default_port)]);
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (
            name,
            port.parse()
                .with_context(|| format!("{host} has an invalid port"))?,
        ),
        None => (host, default_port),
    };
    Ok(lookup_host((name, port))
        .await
        .with_context(|| format!("resolve {host}"))?
        .collect())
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
    }
}
