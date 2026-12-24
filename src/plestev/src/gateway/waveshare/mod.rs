//! Sets up the Waveshare gateway over its UDP management port (see `docs/gateway/`): finds
//! gateways, shows their parameters and applies settings, checking them after the gateway
//! restarts.

mod client;
mod settings;

use std::{
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use plestev_devices::gateway::waveshare::{BLOCK_LEN, Block, DeviceId, MANAGEMENT_PORT};
use plestev_sim::gateway::waveshare::{BENCH_RESTART, ManagementSimulator};
use tracing::info;

pub use client::{GatewayError, Timing, commit, discover, plan, read, resolve};
pub use settings::{Change, GatewayConfig, Plan, Settings, SettingsError};
use settings::{or_unknown, settings_of};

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
            let simulator = ManagementSimulator::start(BENCH_RESTART).await?;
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

pub fn describe(block: &Block) -> String {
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
        ("work_mode", or_unknown(block.work_mode())),
        ("http_port", block.http_port().to_string()),
        ("max_frame", block.max_frame().to_string()),
        (
            "key_required",
            if block.key_required() { "yes" } else { "no" }.to_owned(),
        ),
    ];
    let traffic = block.traffic().map(|traffic| {
        [
            ("from_network", format!("{} bytes", traffic.from_network)),
            ("from_serial", format!("{} bytes", traffic.from_serial)),
        ]
    });
    let mut out = String::new();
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

fn print_changes(heading: &str, plan: &Plan) {
    println!("{heading}");
    let changes = plan.changes();
    if changes.is_empty() {
        println!("  only bytes that `show` does not list");
    }
    for change in changes {
        println!("  {change}");
    }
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
            settings.check()?;
            let opened = target.open().await?;
            let plan = plan(opened.address, device_id, &settings, Timing::default()).await?;
            if plan.is_noop() {
                println!("the gateway already has these settings");
            } else if dry_run {
                print_changes("would change:", &plan);
            } else {
                commit(&plan, Timing::default()).await?;
                print_changes("changed; the gateway restarted and reports:", &plan);
            }
            Ok(())
        }
    }
}

/// Brings the gateway to its configured settings, writing only when one differs.
pub async fn set_up(config: &GatewayConfig) -> Result<()> {
    let address = resolve(&config.host).await?;
    let plan = plan(
        address,
        config.device_id,
        &config.settings,
        Timing::default(),
    )
    .await?;
    if plan.is_noop() {
        info!(%address, "serial gateway settings already applied");
        return Ok(());
    }
    let changes = plan
        .changes()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    info!(%address, %changes, "writing serial gateway settings");
    commit(&plan, Timing::default()).await?;
    info!(%address, "serial gateway restarted with the new settings");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_groups_identity_and_settings() {
        let shown = describe(&Block::bench());
        assert!(shown.contains("  device_id            28-82-C7-34-23-DE\n"));
        assert!(shown.contains("settings\n"));
        assert!(shown.contains("  mode                 simple\n"));
    }
}
