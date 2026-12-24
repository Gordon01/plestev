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
    modbus::ModbusAdapter,
    mqtt::{MqttBridge, MqttCommand},
};
use plestev_sim::{ChannelModel, PlantOptions, Simulator};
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
    outlets: Vec<OutletReading>,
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
        return bench::run(command, cli.config.as_deref()).await;
    }
    let path = cli
        .config
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_CONFIG));
    run(ServiceConfig::load(path)?, cli.state_dir).await
}

async fn run(config: ServiceConfig, state_directory: PathBuf) -> Result<()> {
    fs::create_dir_all(&state_directory)
        .with_context(|| format!("create state directory {}", state_directory.display()))?;
    let state_path = state_directory.join("faults.json");
    let mut persisted_faults = load_faults(&state_path)?;

    // In the background, because the control loop does not use the gateway yet. A gateway
    // that cannot be set up is reported and the service carries on, instead of restarting
    // into another write.
    for installed in config.gateways.iter().filter(|gateway| gateway.manage) {
        let gateway = installed.management.clone().with_context(|| {
            format!(
                "gateway {} enables management without settings",
                installed.id
            )
        })?;
        let id = installed.id.clone();
        tokio::spawn(async move {
            if let Err(error) = gateway.set_up().await {
                error!(
                    gateway = %id,
                    host = gateway.host(),
                    error = format_args!("{error:#}"),
                    "could not set up the serial gateway"
                );
            }
        });
    }

    let simulator = Simulator::start(PlantOptions {
        channels: config.outlets.len(),
        capacity_lpm: config.simulator.capacity_lpm,
        channel_models: config
            .outlets
            .iter()
            .map(|outlet| match &outlet.kind {
                plestev::config::OutletKind::Mixing { .. } => ChannelModel {
                    mixing: true,
                    hot: outlet.simulation_flow_models[0].clone(),
                    cold: outlet.simulation_flow_models[1].clone(),
                },
                plestev::config::OutletKind::Clean { .. } => ChannelModel {
                    mixing: false,
                    hot: outlet.simulation_flow_models[0].clone(),
                    cold: outlet.simulation_flow_models[1].clone(),
                },
            })
            .collect(),
    })
    .await?;
    info!(address = %simulator.address(), "simulation-only Modbus TCP endpoint");
    let mut modbus = ModbusAdapter::for_outlets(simulator.address(), &config.outlets);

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
    for (index, _) in config.outlets.iter().enumerate() {
        modbus
            .write_valves(index, ValveDemand::default())
            .await
            .with_context(|| format!("close simulated valves for channel {index}"))?;
    }
    let sample = modbus
        .read_all()
        .await
        .context("read startup sensor state")?;
    if sample
        .1
        .iter()
        .any(|reading| reading.total_flow_lpm() > STOPPED_FLOW_LPM)
    {
        bail!("startup blocked because simulated flow is not verified stopped");
    }
    for (controller, reading) in controllers.iter_mut().zip(&sample.1) {
        controller.step(now, sample.0, Some(*reading));
    }
    let mut last_sample = Some(RuntimeSample {
        supply: sample.0,
        outlets: sample.1,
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
                let result = modbus.read_all().await;
                let now = Instant::now();
                match result {
                    Ok((supply, readings)) => {
                        if let Some(supply) = supply.filter(|supply| !supply.is_healthy()) {
                            warn!(
                                hot_pressure_kpa = supply.hot_pressure_kpa,
                                cold_pressure_kpa = supply.cold_pressure_kpa,
                                "shared water supply is outside configured operating bounds"
                            );
                        }
                        for (controller, reading) in controllers.iter_mut().zip(&readings) {
                            controller.step(now, supply, Some(*reading));
                        }
                        last_sample = Some(RuntimeSample {
                            supply,
                            outlets: readings,
                        });
                    }
                    Err(error) => {
                        warn!(error = format_args!("{error:#}"), "shared Modbus read failed; latching all outlets closed");
                        for controller in &mut controllers {
                            controller.trip(now, "shared Modbus sensor read failed");
                        }
                        last_sample = None;
                    }
                }

                persist_faults_if_changed(&state_path, &controllers, &mut persisted_faults)?;
                for index in 0..controllers.len() {
                    let demand = controllers[index].demand();
                    if let Err(error) = modbus.write_valves(index, demand).await {
                        let reason = format!("shared Modbus valve write failed: {error:#}");
                        for controller in &mut controllers {
                            controller.trip(now, reason.clone());
                        }
                        persist_faults_if_changed(&state_path, &controllers, &mut persisted_faults)?;
                        error!(channel = index, error = format_args!("{error:#}"), "valve write failed; retrying closure");
                        for (close_index, _) in controllers.iter().enumerate() {
                            if let Err(close_error) = modbus
                                .write_valves(close_index, ValveDemand::default())
                                .await
                            {
                                error!(channel = close_index, close_error = format_args!("{close_error:#}"), "simulated valve closure could not be confirmed");
                            }
                        }
                        break;
                    }
                }
            }
            _ = telemetry_timer.tick() => {
                if let Err(error) = mqtt.publish_state(
                    &controllers,
                    last_sample.as_ref().and_then(|sample| sample.supply),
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
                                last_sample.as_ref().and_then(|sample| sample.supply),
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
                                last_sample.as_ref().and_then(|sample| sample.supply),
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
            let reading = *sample
                .outlets
                .get(index)
                .ok_or_else(|| anyhow!("missing Modbus readings for outlet {index}"))?;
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
            let reading = *sample
                .outlets
                .get(index)
                .ok_or_else(|| anyhow!("missing Modbus readings for outlet {index}"))?;
            controller.reset_fault(sample.supply.unwrap_or_default(), reading)?;
        }
    }
    Ok(())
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
    state_path: &Path,
    persisted_faults: &mut HashMap<String, String>,
) -> Result<()> {
    let now = Instant::now();
    for controller in controllers.iter_mut() {
        controller.stop(now);
    }
    for index in 0..controllers.len() {
        let demand = controllers[index].demand();
        if let Err(error) = modbus.write_valves(index, demand).await {
            let reason = format!("orderly shutdown valve write failed: {error:#}");
            for controller in controllers.iter_mut() {
                controller.trip(now, reason.clone());
            }
        }
    }

    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    let mut stopped = false;
    while Instant::now() < deadline {
        match modbus.read_all().await {
            Ok((supply, readings)) => {
                stopped = readings
                    .iter()
                    .all(|reading| reading.total_flow_lpm() <= STOPPED_FLOW_LPM);
                for (controller, reading) in controllers.iter_mut().zip(&readings) {
                    controller.step(Instant::now(), supply, Some(*reading));
                }
                for index in 0..controllers.len() {
                    let demand = controllers[index].demand();
                    if let Err(error) = modbus.write_valves(index, demand).await {
                        let reason = format!("orderly shutdown valve write failed: {error:#}");
                        for controller in controllers.iter_mut() {
                            controller.trip(Instant::now(), reason.clone());
                        }
                        for close_index in 0..controllers.len() {
                            if let Err(close_error) = modbus
                                .write_valves(close_index, ValveDemand::default())
                                .await
                            {
                                error!(
                                    channel = close_index,
                                    close_error = format_args!("{close_error:#}"),
                                    "simulated valve closure could not be confirmed"
                                );
                            }
                        }
                        error!(
                            channel = index,
                            error = format_args!("{error:#}"),
                            "valve write failed during shutdown"
                        );
                        break;
                    }
                }
                if stopped {
                    break;
                }
            }
            Err(error) => warn!(
                error = format_args!("{error:#}"),
                "could not verify simulated flow during shutdown"
            ),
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
        assert!(move_to(&["--simulate", "--to", "25"]).is_ok());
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
