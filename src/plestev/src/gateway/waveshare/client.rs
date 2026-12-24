//! Talks to gateways over the UDP management port. A gateway never answers a write: it
//! restarts silently, so a write is confirmed by reading the parameters back.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result};
use plestev_devices::gateway::waveshare::{Block, DeviceId, MANAGEMENT_PORT, Packet};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    time::{self, Instant},
};
use tracing::debug;

use super::settings::{Plan, Settings};
use crate::net;

const READ_ATTEMPTS: usize = 3;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("gateway {gateway} did not answer {attempts} searches on its management port")]
    NoAnswer {
        gateway: SocketAddr,
        attempts: usize,
    },
    #[error("gateway {gateway} has device ID {found}, not {expected}")]
    WrongDevice {
        gateway: SocketAddr,
        found: DeviceId,
        expected: DeviceId,
    },
    #[error(
        "gateway {gateway} needs a key for changes, which plestev cannot send; turn off \
         \"key to modify\" in Vircom"
    )]
    KeyRequired { gateway: SocketAddr },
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
    /// For the gateway to restart and report new settings after a write.
    pub restart: Duration,
    /// Between reads while waiting for the restart.
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            reply: Duration::from_secs(1),
            restart: Duration::from_secs(15),
            poll: Duration::from_secs(1),
        }
    }
}

/// Resolves HOST or HOST:PORT to an IPv4 address, as the gateway has no IPv6; the port
/// defaults to the management port.
pub async fn resolve(host: &str) -> Result<SocketAddr> {
    net::resolve(host, MANAGEMENT_PORT)
        .await?
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .with_context(|| format!("gateway {host} has no IPv4 address"))
}

async fn socket() -> Result<UdpSocket> {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .context("bind a UDP socket for the gateway management port")
}

async fn send(socket: &UdpSocket, packet: Packet, to: SocketAddr) -> Result<()> {
    socket
        .send_to(&packet.encode(), to)
        .await
        .with_context(|| format!("send to the management port at {to}"))?;
    Ok(())
}

/// The next packet from `from`, or from anyone, until the deadline.
async fn receive(
    socket: &UdpSocket,
    from: Option<IpAddr>,
    deadline: Instant,
) -> Result<Option<(SocketAddr, Packet)>> {
    let mut buffer = [0; 1500];
    loop {
        let Ok(received) = time::timeout_at(deadline, socket.recv_from(&mut buffer)).await else {
            return Ok(None);
        };
        let (len, peer) = received.context("receive from the gateway management port")?;
        if from.is_some_and(|ip| ip != peer.ip()) {
            continue;
        }
        if let Some(packet) = Packet::decode(&buffer[..len]) {
            return Ok(Some((peer, packet)));
        }
    }
}

pub async fn read(gateway: SocketAddr, timing: Timing) -> Result<Block> {
    let socket = socket().await?;
    for _ in 0..READ_ATTEMPTS {
        send(&socket, Packet::Search, gateway).await?;
        let deadline = Instant::now() + timing.reply;
        while let Some((_, packet)) = receive(&socket, Some(gateway.ip()), deadline).await? {
            if let Packet::Parameters(block) = packet {
                return Ok(block);
            }
        }
    }
    Err(GatewayError::NoAnswer {
        gateway,
        attempts: READ_ATTEMPTS,
    }
    .into())
}

/// Collects the gateways that answer a search sent to `to`, once each.
pub async fn discover(to: SocketAddr, wait: Duration) -> Result<Vec<(SocketAddr, Block)>> {
    let socket = socket().await?;
    socket
        .set_broadcast(true)
        .context("allow broadcasts on the management socket")?;
    send(&socket, Packet::Search, to).await?;
    let deadline = Instant::now() + wait;
    let mut found: Vec<(SocketAddr, Block)> = Vec::new();
    while let Some((peer, packet)) = receive(&socket, None, deadline).await? {
        if let Packet::Parameters(block) = packet
            && !found
                .iter()
                .any(|(_, known)| known.device_id() == block.device_id())
        {
            found.push((peer, block));
        }
    }
    Ok(found)
}

/// Reads the gateway and works out what the settings would change, without writing.
pub async fn plan(
    gateway: SocketAddr,
    device_id: Option<DeviceId>,
    settings: &Settings,
    timing: Timing,
) -> Result<Plan> {
    let current = read(gateway, timing).await?;
    if let Some(expected) = device_id
        && current.device_id() != expected
    {
        return Err(GatewayError::WrongDevice {
            gateway,
            found: current.device_id(),
            expected,
        }
        .into());
    }
    let mut desired = current.clone();
    settings
        .apply(&mut desired)
        .with_context(|| format!("apply the settings to gateway {gateway}"))?;
    Ok(Plan {
        gateway,
        settings: settings.clone(),
        current,
        desired,
    })
}

/// Writes a plan unless it changes nothing, then reads the gateway until it reports the
/// settings after its restart, and returns what it reports.
pub async fn commit(plan: &Plan, timing: Timing) -> Result<Block> {
    let gateway = plan.gateway;
    if plan.is_noop() {
        return Ok(plan.current.clone());
    }
    if plan.current.key_required() {
        return Err(GatewayError::KeyRequired { gateway }.into());
    }
    send(
        &socket().await?,
        Packet::Write(plan.desired.clone()),
        gateway,
    )
    .await?;
    let deadline = Instant::now() + timing.restart;
    loop {
        time::sleep(timing.poll).await;
        match read(gateway, timing).await {
            Ok(block) => {
                let mut pending = block.clone();
                if plan.settings.apply(&mut pending).is_ok() && pending == block {
                    return Ok(block);
                }
            }
            Err(error) => debug!(%gateway, "gateway still restarting: {error:#}"),
        }
        if Instant::now() >= deadline {
            return Err(GatewayError::NotApplied {
                gateway,
                timeout: timing.restart,
            }
            .into());
        }
    }
}

#[cfg(test)]
mod tests {
    use plestev_devices::gateway::waveshare::Mode;
    use plestev_sim::gateway::waveshare::ManagementSimulator;

    use super::*;
    use crate::gateway::waveshare::SettingsError;

    const RESTART: Duration = Duration::from_millis(50);
    const FAST: Timing = Timing {
        reply: Duration::from_millis(100),
        restart: Duration::from_millis(500),
        poll: Duration::from_millis(10),
    };

    fn settings() -> Settings {
        Settings {
            name: Some("plestev".parse().unwrap()),
            mode: Some(Mode::MultiHost),
            multi_host_wait_ms: Some(262.try_into().unwrap()),
            bus_idle_ms: Some(20),
            ..Settings::default()
        }
    }

    fn reason<E: std::error::Error + Send + Sync + 'static>(error: &anyhow::Error) -> &E {
        error
            .downcast_ref()
            .unwrap_or_else(|| panic!("unexpected error: {error:#}"))
    }

    #[tokio::test]
    async fn plan_changes_nothing_and_commit_waits_until_the_restarted_gateway_reports_it() {
        let gateway = ManagementSimulator::start(RESTART).await.unwrap();
        let id = gateway.block().device_id();

        let plan = plan(gateway.address(), Some(id), &settings(), FAST)
            .await
            .unwrap();
        assert_eq!(gateway.block(), Block::bench());
        assert_eq!(
            plan.changes()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "name: WSDEV0001 -> plestev",
                "mode: simple -> multi-host",
                "multi_host_wait_ms: 0 -> 288",
            ]
        );

        let reported = commit(&plan, FAST).await.unwrap();
        assert_eq!(reported, gateway.block());
        assert_eq!(reported.mode(), Mode::MultiHost);

        let again = super::plan(gateway.address(), Some(id), &settings(), FAST)
            .await
            .unwrap();
        assert!(again.is_noop());
    }

    #[tokio::test]
    async fn plan_refuses_another_device_and_settings_the_gateway_cannot_take() {
        let gateway = ManagementSimulator::start(RESTART).await.unwrap();
        let other: DeviceId = "00-00-00-00-00-01".parse().unwrap();
        let error = plan(gateway.address(), Some(other), &settings(), FAST)
            .await
            .unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::WrongDevice { expected, .. } if *expected == other
        ));

        let wait_only = Settings {
            multi_host_wait_ms: Some(512.try_into().unwrap()),
            ..Settings::default()
        };
        let error = plan(gateway.address(), None, &wait_only, FAST)
            .await
            .unwrap_err();
        assert!(matches!(reason(&error), SettingsError::Mode(_)));
    }

    #[tokio::test]
    async fn commit_reports_a_lost_write_and_a_gateway_that_needs_a_key() {
        let gateway = ManagementSimulator::start(RESTART).await.unwrap();
        gateway.drop_writes(true);
        let plan = plan(gateway.address(), None, &settings(), FAST)
            .await
            .unwrap();
        let error = commit(&plan, FAST).await.unwrap_err();
        assert!(matches!(reason(&error), GatewayError::NotApplied { .. }));
        assert_eq!(gateway.block(), Block::bench());

        let mut locked = Block::bench();
        locked.set_key_required(true);
        gateway.set_block(locked.clone());
        gateway.drop_writes(false);
        let plan = super::plan(gateway.address(), None, &settings(), FAST)
            .await
            .unwrap();
        let error = commit(&plan, FAST).await.unwrap_err();
        assert!(matches!(reason(&error), GatewayError::KeyRequired { .. }));
        assert_eq!(gateway.block(), locked);
    }

    #[tokio::test]
    async fn read_gives_up_on_a_silent_gateway() {
        let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let timing = Timing {
            reply: Duration::from_millis(20),
            ..FAST
        };
        let error = read(silent.local_addr().unwrap(), timing)
            .await
            .unwrap_err();
        assert!(matches!(
            reason(&error),
            GatewayError::NoAnswer {
                attempts: READ_ATTEMPTS,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn discover_collects_the_gateways_that_answer() {
        let gateway = ManagementSimulator::start(RESTART).await.unwrap();
        let found = discover(gateway.address(), Duration::from_millis(100))
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, Block::bench());
    }

    #[tokio::test]
    async fn resolve_defaults_to_the_management_port_and_ipv4() {
        assert_eq!(
            resolve("localhost").await.unwrap(),
            SocketAddr::from((Ipv4Addr::LOCALHOST, MANAGEMENT_PORT))
        );
    }
}
