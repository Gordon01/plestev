use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use plestev::{
    bench,
    config::{DEFAULT_CONFIG, ServiceConfig},
    controller::{
        OutletController, OutletReading, OutletState, SupplyReading, ValveDemand,
        validate_fault_store,
    },
    installation::Mode,
    modbus::{ModbusAdapter, OutletSample, ReadError},
    mqtt::{MqttBridge, MqttCommand},
};
use rumqttc::v5::{Event, Incoming as Packet};
use tokio::{signal, time};
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

const CONTROL_PERIOD: Duration = Duration::from_millis(100);
const TELEMETRY_PERIOD: Duration = Duration::from_secs(1);
const STOPPED_FLOW_LPM: f64 = 0.1;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

struct RuntimeSample {
    supply: Option<SupplyReading>,
    outlets: Vec<Result<OutletSample, ReadError>>,
}

/// Runs the water-mixing service; the subcommands are bench tools for Modbus devices and
/// serial gateways.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Service or live calibration config [default: /etc/plestev/config.toml].
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Directory for persisted service state.
    #[arg(long, default_value = "/var/lib/plestev")]
    state_dir: PathBuf,
    /// Simulate the configured installation using loopback Modbus gateways.
    #[arg(long)]
    simulate: bool,
    #[command(subcommand)]
    command: Option<bench::Command>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let default_level = if matches!(&cli.command, Some(bench::Command::Calibrate(_))) {
        tracing::Level::ERROR
    } else {
        tracing::Level::INFO
    };
    tracing_subscriber::registry()
        .with(
            EnvFilter::builder()
                .with_default_directive(default_level.into())
                .from_env_lossy(),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
    if let Some(command) = cli.command {
        if cli.simulate {
            bail!("for bench commands, put --simulate after the subcommand");
        }
        return bench::run(command, cli.config.as_deref()).await;
    }
    if !cli.simulate {
        bail!(
            "service hardware control is disabled; pass --simulate to run the configured installation"
        );
    }
    let path = cli
        .config
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_CONFIG));
    let config = ServiceConfig::load(path)?;
    let modbus = ModbusAdapter::connect(&config, Mode::Simulate).await?;
    run(config, cli.state_dir, modbus).await
}

async fn run(
    config: ServiceConfig,
    state_directory: PathBuf,
    mut modbus: ModbusAdapter,
) -> Result<()> {
    fs::create_dir_all(&state_directory)
        .with_context(|| format!("create state directory {}", state_directory.display()))?;
    let state_path = state_directory.join("faults.json");
    let mut persisted_faults = load_faults(&state_path)?;

    let supply = config.supply.map(|supply| SupplyReading {
        hot_temperature_c: supply.hot_temperature_c,
        cold_temperature_c: supply.cold_temperature_c,
        hot_pressure_kpa: supply.pressure_kpa,
        cold_pressure_kpa: supply.pressure_kpa,
    });

    let now = Instant::now();
    let mut controllers: Vec<_> = config
        .outlets
        .iter()
        .map(|outlet| {
            OutletController::new(
                outlet.clone(),
                now,
                persisted_faults.get(&outlet.id).cloned(),
            )
        })
        .collect();
    for (index, controller) in controllers.iter_mut().enumerate() {
        if let Err(error) = modbus.write_valves(index, ValveDemand::default()).await {
            controller.trip(now, format!("startup valve close failed: {error:#}"));
            error!(
                channel = index,
                error = format_args!("{error:#}"),
                "startup valve close failed; other outlets will continue"
            );
        }
    }
    let readings = modbus.read_all().await;
    for (index, (controller, sample)) in controllers.iter_mut().zip(&readings).enumerate() {
        if let Err(error) = sample {
            warn!(
                channel = index,
                error = format_args!("{error:#}"),
                "startup sensor read unavailable"
            );
        }
        controller.step(
            now,
            supply,
            sample.as_ref().ok().map(|sample| sample.reading),
        );
        if sample
            .as_ref()
            .is_ok_and(|sample| sample.reading.total_flow_lpm() > STOPPED_FLOW_LPM)
        {
            controller.trip(now, "startup flow was not verified stopped");
        }
    }
    let mut last_sample = Some(RuntimeSample {
        supply,
        outlets: readings,
    });

    persist_faults_if_changed(&state_path, &controllers, &mut persisted_faults)?;

    let mut mqtt = MqttBridge::new(&config)?;
    let mut control_timer = time::interval(CONTROL_PERIOD);
    control_timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut telemetry_timer = time::interval(TELEMETRY_PERIOD);
    telemetry_timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let ctrl_c = signal::ctrl_c();
    tokio::pin!(ctrl_c);
    #[cfg(unix)]
    let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())
        .context("register SIGTERM handler")?;

    info!(
        outlets = config.outlets.len(),
        "starting local control; waiting for Home Assistant MQTT presence"
    );
    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                info!("received interrupt; closing simulated valves");
                break;
            }
            #[cfg(unix)]
            _ = terminate.recv() => {
                info!("received SIGTERM; closing simulated valves");
                break;
            }
            _ = control_timer.tick() => {
                let readings = modbus.read_all().await;
                let now = Instant::now();
                if let Some(supply) = supply.filter(|supply| !supply.is_healthy()) {
                    warn!(
                        hot_pressure_kpa = supply.hot_pressure_kpa,
                        cold_pressure_kpa = supply.cold_pressure_kpa,
                        "shared water supply is outside configured operating bounds"
                    );
                }
                for (index, (controller, sample)) in controllers.iter_mut().zip(&readings).enumerate() {
                    if let Err(error) = sample {
                        warn!(
                            channel = index,
                            error = format_args!("{error:#}"),
                            "outlet sensor read failed"
                        );
                        if matches!(
                            controller.state(),
                            OutletState::ProvingColdFlow | OutletState::Regulating | OutletState::Stopping
                        ) {
                            controller.trip(now, format!("outlet sensor read failed: {error:#}"));
                        }
                    }
                    controller.step(
                        now,
                        supply,
                        sample.as_ref().ok().map(|sample| sample.reading),
                    );
                }
                persist_faults_if_changed(&state_path, &controllers, &mut persisted_faults)?;
                for index in 0..controllers.len() {
                    let demand = controllers[index].demand();
                    let sample = readings.get(index).and_then(|sample| sample.as_ref().ok());
                    if let Err(error) = modbus.apply_valves(index, demand, sample).await {
                        let reason = format!("outlet valve write failed: {error:#}");
                        controllers[index].trip(now, reason);
                        persist_faults_if_changed(&state_path, &controllers, &mut persisted_faults)?;
                        error!(channel = index, error = format_args!("{error:#}"), "valve write failed; retrying closure");
                        if let Err(close_error) = modbus.write_valves(index, ValveDemand::default()).await {
                            error!(channel = index, close_error = format_args!("{close_error:#}"), "simulated valve closure could not be confirmed");
                        }
                    }
                }
                last_sample = Some(RuntimeSample { supply, outlets: readings });
            }
            _ = telemetry_timer.tick() => {
                if let Err(error) = mqtt.publish_state(
                    &controllers,
                    last_sample.as_ref().map(|sample| sample.outlets.as_slice()),
                ) {
                    warn!(error = format_args!("{error:#}"), "could not queue Home Assistant telemetry; local control continues");
                }
            }
            event = mqtt.recv() => {
                let Some(event) = event else {
                    bail!("MQTT event loop stopped");
                };
                match event {
                    Err(error) => {
                        mqtt.on_disconnected();
                        warn!(%error, "MQTT connection unavailable; local control continues");
                    }
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        if let Err(error) = mqtt.on_connected(&config) {
                            warn!(error = format_args!("{error:#}"), "MQTT connection setup incomplete");
                        } else {
                            info!("connected to MQTT broker and published discovery");
                            if let Err(error) = mqtt.publish_state(
                                &controllers,
                                last_sample.as_ref().map(|sample| sample.outlets.as_slice()),
                            ) {
                                warn!(error = format_args!("{error:#}"), "could not publish initial Home Assistant state");
                            }
                        }
                    }
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        let topic = String::from_utf8_lossy(&publish.topic);
                        let was_online = mqtt.is_ha_online();
                        match mqtt.handle_publish(&publish) {
                            Ok(Some(command)) => {
                                if let Err(error) = apply_command(
                                    command,
                                    mqtt.is_ha_online(),
                                    &mut controllers,
                                    last_sample.as_ref(),
                                ) {
                                    warn!(error = format_args!("{error:#}"), "Home Assistant command rejected");
                                } else {
                                    persist_faults_if_changed(
                                        &state_path,
                                            &controllers,
                                            &mut persisted_faults,
                                    )?;
                                }
                            }
                            Ok(None) => {}
                            Err(error) => warn!(error = format_args!("{error:#}"), topic = %topic, "invalid MQTT command"),
                        }
                        if was_online != mqtt.is_ha_online() {
                            info!(online = mqtt.is_ha_online(), "Home Assistant MQTT presence changed");
                            if let Err(error) = mqtt.publish_state(
                                &controllers,
                                last_sample.as_ref().map(|sample| sample.outlets.as_slice()),
                            ) {
                                warn!(error = format_args!("{error:#}"), "could not publish MQTT presence update");
                            }
                        }
                    }
                    Ok(_) => {}
                }
            }
        }
    }

    orderly_shutdown(
        &mut modbus,
        &mut controllers,
        supply,
        &state_path,
        &mut persisted_faults,
    )
    .await?;
    Ok(())
}

fn apply_command(
    command: MqttCommand,
    ha_online: bool,
    controllers: &mut [OutletController],
    sample: Option<&RuntimeSample>,
) -> Result<()> {
    let now = Instant::now();
    match command {
        MqttCommand::Stop(index) => {
            controllers
                .get_mut(index)
                .ok_or_else(|| anyhow!("unknown outlet index {index}"))?
                .stop(now);
        }
        MqttCommand::Start(index) => {
            let controller = controllers
                .get_mut(index)
                .ok_or_else(|| anyhow!("unknown outlet index {index}"))?;
            if !ha_online {
                bail!("Home Assistant is offline or its status is unknown");
            }
            let sample = sample.context("cannot start without a fresh Modbus sample")?;
            let reading = require_outlet_reading(sample, index)?;
            controller.start(now, ha_online, sample.supply.unwrap_or_default(), reading)?;
        }
        MqttCommand::SetTemperature(index, temperature) => {
            if !ha_online {
                bail!("Home Assistant is offline or its status is unknown");
            }
            let controller = controllers
                .get_mut(index)
                .ok_or_else(|| anyhow!("unknown outlet index {index}"))?;
            let sample = sample.context("cannot set temperature without fresh supply readings")?;
            controller.set_temperature_target(
                temperature,
                sample
                    .supply
                    .context("mixed outlet needs fresh supply temperature readings")?,
            )?;
        }
        MqttCommand::SetFlow(index, flow) => {
            if !ha_online {
                bail!("Home Assistant is offline or its status is unknown");
            }
            controllers
                .get_mut(index)
                .ok_or_else(|| anyhow!("unknown outlet index {index}"))?
                .set_flow_target(flow)?;
        }
        MqttCommand::Reset(index) => {
            if !ha_online {
                bail!("Home Assistant is offline or its status is unknown");
            }
            let controller = controllers
                .get_mut(index)
                .ok_or_else(|| anyhow!("unknown outlet index {index}"))?;
            let sample = sample.context("cannot reset fault without fresh sensor readings")?;
            let reading = require_outlet_reading(sample, index)?;
            controller.reset_fault(sample.supply.unwrap_or_default(), reading)?;
        }
    }
    Ok(())
}

fn require_outlet_reading(sample: &RuntimeSample, index: usize) -> Result<OutletReading> {
    sample
        .outlets
        .get(index)
        .ok_or_else(|| anyhow!("missing Modbus readings for outlet {index}"))?
        .as_ref()
        .map(|sample| sample.reading)
        .map_err(|error| anyhow!("outlet {index} has no fresh valid sensor sample: {error:#}"))
}

fn load_faults(path: &Path) -> Result<HashMap<String, String>> {
    match fs::read_to_string(path) {
        Ok(contents) => validate_fault_store(&contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(error) => Err(error).with_context(|| format!("read fault state {}", path.display())),
    }
}

fn collect_faults(controllers: &[OutletController]) -> HashMap<String, String> {
    controllers
        .iter()
        .filter_map(|controller| match controller.state() {
            OutletState::Faulted { reason, .. } => {
                Some((controller.config().id.clone(), reason.clone()))
            }
            _ => None,
        })
        .collect()
}

fn persist_faults_if_changed(
    path: &Path,
    controllers: &[OutletController],
    previous: &mut HashMap<String, String>,
) -> Result<()> {
    let faults = collect_faults(controllers);
    if faults != *previous {
        let serialized = serde_json::to_vec_pretty(&BTreeMap::from_iter(faults.iter()))
            .context("serialize persistent fault state")?;
        let temporary_path = path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary_path)
            .with_context(|| {
                format!("create temporary fault state {}", temporary_path.display())
            })?;
        file.write_all(&serialized)
            .with_context(|| format!("write temporary fault state {}", temporary_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temporary fault state {}", temporary_path.display()))?;
        fs::rename(&temporary_path, path)
            .with_context(|| format!("atomically replace fault state {}", path.display()))?;
        if let Some(parent) = path.parent() {
            File::open(parent)
                .and_then(|directory| directory.sync_all())
                .with_context(|| format!("sync fault-state directory {}", parent.display()))?;
        }
        *previous = faults;
    }
    Ok(())
}

async fn orderly_shutdown(
    modbus: &mut ModbusAdapter,
    controllers: &mut [OutletController],
    supply: Option<SupplyReading>,
    state_path: &Path,
    persisted_faults: &mut HashMap<String, String>,
) -> Result<()> {
    let now = Instant::now();
    for controller in controllers.iter_mut() {
        controller.stop(now);
    }
    for (index, controller) in controllers.iter_mut().enumerate() {
        let demand = controller.demand();
        if let Err(error) = modbus.write_valves(index, demand).await {
            let reason = format!("orderly shutdown valve write failed: {error:#}");
            controller.trip(now, reason);
        }
    }

    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    let mut stopped = false;
    while Instant::now() < deadline {
        let readings = modbus.read_all().await;
        stopped = !readings.is_empty()
            && readings.iter().all(|sample| {
                sample
                    .as_ref()
                    .is_ok_and(|sample| sample.reading.total_flow_lpm() <= STOPPED_FLOW_LPM)
            });
        for (index, (controller, sample)) in controllers.iter_mut().zip(&readings).enumerate() {
            if let Err(error) = sample {
                warn!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "could not verify outlet flow during shutdown"
                );
            }
            controller.step(
                Instant::now(),
                supply,
                sample.as_ref().ok().map(|sample| sample.reading),
            );
        }
        for (index, controller) in controllers.iter_mut().enumerate() {
            let demand = controller.demand();
            let sample = readings.get(index).and_then(|sample| sample.as_ref().ok());
            if let Err(error) = modbus.apply_valves(index, demand, sample).await {
                controller.trip(
                    Instant::now(),
                    format!("orderly shutdown valve write failed: {error:#}"),
                );
                if let Err(close_error) = modbus.write_valves(index, ValveDemand::default()).await {
                    error!(
                        channel = index,
                        close_error = format_args!("{close_error:#}"),
                        "simulated valve closure could not be confirmed"
                    );
                }
                error!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "valve write failed during shutdown"
                );
            }
        }
        if stopped {
            break;
        }
        time::sleep(Duration::from_millis(100)).await;
    }
    if !stopped {
        let now = Instant::now();
        for controller in controllers.iter_mut() {
            if !controller.has_fault() {
                controller.trip(now, "shutdown ended before zero flow was verified");
            }
        }
        warn!("shutdown completed without confirmed zero flow");
    }
    persist_faults_if_changed(state_path, controllers, persisted_faults)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn service_invocation_stays_compatible_and_bench_targets_are_exclusive() {
        Cli::command().debug_assert();
        let cli =
            Cli::try_parse_from(["plestev", "--config", "/c.toml", "--state-dir", "/s"]).unwrap();
        assert_eq!(
            (cli.config, cli.state_dir, cli.command.is_none()),
            (Some(PathBuf::from("/c.toml")), PathBuf::from("/s"), true)
        );
        let move_to =
            |args: &[&str]| Cli::try_parse_from(["plestev", "valve", "move"].iter().chain(args));
        assert!(move_to(&["--simulate", "--branch", "shower-cold", "--to", "25"]).is_ok());
        assert!(move_to(&["--branch", "shower-cold", "--raw", "2500"]).is_ok());
        assert!(move_to(&["--valve", "valve-71", "--to", "25"]).is_ok());
        assert!(move_to(&["--simulate"]).is_err());
        assert!(move_to(&["--to", "25"]).is_err());
        assert!(move_to(&["--simulate", "--to", "25", "--raw", "2500"]).is_err());
        assert!(
            move_to(&[
                "--branch",
                "shower-cold",
                "--valve",
                "valve-71",
                "--to",
                "25"
            ])
            .is_err()
        );

        let set = |args: &[&str]| {
            let base = ["plestev", "gateway", "waveshare", "set", "--simulate"];
            Cli::try_parse_from(base.iter().chain(args))
        };
        assert!(set(&["--mode", "multi-host", "--multi-host-wait-ms", "288"]).is_ok());
        assert!(set(&["--device-id", "28-82-C7-34-23-DE", "--parity", "even"]).is_ok());
        assert!(set(&["--multi-host-wait-ms", "512"]).is_ok());
        assert!(set(&["--mode", "queued"]).is_err());
        assert!(set(&["--device-id", "28-82"]).is_err());
        assert!(set(&["--baud", "9601"]).is_err());
        assert!(set(&["--multi-host-wait-ms", "9000"]).is_err());
        assert!(set(&["--modbus-port", "0"]).is_err());

        let dr134 = |args: &[&str]| {
            let base = ["plestev", "gateway", "dr134", "set", "--simulate"];
            Cli::try_parse_from(base.iter().chain(args))
        };
        assert!(dr134(&["--mode", "multi-host", "--poll-interval-ms", "200"]).is_ok());
        assert!(dr134(&["--mac", "d4-ad-20-e2-f8-71", "--abnormal-response", "true"]).is_ok());
        assert!(dr134(&["--mode", "storage"]).is_err());
        assert!(dr134(&["--poll-timeout-ms", "49"]).is_err());
        assert!(dr134(&["--multi-host-wait-ms", "512"]).is_err());
    }

    #[test]
    fn calibration_accepts_the_global_config_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "plestev",
            "calibrate",
            "--live",
            "--branch",
            "shower-cold",
            "--config",
            "bench.toml",
        ])
        .unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("bench.toml")));
        assert!(matches!(cli.command, Some(bench::Command::Calibrate(_))));
    }
}
