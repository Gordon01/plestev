//! Sets up the USR-DR134 over its web interface (see `docs/dr134/`): shows its status and
//! settings and applies settings, checking them after the gateway restarts.

mod client;
mod settings;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use plestev_devices::gateway::dr134::{DEFAULT_PASSWORD, DEFAULT_USER, Mac, Parameters, Status};
use plestev_sim::gateway::dr134::{BENCH_RESTART, WebSimulator};
use tracing::info;

pub use client::{
    Gateway, GatewayError, Timing, commit, plan, read_parameters, read_status, resolve,
};
use settings::settings_of;
pub use settings::{GatewayConfig, Plan, Settings};

use super::{format_groups, listed, or_unknown, print_changes};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the gateway's identity, settings and clients.
    Show {
        #[command(flatten)]
        target: Target,
    },
    /// Change the gateway's settings; the gateway restarts to apply them.
    Set {
        #[command(flatten)]
        target: Target,
        /// Refuse to write unless the gateway has this MAC address, as `show` prints it.
        #[arg(long)]
        mac: Option<Mac>,
        /// Show what would change without writing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        settings: Settings,
    },
}

#[derive(Debug, Args)]
pub struct Target {
    /// Gateway as HOST or HOST:PORT; the web port defaults to 80.
    #[arg(long, env = "PLESTEV_GATEWAY")]
    pub host: Option<String>,
    /// User for the web interface.
    #[arg(long, default_value = DEFAULT_USER)]
    pub user: String,
    /// Password for the web interface.
    #[arg(
        long,
        env = "PLESTEV_GATEWAY_PASSWORD",
        default_value = DEFAULT_PASSWORD,
        hide_env_values = true
    )]
    pub password: String,
    /// Use an in-process simulated gateway instead of --host.
    #[arg(long)]
    pub simulate: bool,
}

/// An opened target; keeps the simulator alive when `--simulate` is used.
struct Opened {
    gateway: Gateway,
    _simulator: Option<WebSimulator>,
}

impl Target {
    async fn open(&self) -> Result<Opened> {
        if self.simulate {
            let simulator = WebSimulator::start(BENCH_RESTART).await?;
            eprintln!("simulated gateway on {}", simulator.address());
            return Ok(Opened {
                gateway: Gateway::new(simulator.address(), DEFAULT_USER, DEFAULT_PASSWORD),
                _simulator: Some(simulator),
            });
        }
        let host = self
            .host
            .as_deref()
            .context("pass --host HOST (or set PLESTEV_GATEWAY), or --simulate")?;
        Ok(Opened {
            gateway: Gateway::new(resolve(host).await?, &self.user, &self.password),
            _simulator: None,
        })
    }
}

pub fn describe(status: &Status, parameters: &Parameters) -> String {
    let identity = [
        ("device_type", status.device_type.clone()),
        ("firmware", status.firmware.clone()),
        ("serial_number", status.serial_number.clone()),
        ("mac", status.mac.to_string()),
        ("ip", status.ip.to_string()),
        ("work_mode", or_unknown(parameters.work_mode())),
        ("max_clients", or_unknown(parameters.max_clients())),
        (
            "no_data_restart_s",
            or_unknown(parameters.no_data_restart_s()),
        ),
    ];
    let clients: Vec<_> = status
        .clients
        .iter()
        .map(|client| ("client", format!("{} {}", client.ip, client.traffic)))
        .chain([("total", status.total.to_string())])
        .collect();
    format_groups(&[
        (
            "identity and network (change in the web interface)",
            &identity[..],
        ),
        ("settings", &settings_of(parameters)[..]),
        ("tx / rx since the last restart", &clients[..]),
    ])
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Show { target } => {
            let opened = target.open().await?;
            let status = read_status(&opened.gateway, Timing::default()).await?;
            let parameters = read_parameters(&opened.gateway, Timing::default()).await?;
            print!("{}", describe(&status, &parameters));
            Ok(())
        }
        Command::Set {
            target,
            mac,
            dry_run,
            settings,
        } => {
            if settings == Settings::default() {
                bail!("pass at least one setting to change");
            }
            let opened = target.open().await?;
            let plan = plan(&opened.gateway, mac, &settings, Timing::default()).await?;
            if plan.is_noop() {
                println!("the gateway already has these settings");
            } else if dry_run {
                print_changes("would change:", &plan.changes());
            } else {
                commit(&opened.gateway, &plan, Timing::default()).await?;
                print_changes(
                    "changed; the gateway restarted and reports:",
                    &plan.changes(),
                );
            }
            Ok(())
        }
    }
}

/// Brings the gateway to its configured settings, writing only when one differs.
pub async fn set_up(config: &GatewayConfig) -> Result<()> {
    let gateway = Gateway::new(resolve(&config.host).await?, &config.user, &config.password);
    let address = gateway.address();
    let plan = plan(&gateway, config.mac, &config.settings, Timing::default()).await?;
    if plan.is_noop() {
        info!(%address, "serial gateway settings already applied");
        return Ok(());
    }
    let changes = listed(&plan.changes());
    info!(%address, %changes, "writing serial gateway settings");
    commit(&gateway, &plan, Timing::default()).await?;
    info!(%address, "serial gateway restarted with the new settings");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_groups_identity_settings_and_clients() {
        let shown = describe(&Status::bench(), &Parameters::bench());
        assert!(shown.contains("  mac                  d4-ad-20-e2-f8-71\n"));
        assert!(shown.contains("  work_mode            tcp-server\n"));
        assert!(shown.contains("settings\n"));
        assert!(shown.contains("  mode                 simple\n"));
        assert!(shown.contains("  client               192.168.1.5 0 byte / 36 byte\n"));
        assert!(shown.contains("  total                0 byte / 33828 byte\n"));
    }
}
