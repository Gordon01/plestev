//! Sets up the serial gateway over its UDP management port (see `docs/gateway/`): finds
//! gateways, shows their parameters and applies settings, checking them after the gateway
//! restarts.

use std::{
    fmt::{self, Write as _},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};
use plestev_devices::gateway::{
    BLOCK_LEN, Block, DeviceId, MANAGEMENT_PORT, Mode, Packet, Parity, Protocol,
};
use plestev_sim::gateway::ManagementSimulator;
use serde::{Deserialize, Deserializer};
use tokio::{
    net::{UdpSocket, lookup_host},
    time::{self, Instant},
};
use tracing::{debug, info};

use crate::config::GatewayConfig;

const READ_ATTEMPTS: usize = 3;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Find gateways on the local network by broadcasting a search.
    Discover {
        /// Where to send the search; macOS may need the subnet's broadcast address, such as
        /// 192.168.1.255.
        #[arg(long, default_value_t = Ipv4Addr::BROADCAST)]
        broadcast: Ipv4Addr,
        /// How long to collect replies, in milliseconds.
        #[arg(long, default_value_t = 2000)]
        wait_ms: u64,
    },
    /// Show a gateway's parameters.
    Show {
        #[command(flatten)]
        target: Target,
        /// Also dump the raw parameter block.
        #[arg(long)]
        raw: bool,
    },
    /// Change a gateway's settings; the gateway restarts to apply them.
    Set {
        #[command(flatten)]
        target: Target,
        /// Refuse to write unless the gateway has this device ID, as `show` prints it.
        #[arg(long)]
        device_id: Option<DeviceId>,
        /// Show what would change without writing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        settings: Settings,
    },
}

#[derive(Debug, Args)]
pub struct Target {
    /// Gateway as HOST or HOST:PORT; the management port defaults to 1092.
    #[arg(long, env = "PLESTEV_GATEWAY")]
    pub host: Option<String>,
    /// Use an in-process simulated gateway instead of --host.
    #[arg(long)]
    pub simulate: bool,
}

/// A resolved target; keeps the simulator alive when `--simulate` is used.
struct Opened {
    address: SocketAddr,
    _simulator: Option<ManagementSimulator>,
}

impl Target {
    async fn open(&self) -> Result<Opened> {
        if self.simulate {
            let simulator = ManagementSimulator::start().await?;
            eprintln!("simulated gateway on {}", simulator.address());
            return Ok(Opened {
                address: simulator.address(),
                _simulator: Some(simulator),
            });
        }
        let host = self
            .host
            .as_deref()
            .context("pass --host HOST (or set PLESTEV_GATEWAY), or --simulate")?;
        Ok(Opened {
            address: resolve(host).await?,
            _simulator: None,
        })
    }
}

/// The settings plestev manages. Network settings stay with Vircom, because a wrong address
/// would cut the gateway off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Name shown in Vircom, up to 9 ASCII characters.
    #[arg(long)]
    pub name: Option<String>,
    /// TCP port for Modbus TCP clients.
    #[arg(long)]
    pub modbus_port: Option<u16>,
    /// Serial baud rate.
    #[arg(long)]
    pub baud: Option<u32>,
    /// none, odd, even, mark or space.
    #[arg(long)]
    #[serde(deserialize_with = "parse")]
    pub parity: Option<Parity>,
    #[arg(long)]
    pub data_bits: Option<u8>,
    #[arg(long)]
    pub stop_bits: Option<u8>,
    /// modbus-tcp converts Modbus TCP to RTU; none passes bytes through; or realcom.
    #[arg(long)]
    #[serde(deserialize_with = "parse")]
    pub protocol: Option<Protocol>,
    /// How the gateway shares the serial bus: simple, multi-host, storage or
    /// client-and-slave. Every mode but simple needs a multi-host wait.
    #[arg(long)]
    #[serde(deserialize_with = "parse")]
    pub mode: Option<Mode>,
    /// How long a queued request waits for its reply; rounded up to 32 ms steps.
    #[arg(long)]
    pub multi_host_wait_ms: Option<u16>,
    /// How long the bus must be quiet before the gateway sends.
    #[arg(long)]
    pub bus_idle_ms: Option<u8>,
    /// The silence that ends a serial frame.
    #[arg(long)]
    pub packet_interval_ms: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub setting: &'static str,
    pub from: String,
    pub to: String,
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} -> {}", self.setting, self.from, self.to)
    }
}

impl Settings {
    /// Applies the settings to a block and lists the settings whose values changed.
    pub fn apply(&self, block: &mut Block) -> Result<Vec<Change>> {
        fn invalid(setting: &'static str) -> impl Fn(String) -> anyhow::Error {
            move |error| anyhow!("{setting}: {error}")
        }
        let before = settings_of(block);
        if let Some(name) = &self.name {
            block.set_name(name).map_err(invalid("name"))?;
        }
        if let Some(port) = self.modbus_port {
            block.set_local_port(port).map_err(invalid("modbus_port"))?;
        }
        if let Some(baud) = self.baud {
            block.set_baud(baud).map_err(invalid("baud"))?;
        }
        if let Some(parity) = self.parity {
            block.set_parity(parity);
        }
        if let Some(bits) = self.data_bits {
            block.set_data_bits(bits).map_err(invalid("data_bits"))?;
        }
        if let Some(bits) = self.stop_bits {
            block.set_stop_bits(bits).map_err(invalid("stop_bits"))?;
        }
        if let Some(protocol) = self.protocol {
            block.set_protocol(protocol);
        }
        if let Some(interval) = self.packet_interval_ms {
            block.set_packet_interval_ms(interval);
        }
        if let Some(idle) = self.bus_idle_ms {
            block.set_bus_idle_ms(idle);
        }
        match (self.mode, self.multi_host_wait_ms) {
            (Some(mode), wait) => block.set_mode(mode, wait).map_err(invalid("mode"))?,
            (None, Some(wait)) => block
                .set_multi_host_wait_ms(wait)
                .map_err(invalid("multi_host_wait_ms"))?,
            (None, None) => {}
        }
        block.validate().map_err(anyhow::Error::msg)?;
        Ok(before
            .into_iter()
            .zip(settings_of(block))
            .filter(|(before, after)| before.1 != after.1)
            .map(|((setting, from), (_, to))| Change { setting, from, to })
            .collect())
    }

    /// Checks the values without a gateway, as if applied to one in simple mode, so a mode
    /// other than simple must come with its wait.
    pub fn validate(&self) -> Result<()> {
        self.apply(&mut Block::bench()).map(drop)
    }
}

/// Every managed setting by its configuration name, as the block holds it.
fn settings_of(block: &Block) -> [(&'static str, String); 11] {
    fn known(value: Option<impl fmt::Display>) -> String {
        value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    }
    [
        ("name", block.name()),
        ("modbus_port", block.local_port().to_string()),
        ("baud", known(block.baud())),
        ("parity", known(block.parity())),
        ("data_bits", known(block.data_bits())),
        ("stop_bits", block.stop_bits().to_string()),
        ("protocol", known(block.protocol())),
        ("mode", block.mode().to_string()),
        ("multi_host_wait_ms", block.multi_host_wait_ms().to_string()),
        ("bus_idle_ms", block.bus_idle_ms().to_string()),
        ("packet_interval_ms", block.packet_interval_ms().to_string()),
    ]
}

/// Deserializes an optional value from its string form.
pub fn parse<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err = String>,
{
    String::deserialize(deserializer)?
        .parse()
        .map(Some)
        .map_err(serde::de::Error::custom)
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

/// Accepts HOST or HOST:PORT; the port defaults to the management port.
pub async fn resolve(host: &str) -> Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, MANAGEMENT_PORT));
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (
            name,
            port.parse()
                .with_context(|| format!("gateway {host} has an invalid port"))?,
        ),
        None => (host, MANAGEMENT_PORT),
    };
    lookup_host((name, port))
        .await
        .with_context(|| format!("resolve gateway {host}"))?
        .find(SocketAddr::is_ipv4)
        .with_context(|| format!("gateway {host} has no IPv4 address"))
}

async fn socket() -> Result<UdpSocket> {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .context("bind a UDP socket for the gateway management port")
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
        socket
            .send_to(&Packet::Search.encode(), gateway)
            .await
            .with_context(|| format!("send a search to {gateway}"))?;
        let deadline = Instant::now() + timing.reply;
        while let Some((_, packet)) = receive(&socket, Some(gateway.ip()), deadline).await? {
            if let Packet::Parameters(block) = packet {
                return Ok(block);
            }
        }
    }
    bail!("gateway {gateway} did not answer {READ_ATTEMPTS} searches on its management port")
}

/// Collects the gateways that answer a search sent to `to`, once each.
pub async fn discover(to: SocketAddr, wait: Duration) -> Result<Vec<(SocketAddr, Block)>> {
    let socket = socket().await?;
    socket
        .set_broadcast(true)
        .context("allow broadcasts on the management socket")?;
    socket
        .send_to(&Packet::Search.encode(), to)
        .await
        .with_context(|| format!("send a search to {to}"))?;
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

/// Sends a write; `false` when the gateway did not reply, which does not mean it ignored it.
async fn write(gateway: SocketAddr, block: &Block, timing: Timing) -> Result<bool> {
    let socket = socket().await?;
    socket
        .send_to(&Packet::Write(block.clone()).encode(), gateway)
        .await
        .with_context(|| format!("send a write to {gateway}"))?;
    let deadline = Instant::now() + timing.reply;
    while let Some((_, packet)) = receive(&socket, Some(gateway.ip()), deadline).await? {
        match packet {
            Packet::Parameters(reply) if reply.device_id() == block.device_id() => return Ok(true),
            Packet::Refused => bail!("gateway {gateway} refused the write: changes need a key"),
            _ => {}
        }
    }
    Ok(false)
}

#[derive(Debug)]
pub struct Report {
    /// The parameters the gateway reports, after the write if there was one.
    pub block: Block,
    pub changes: Vec<Change>,
    pub written: bool,
}

/// Brings a gateway to the settings: reads it, writes only if a setting differs, then reads
/// again until the gateway reports every setting.
pub async fn ensure(
    gateway: SocketAddr,
    device_id: Option<DeviceId>,
    settings: &Settings,
    dry_run: bool,
    timing: Timing,
) -> Result<Report> {
    let block = read(gateway, timing).await?;
    if let Some(expected) = device_id
        && block.device_id() != expected
    {
        bail!(
            "gateway {gateway} has device ID {}, not {expected}",
            block.device_id()
        );
    }
    let mut desired = block.clone();
    let changes = settings.apply(&mut desired)?;
    if changes.is_empty() || dry_run {
        return Ok(Report {
            block,
            changes,
            written: false,
        });
    }
    if block.key_required() {
        bail!(
            "gateway {gateway} needs a key for changes, which plestev cannot send; \
             turn off \"key to modify\" in Vircom"
        );
    }
    let acknowledged = write(gateway, &desired, timing).await?;
    if !acknowledged {
        debug!(%gateway, "no reply to the write; reading back to check it");
    }
    let deadline = Instant::now() + timing.restart;
    loop {
        time::sleep(timing.poll).await;
        match read(gateway, timing).await {
            Ok(block) => {
                if settings
                    .apply(&mut block.clone())
                    .is_ok_and(|pending| pending.is_empty())
                {
                    return Ok(Report {
                        block,
                        changes,
                        written: true,
                    });
                }
            }
            Err(error) => debug!(%error, "gateway still restarting"),
        }
        if Instant::now() >= deadline {
            bail!(
                "gateway {gateway} did not report the new settings within {} s{}",
                timing.restart.as_secs_f64(),
                if acknowledged {
                    ""
                } else {
                    " and never answered the write"
                }
            );
        }
    }
}

/// Applies the configured settings at service start.
pub async fn apply_config(config: &GatewayConfig) -> Result<Report> {
    let gateway = resolve(&config.host).await?;
    info!(%gateway, "checking serial gateway settings");
    ensure(
        gateway,
        config.device_id,
        &config.settings,
        false,
        Timing::default(),
    )
    .await
}

pub fn describe(block: &Block) -> String {
    let unknown = |value: Option<String>| value.unwrap_or_else(|| "unknown".to_owned());
    let identity = [
        ("device_id", block.device_id().to_string()),
        ("device_type", block.device_type()),
        ("firmware", block.firmware()),
        (
            "ip",
            format!(
                "{} ({})",
                block.ip(),
                if block.dhcp() { "DHCP" } else { "static" }
            ),
        ),
        ("netmask", block.netmask().to_string()),
        ("default_gateway", block.default_gateway().to_string()),
        (
            "work_mode",
            unknown(block.work_mode().map(|mode| mode.to_string())),
        ),
        ("http_port", block.http_port().to_string()),
        ("max_frame", block.max_frame().to_string()),
        (
            "key_required",
            if block.key_required() { "yes" } else { "no" }.to_owned(),
        ),
    ];
    let mut out = String::new();
    let traffic = block.traffic().map(|traffic| {
        [
            ("from_network", format!("{} bytes", traffic.from_network)),
            ("from_serial", format!("{} bytes", traffic.from_serial)),
        ]
    });
    for (heading, lines) in [
        ("identity and network (change with Vircom)", &identity[..]),
        ("settings", &settings_of(block)[..]),
        (
            "received since the last restart",
            traffic.as_ref().map_or(&[][..], |lines| &lines[..]),
        ),
    ] {
        if lines.is_empty() {
            continue;
        }
        out.push_str(heading);
        out.push('\n');
        for (name, value) in lines {
            let _ = writeln!(out, "  {name:<20} {value}");
        }
    }
    out
}

fn hex_dump(bytes: &[u8; BLOCK_LEN]) -> String {
    let mut out = String::new();
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let _ = write!(out, "  {:02x}:", row * 16);
        for byte in chunk {
            let _ = write!(out, " {byte:02x}");
        }
        out.push('\n');
    }
    out
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Discover { broadcast, wait_ms } => {
            let to = SocketAddr::new(broadcast.into(), MANAGEMENT_PORT);
            let found = discover(to, Duration::from_millis(wait_ms)).await?;
            if found.is_empty() {
                bail!("no gateway answered a search sent to {to}");
            }
            for (peer, block) in found {
                println!(
                    "{}  {}  {}  {}",
                    peer.ip(),
                    block.device_id(),
                    block.name(),
                    block.firmware()
                );
            }
            Ok(())
        }
        Command::Show { target, raw } => {
            let opened = target.open().await?;
            let block = read(opened.address, Timing::default()).await?;
            print!("{}", describe(&block));
            if raw {
                print!("raw\n{}", hex_dump(block.as_bytes()));
            }
            Ok(())
        }
        Command::Set {
            target,
            device_id,
            dry_run,
            settings,
        } => {
            if settings == Settings::default() {
                bail!("pass at least one setting to change");
            }
            let opened = target.open().await?;
            let report = ensure(
                opened.address,
                device_id,
                &settings,
                dry_run,
                Timing::default(),
            )
            .await?;
            if report.changes.is_empty() {
                println!("the gateway already has these settings");
                return Ok(());
            }
            println!(
                "{}",
                if report.written {
                    "changed; the gateway restarted and reports:"
                } else {
                    "would change:"
                }
            );
            for change in &report.changes {
                println!("  {change}");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Timing = Timing {
        reply: Duration::from_millis(200),
        restart: Duration::from_millis(500),
        poll: Duration::from_millis(10),
    };

    fn settings() -> Settings {
        Settings {
            name: Some("plestev".to_owned()),
            mode: Some(Mode::MultiHost),
            multi_host_wait_ms: Some(262),
            bus_idle_ms: Some(20),
            ..Settings::default()
        }
    }

    #[tokio::test]
    async fn ensure_writes_only_changed_settings_and_waits_until_the_gateway_reports_them() {
        let gateway = ManagementSimulator::start().await.unwrap();
        let id = gateway.block().device_id();

        let report = ensure(gateway.address(), Some(id), &settings(), false, FAST)
            .await
            .unwrap();
        assert!(report.written);
        assert_eq!(
            report
                .changes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "name: WSDEV0001 -> plestev",
                "mode: simple -> multi-host",
                "multi_host_wait_ms: 0 -> 288",
            ]
        );
        assert_eq!(gateway.block(), report.block);
        assert_eq!(gateway.block().mode(), Mode::MultiHost);

        let again = ensure(gateway.address(), Some(id), &settings(), false, FAST)
            .await
            .unwrap();
        assert!(!again.written && again.changes.is_empty());

        let found = discover(gateway.address(), Duration::from_millis(100))
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.name(), "plestev");
    }

    #[tokio::test]
    async fn ensure_leaves_the_gateway_alone_on_a_dry_run_or_another_device_id() {
        let gateway = ManagementSimulator::start().await.unwrap();
        let other = "00-00-00-00-00-01".parse().unwrap();
        let error = ensure(gateway.address(), Some(other), &settings(), false, FAST)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("not 00-00-00-00-00-01"),
            "{error}"
        );

        let report = ensure(gateway.address(), None, &settings(), true, FAST)
            .await
            .unwrap();
        assert_eq!(report.changes.len(), 3);
        assert!(!report.written);
        assert_eq!(gateway.block(), Block::bench());
    }

    #[tokio::test]
    async fn ensure_reports_writes_the_gateway_drops_or_refuses() {
        let gateway = ManagementSimulator::start().await.unwrap();
        gateway.ignore_writes(true);
        let error = ensure(gateway.address(), None, &settings(), false, FAST)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("never answered the write"),
            "{error}"
        );

        let mut locked = *Block::bench().as_bytes();
        locked[0x6E] |= 0x04;
        gateway.set_block(Block::from_bytes(&locked).unwrap());
        gateway.ignore_writes(false);
        let error = ensure(gateway.address(), None, &settings(), false, FAST)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("needs a key"), "{error}");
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
        assert!(error.to_string().contains("did not answer"), "{error}");
    }

    #[test]
    fn settings_reject_bad_values_and_incomplete_modes() {
        assert!(settings().validate().is_ok());
        for bad in [
            Settings {
                name: Some("much too long".to_owned()),
                ..Settings::default()
            },
            Settings {
                baud: Some(9601),
                ..Settings::default()
            },
            Settings {
                mode: Some(Mode::Storage),
                ..Settings::default()
            },
            Settings {
                multi_host_wait_ms: Some(288),
                ..Settings::default()
            },
            Settings {
                mode: Some(Mode::Storage),
                multi_host_wait_ms: Some(288),
                bus_idle_ms: Some(0),
                ..Settings::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let shown = describe(&Block::bench());
        assert!(shown.contains("  device_id            28-82-C7-34-23-DE\n"));
        assert!(shown.contains("  mode                 simple\n"));
    }
}
