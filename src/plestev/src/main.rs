use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use plestev::{
    bench,
    config::{DEFAULT_CONFIG, ServiceConfig},
    controller::{OutletController, OutletState, validate_fault_store},
    installation::Mode,
    modbus::{ModbusAdapter, SampleUpdate},
    mqtt::{MqttBridge, MqttCommand, ReceivedEvent, coalesce_setpoints},
    runner::{OutletRunner, SamplePoller},
    trace::{Event as TraceEvent, Trace},
};
use rumqttc::v5::{Event, Incoming as Packet};
use tokio::{signal, time};
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

const TELEMETRY_PERIOD: Duration = Duration::from_secs(1);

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
    /// Simulate the configured installation using loopback Modbus gateways instead of
    /// controlling the configured hardware.
    #[arg(long)]
    simulate: bool,
    /// Write an outlet CSV trace to a new file.
    #[arg(long)]
    trace: Option<PathBuf>,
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
        if cli.simulate || cli.trace.is_some() {
            bail!("service flags must not be used with bench commands");
        }
        return bench::run(command, cli.config.as_deref()).await;
    }
    let path = cli
        .config
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_CONFIG));
    let config = ServiceConfig::load(path)?;
    let mode = if cli.simulate {
        Mode::Simulate
    } else {
        Mode::Live
    };
    let modbus = ModbusAdapter::connect(&config, mode).await?;
    let mut trace = cli.trace.as_deref().map(Trace::create).transpose()?;
    if let Some(trace) = &mut trace {
        let mode = match mode {
            Mode::Simulate => "mode=simulate",
            Mode::Live => "mode=live",
        };
        trace.event("", "", TraceEvent::Settings, mode)?;
    }
    run(config, cli.state_dir, modbus, trace).await
}

async fn run(
    config: ServiceConfig,
    state_directory: PathBuf,
    modbus: ModbusAdapter,
    mut trace: Option<Trace>,
) -> Result<()> {
    fs::create_dir_all(&state_directory)
        .with_context(|| format!("create state directory {}", state_directory.display()))?;
    let state_path = state_directory.join("faults.json");
    let mut persisted_faults = load_faults(&state_path)?;

    let mut mqtt = MqttBridge::new(&config)?;
    let mut telemetry_timer = time::interval(TELEMETRY_PERIOD);
    telemetry_timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let ctrl_c = signal::ctrl_c();
    tokio::pin!(ctrl_c);
    #[cfg(unix)]
    let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())
        .context("register SIGTERM handler")?;

    let reader = modbus.reader();
    let mut runner = OutletRunner::start(&config, modbus, &persisted_faults).await;
    let mut poller = SamplePoller::spawn(reader);
    let result: Result<()> = async {
        persist_faults_if_changed(&state_path, runner.controllers(), &mut persisted_faults)?;
    info!(
        outlets = config.outlets.len(),
        "starting local control; waiting for Home Assistant MQTT presence"
    );
    loop {
        tokio::select! {
            biased;
            interrupt = &mut ctrl_c => {
                interrupt.context("listen for Ctrl+C")?;
                info!("received interrupt; closing valves");
                break;
            }
            #[cfg(unix)]
            _ = terminate.recv() => {
                info!("received SIGTERM; closing valves");
                break;
            }
            events = mqtt.recv_batch() => {
                let Some(events) = events else {
                    bail!("MQTT event loop stopped");
                };
                handle_mqtt_events(
                    events,
                    &config,
                    &mut mqtt,
                    &mut runner,
                    &mut trace,
                    &state_path,
                    &mut persisted_faults,
                )
                .await?;
            }
            update = poller.recv() => {
                let Some(update) = update else {
                    bail!("Modbus sample poller stopped");
                };
                let previous: Vec<_> = runner.controllers().iter().map(OutletController::state_name).collect();
                match update {
                    SampleUpdate::ValveFeedback { index, feedback } => {
                        runner.reconcile_feedback(index, feedback, trace.as_mut()).await?;
                    }
                    SampleUpdate::Samples(samples) => {
                        runner.ingest(samples, trace.as_mut()).await?;
                    }
                }
                for (controller, previous) in runner.controllers().iter().zip(previous) {
                    if controller.state_name() != previous {
                        publish_control_state(&mqtt, controller);
                    }
                }
                persist_faults_if_changed(&state_path, runner.controllers(), &mut persisted_faults)?;
            }
            _ = telemetry_timer.tick() => {
                if let Err(error) = mqtt.publish_state(
                    runner.controllers(),
                    Some(runner.samples()),
                ) {
                    warn!(error = format_args!("{error:#}"), "could not queue Home Assistant telemetry; local control continues");
                }
            }
        }
    }

    Ok(())
    }.await;
    let poller_result = poller.stop().await;
    let result = match (result, poller_result) {
        (Err(error), Err(stop)) => Err(error.context(format!(
            "stopping Modbus sample poller also failed: {stop:#}"
        ))),
        (result, stop) => result.and(stop),
    };
    let result = runner.finish(trace.as_mut(), result).await;
    let saved = persist_faults_if_changed(&state_path, runner.controllers(), &mut persisted_faults);
    match (result, saved) {
        (Err(error), Err(save)) => {
            Err(error.context(format!("saving shutdown fault state also failed: {save:#}")))
        }
        (result, saved) => result.and(saved),
    }
}

async fn handle_mqtt_events(
    events: Vec<ReceivedEvent>,
    config: &ServiceConfig,
    mqtt: &mut MqttBridge,
    runner: &mut OutletRunner,
    trace: &mut Option<Trace>,
    state_path: &Path,
    persisted_faults: &mut HashMap<String, String>,
) -> Result<()> {
    let mut commands = Vec::new();
    for received in events {
        match received.event {
            Err(error) => {
                mqtt.on_disconnected();
                warn!(%error, "MQTT connection unavailable; local control continues");
            }
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                if let Err(error) = mqtt.on_connected(config) {
                    warn!(
                        error = format_args!("{error:#}"),
                        "MQTT connection setup incomplete"
                    );
                } else {
                    info!("connected to MQTT broker and published discovery");
                    if let Err(error) =
                        mqtt.publish_state(runner.controllers(), Some(runner.samples()))
                    {
                        warn!(
                            error = format_args!("{error:#}"),
                            "could not publish initial Home Assistant state"
                        );
                    }
                }
            }
            Ok(Event::Incoming(Packet::Publish(publish))) => {
                let topic = String::from_utf8_lossy(&publish.topic);
                let was_online = mqtt.is_ha_online();
                match mqtt.handle_publish(&publish) {
                    Ok(Some(command)) => {
                        let index = command.outlet();
                        if let Some(trace) = trace {
                            trace.command_received(
                                &runner.controllers()[index].config().id,
                                &format!("{command:?}"),
                                received.received_at,
                            )?;
                        }
                        commands.push(command);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(error = format_args!("{error:#}"), topic = %topic, "invalid MQTT command")
                    }
                }
                if was_online != mqtt.is_ha_online() {
                    info!(
                        online = mqtt.is_ha_online(),
                        "Home Assistant MQTT presence changed"
                    );
                    if let Err(error) =
                        mqtt.publish_state(runner.controllers(), Some(runner.samples()))
                    {
                        warn!(
                            error = format_args!("{error:#}"),
                            "could not publish MQTT presence update"
                        );
                    }
                }
            }
            Ok(_) => {}
        }
    }

    let (commands, superseded) = coalesce_setpoints(commands);
    for (old, replacement) in superseded {
        if let Some(trace) = trace {
            let outlet = &runner.controllers()[old.outlet()].config().id;
            trace.event(
                outlet,
                "",
                TraceEvent::CommandSuperseded,
                &format!("{old:?}; replaced_by={replacement:?}"),
            )?;
        }
    }

    let mut changed_outlets = Vec::new();
    for command in commands {
        let index = command.outlet();
        match apply_command(&command, mqtt.is_ha_online(), runner) {
            Ok(()) => {
                if !changed_outlets.contains(&index) {
                    changed_outlets.push(index);
                }
                if let Some(trace) = trace {
                    trace.event(
                        &runner.controllers()[index].config().id,
                        "",
                        TraceEvent::Command,
                        &format!("{command:?}"),
                    )?;
                }
            }
            Err(error) => {
                warn!(
                    error = format_args!("{error:#}"),
                    "Home Assistant command rejected"
                );
                if let Some(trace) = trace {
                    trace.event(
                        &runner.controllers()[index].config().id,
                        "",
                        TraceEvent::CommandRejected,
                        &format!("{command:?}; error={error:#}"),
                    )?;
                }
            }
        }
    }

    for index in changed_outlets {
        let controller = &runner.controllers()[index];
        let accepted_state = controller.state_name();
        publish_control_state(mqtt, controller);
        runner.react(index, trace.as_mut()).await?;
        let controller = &runner.controllers()[index];
        if controller.state_name() != accepted_state {
            publish_control_state(mqtt, controller);
        }
    }
    persist_faults_if_changed(state_path, runner.controllers(), persisted_faults)?;
    Ok(())
}

fn publish_control_state(mqtt: &MqttBridge, controller: &OutletController) {
    if let Err(error) = mqtt.publish_control_state(controller) {
        warn!(
            outlet = %controller.config().id,
            error = format_args!("{error:#}"),
            "could not queue MQTT control state; local control continues"
        );
    }
}

fn apply_command(command: &MqttCommand, ha_online: bool, runner: &mut OutletRunner) -> Result<()> {
    let now = time::Instant::now().into_std();
    if !ha_online && !matches!(command, MqttCommand::Stop(_)) {
        bail!("Home Assistant is offline or its status is unknown");
    }
    match *command {
        MqttCommand::Stop(index) => {
            runner.controller(index)?.stop(now);
        }
        MqttCommand::Start(index) => {
            runner.start_outlet(index, now, ha_online)?;
        }
        MqttCommand::SetTemperature(index, temperature) => {
            let supply = runner
                .supply()
                .context("mixed outlet needs fresh supply temperature readings")?;
            runner
                .controller(index)?
                .set_temperature_target(temperature, supply)?;
        }
        MqttCommand::SetFlow(index, flow) => {
            runner.controller(index)?.set_flow_target(flow)?;
        }
        MqttCommand::Reset(index) => {
            runner.reset_outlet(index)?;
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
        assert!(move_to(&["--valve", "valve-71", "--to", "25", "--csv", "move.csv"]).is_err());
        assert!(Cli::try_parse_from(["plestev", "valve", "watch"]).is_err());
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
