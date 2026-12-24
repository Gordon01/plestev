//! Talks to the USR-DR134 over its web interface: one HTTP/1.0 `GET` per connection with Basic
//! authentication. Saves take effect only after a restart, which the gateway starts without
//! replying, so a write is confirmed by seeing the gateway stop answering and then report the
//! settings.

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result};
use plestev_devices::gateway::dr134::{
    HTTP_PORT, Mac, Page, Parameters, RESTART_PATH, STATUS_PATH, Status,
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{self, Instant},
};
use tracing::debug;

use super::settings::{Plan, Settings};
use crate::net;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("gateway {gateway} did not reply to {page}")]
    NoReply { gateway: SocketAddr, page: String },
    #[error("gateway {gateway} refused user {user:?} or its password")]
    Unauthorized { gateway: SocketAddr, user: String },
    #[error("gateway {gateway} answered {page} with HTTP status {status}")]
    Status {
        gateway: SocketAddr,
        page: String,
        status: u16,
    },
    #[error("gateway {gateway} has MAC address {found}, not {expected}")]
    WrongDevice {
        gateway: SocketAddr,
        found: Mac,
        expected: Mac,
    },
    #[error("gateway {gateway} did not keep the {page} page as saved")]
    NotSaved { gateway: SocketAddr, page: Page },
    #[error(
        "gateway {gateway} kept answering for {} s after the restart request",
        timeout.as_secs_f64()
    )]
    NotRestarted {
        gateway: SocketAddr,
        timeout: Duration,
    },
    #[error(
        "gateway {gateway} did not report the new settings within {} s",
        timeout.as_secs_f64()
    )]
    NotApplied {
        gateway: SocketAddr,
        timeout: Duration,
    },
}

/// How long to wait for the gateway; the defaults suit the bench gateway.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// For each reply.
    pub reply: Duration,
    /// For the gateway to restart and report new settings after the restart request.
    pub restart: Duration,
    /// Between requests while waiting for the restart.
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            reply: Duration::from_secs(2),
            restart: Duration::from_secs(20),
            poll: Duration::from_millis(250),
        }
    }
}

/// A gateway's web interface and its login.
pub struct Gateway {
    address: SocketAddr,
    user: String,
    authorization: String,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Gateway")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Gateway {
    pub fn new(address: SocketAddr, user: &str, password: &str) -> Self {
        Self {
            address,
            user: user.to_owned(),
            authorization: format!("Basic {}", base64(format!("{user}:{password}").as_bytes())),
        }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The body of a `200 OK` reply.
    async fn get(&self, path: &str, timeout: Duration) -> Result<String> {
        let gateway = self.address;
        // Leave the query out of errors: a system page save carries the password.
        let page = path.split('?').next().unwrap_or(path).to_owned();
        let response = match time::timeout(timeout, self.exchange(path)).await {
            Ok(response) => response?,
            Err(_) => return Err(GatewayError::NoReply { gateway, page }.into()),
        };
        let response = String::from_utf8_lossy(&response);
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|status| status.parse().ok());
        match status {
            Some(200) => Ok(body.to_owned()),
            Some(401) => Err(GatewayError::Unauthorized {
                gateway,
                user: self.user.clone(),
            }
            .into()),
            Some(status) => Err(GatewayError::Status {
                gateway,
                page,
                status,
            }
            .into()),
            None => Err(GatewayError::NoReply { gateway, page }.into()),
        }
    }

    async fn exchange(&self, path: &str) -> Result<Vec<u8>> {
        let mut stream = TcpStream::connect(self.address)
            .await
            .with_context(|| format!("connect to the web interface at {}", self.address))?;
        let request = format!(
            "GET {path} HTTP/1.0\r\nHost: {}\r\nAuthorization: {}\r\n\r\n",
            self.address.ip(),
            self.authorization
        );
        stream
            .write_all(request.as_bytes())
            .await
            .with_context(|| format!("send a request to {}", self.address))?;
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .with_context(|| format!("receive a reply from {}", self.address))?;
        Ok(response)
    }
}

/// Standard base64 with padding, for Basic authentication.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .enumerate()
            .fold(0u32, |group, (index, &byte)| {
                group | u32::from(byte) << (16 - 8 * index)
            });
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(
                    ALPHABET[(group >> (18 - 6 * index) & 0x3F) as usize],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Resolves HOST or HOST:PORT to an IPv4 address, as the gateway has no IPv6; the port
/// defaults to the web port.
pub async fn resolve(host: &str) -> Result<SocketAddr> {
    net::resolve(host, HTTP_PORT)
        .await?
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .with_context(|| format!("gateway {host} has no IPv4 address"))
}

pub async fn read_status(gateway: &Gateway, timing: Timing) -> Result<Status> {
    let html = gateway.get(STATUS_PATH, timing.reply).await?;
    Status::parse(&html).with_context(|| format!("read the status of gateway {}", gateway.address))
}

pub async fn read_parameters(gateway: &Gateway, timing: Timing) -> Result<Parameters> {
    let [port, modbus, system] = Page::ALL;
    let port = gateway.get(&port.path(), timing.reply).await?;
    let modbus = gateway.get(&modbus.path(), timing.reply).await?;
    let system = gateway.get(&system.path(), timing.reply).await?;
    Parameters::parse([&port, &modbus, &system])
        .with_context(|| format!("read the settings of gateway {}", gateway.address))
}

/// Reads the gateway and works out what the settings would change, without writing.
pub async fn plan(
    gateway: Gateway,
    mac: Option<Mac>,
    settings: &Settings,
    timing: Timing,
) -> Result<Plan> {
    if let Some(expected) = mac {
        let found = read_status(&gateway, timing).await?.mac;
        if found != expected {
            return Err(GatewayError::WrongDevice {
                gateway: gateway.address,
                found,
                expected,
            }
            .into());
        }
    }
    let current = read_parameters(&gateway, timing).await?;
    let mut desired = current.clone();
    settings.apply(&mut desired);
    Ok(Plan {
        gateway,
        settings: settings.clone(),
        current,
        desired,
    })
}

/// Saves the pages a plan changes and checks that they read back as saved, then restarts the
/// gateway and reads it until it reports the settings, and returns what it reports.
pub async fn commit(plan: &Plan, timing: Timing) -> Result<Parameters> {
    let gateway = &plan.gateway;
    let address = gateway.address;
    if plan.is_noop() {
        return Ok(plan.current.clone());
    }
    for page in plan.desired.changed_pages(&plan.current) {
        gateway
            .get(&plan.desired.save_path(page), timing.reply)
            .await
            .with_context(|| format!("save the {page} page of gateway {address}"))?;
    }
    let saved = read_parameters(gateway, timing).await?;
    if let Some(&page) = saved.changed_pages(&plan.desired).first() {
        return Err(GatewayError::NotSaved {
            gateway: address,
            page,
        }
        .into());
    }

    let deadline = Instant::now() + timing.restart;
    if let Err(error) = gateway.get(RESTART_PATH, timing.poll).await {
        debug!(%address, "no reply to the restart request, as expected: {error:#}");
    }
    while gateway.get(STATUS_PATH, timing.reply).await.is_ok() {
        if Instant::now() >= deadline {
            return Err(GatewayError::NotRestarted {
                gateway: address,
                timeout: timing.restart,
            }
            .into());
        }
        time::sleep(timing.poll).await;
    }
    loop {
        time::sleep(timing.poll).await;
        match read_parameters(gateway, timing).await {
            Ok(parameters) if plan.settings.applied(&parameters) => return Ok(parameters),
            Ok(_) => debug!(%address, "gateway does not report the settings yet"),
            Err(error) => debug!(%address, "gateway still restarting: {error:#}"),
        }
        if Instant::now() >= deadline {
            return Err(GatewayError::NotApplied {
                gateway: address,
                timeout: timing.restart,
            }
            .into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use plestev_devices::gateway::dr134::{DEFAULT_PASSWORD, DEFAULT_USER, ModbusMode};
    use plestev_sim::gateway::dr134::{BENCH_AUTHORIZATION, WebSimulator};

    use super::*;

    const RESTART: Duration = Duration::from_millis(100);
    const FAST: Timing = Timing {
        reply: Duration::from_millis(500),
        restart: Duration::from_secs(2),
        poll: Duration::from_millis(10),
    };

    fn settings() -> Settings {
        Settings {
            name: Some("plestev".parse().unwrap()),
            mode: Some(ModbusMode::MultiHost),
            poll_interval_ms: NonZeroU16::new(200),
            ..Settings::default()
        }
    }

    fn bench(simulator: &WebSimulator) -> Gateway {
        Gateway::new(simulator.address(), DEFAULT_USER, DEFAULT_PASSWORD)
    }

    fn reason<E: std::error::Error + Send + Sync + 'static>(error: &anyhow::Error) -> &E {
        error
            .downcast_ref()
            .unwrap_or_else(|| panic!("unexpected error: {error:#}"))
    }

    #[test]
    fn authorization_is_basic_base64() {
        let gateway = Gateway::new("192.0.2.1:80".parse().unwrap(), "admin", "admin");
        assert_eq!(gateway.authorization, BENCH_AUTHORIZATION);
        assert_eq!(
            base64(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b""), "");
    }

    #[tokio::test]
    async fn commit_saves_restarts_and_waits_until_the_gateway_reports_the_settings() {
        let simulator = WebSimulator::start(RESTART).await.unwrap();
        let gateway = bench(&simulator);
        let mac = read_status(&gateway, FAST).await.unwrap().mac;

        let plan = plan(gateway, Some(mac), &settings(), FAST).await.unwrap();
        assert_eq!(simulator.parameters(), Parameters::bench());
        assert_eq!(
            plan.changes()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "name: DR134 -> plestev",
                "mode: simple -> multi-host",
                "poll_interval_ms: 100 -> 200",
            ]
        );

        let started = Instant::now();
        let reported = commit(&plan, FAST).await.unwrap();
        assert!(started.elapsed() >= RESTART);
        assert_eq!(reported, plan.desired);
        assert_eq!(simulator.parameters(), plan.desired);

        let again = super::plan(bench(&simulator), Some(mac), &settings(), FAST)
            .await
            .unwrap();
        assert!(again.is_noop());
    }

    #[tokio::test]
    async fn plan_refuses_another_device_and_a_wrong_login() {
        let simulator = WebSimulator::start(RESTART).await.unwrap();
        let other: Mac = "00-00-00-00-00-01".parse().unwrap();
        let error = plan(bench(&simulator), Some(other), &settings(), FAST)
            .await
            .unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::WrongDevice { expected, .. } if *expected == other
        ));

        let wrong = Gateway::new(simulator.address(), "admin", "guess");
        let error = plan(wrong, None, &settings(), FAST).await.unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::Unauthorized { user, .. } if user == "admin"
        ));
    }

    #[tokio::test]
    async fn commit_reports_a_lost_save_and_a_gateway_that_does_not_restart() {
        let simulator = WebSimulator::start(RESTART).await.unwrap();
        let gateway = bench(&simulator);
        simulator.ignore_saves(true);
        let plan = plan(gateway, None, &settings(), FAST).await.unwrap();
        let error = commit(&plan, FAST).await.unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::NotSaved {
                page: Page::Modbus,
                ..
            }
        ));
        assert_eq!(simulator.parameters(), Parameters::bench());

        simulator.ignore_saves(false);
        simulator.ignore_restarts(true);
        let timing = Timing {
            restart: Duration::from_millis(200),
            ..FAST
        };
        let error = commit(&plan, timing).await.unwrap_err();
        assert!(matches!(reason(&error), GatewayError::NotRestarted { .. }));
        assert_eq!(simulator.parameters(), plan.desired);
    }

    #[tokio::test]
    async fn get_reports_a_silent_gateway() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = Gateway::new(silent.local_addr().unwrap(), "admin", "admin");
        let error = read_status(&gateway, FAST).await.unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::NoReply { page, .. } if page == STATUS_PATH
        ));
    }

    #[tokio::test]
    async fn resolve_defaults_to_the_web_port_and_ipv4() {
        assert_eq!(
            resolve("localhost").await.unwrap(),
            SocketAddr::from(([127, 0, 0, 1], HTTP_PORT))
        );
    }
}
