//! Attended experiments on a configured hot/cold mixing outlet.

mod plan;
mod regulation;

use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    process,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use plestev_devices::{a20, sbwr};
use plestev_sim::Simulator;
use tokio::time::{Instant, timeout_at};

use super::load_config;
use crate::{
    config::{OutletKind, ServiceConfig},
    controller::OutletController,
    device_io::{CloseBranch, CloseError, DeviceHandle, MeterRead, MixingHandle, close_and_verify},
    installation::{Installation, Mode},
    meter_progress::{FLOW_BY_PERCENT, MeterProgress, MeterReset, MeterStopped},
    modbus::{IO_TIMEOUT, Resends, SampleChannels},
    trace::{Event, Trace},
};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Parser)]
#[command(
    after_help = "Use --simulate to rehearse. Live runs require an attended drain and an independent shutoff."
)]
pub struct Args {
    /// Simulate the selected configured outlet.
    #[arg(long, group = "mode", conflicts_with = "live", required = true)]
    simulate: bool,
    /// Authorize live valve motion. Confirm the safe drain and independent shutoff first.
    #[arg(long, group = "mode", conflicts_with = "simulate", required = true)]
    live: bool,
    /// Mixing outlet ID from the configuration.
    #[arg(long, required = true)]
    outlet: String,
    /// TOML experiment plan containing one or more [[step]] tables.
    #[arg(long, required = true)]
    plan: PathBuf,
    /// Abort above this combined hot+cold flow; may only tighten branch limits.
    #[arg(long)]
    max_flow_lpm: Option<f64>,
    /// Maximum experiment time, excluding emergency closure; may only tighten branch limits.
    #[arg(long)]
    max_seconds: Option<u32>,
}

struct Setup {
    id: String,
    hot: String,
    cold: String,
    probe: String,
    max_opening: u8,
    max_flow_lpm: f64,
    max_seconds: u32,
    trip_temperature_c: f64,
}

struct RunOutput {
    csv_path: PathBuf,
    file: File,
}

struct Rig {
    installation: Installation,
    outlet: MixingHandle,
    id: String,
}

impl Args {
    fn setup(&self, config: &ServiceConfig) -> Result<(Setup, plan::Plan)> {
        let outlet = config
            .outlets
            .iter()
            .find(|outlet| outlet.id == self.outlet)
            .with_context(|| format!("no outlet {} in the configuration", self.outlet))?;
        let OutletKind::Mixing {
            hot,
            cold,
            probe: probe_id,
            trip_temperature_c,
            ..
        } = &outlet.kind
        else {
            bail!("outlet {} is not a hot/cold mixing outlet", self.outlet);
        };
        let hot_branch = config.locate_branch(hot)?;
        let cold_branch = config.locate_branch(cold)?;
        hot_branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("hot branch {hot} has no configured flowmeter"))?;
        cold_branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("cold branch {cold} has no configured flowmeter"))?;

        let [Some(hot_flow), Some(cold_flow)] = [
            hot_branch.calibration_limits.max_flow_lpm,
            cold_branch.calibration_limits.max_flow_lpm,
        ] else {
            bail!("both mixing branches need configured max_flow_lpm limits");
        };
        let plan = plan::Plan::load(&self.plan)?;
        let configured_flow = if plan.uses_controller() {
            hot_flow.min(cold_flow).min(outlet.max_flow_lpm)
        } else {
            hot_flow.min(cold_flow)
        };
        let [Some(hot_seconds), Some(cold_seconds)] = [
            hot_branch.calibration_limits.max_seconds,
            cold_branch.calibration_limits.max_seconds,
        ] else {
            bail!("both mixing branches need configured max_seconds limits");
        };
        let configured_seconds = if plan.uses_controller() {
            hot_seconds
                .min(cold_seconds)
                .min(u32::try_from(outlet.max_run_seconds).unwrap_or(u32::MAX))
        } else {
            hot_seconds.min(cold_seconds)
        };
        let configured_opening = [
            hot_branch.calibration_limits.max_percent,
            cold_branch.calibration_limits.max_percent,
        ]
        .into_iter()
        .flatten()
        .reduce(u8::min)
        .unwrap_or(100);
        let max_flow_lpm = self.max_flow_lpm.unwrap_or(configured_flow);
        ensure!(
            max_flow_lpm.is_finite() && max_flow_lpm > 0.0 && max_flow_lpm <= configured_flow,
            "--max-flow-lpm must be positive and no greater than the configured branch limit ({configured_flow})"
        );
        let max_seconds = self.max_seconds.unwrap_or(configured_seconds);
        ensure!(
            max_seconds > 0 && max_seconds <= configured_seconds,
            "--max-seconds must be positive and no greater than the configured branch limit ({configured_seconds})"
        );

        let run_budget_seconds =
            u64::from(plan.total_seconds) + u64::try_from(plan.steps.len())? * 5;
        ensure!(
            run_budget_seconds <= u64::from(max_seconds),
            "plan holds total {} s plus a 5 s per-step margin, exceeding the {} s run limit",
            plan.total_seconds,
            max_seconds
        );
        let mut validation = OutletController::new(outlet.clone(), Instant::now().into_std(), None);
        for (index, step) in plan.steps.iter().enumerate() {
            match step.demand {
                plan::Demand::Openings { hot, cold } => ensure!(
                    hot.percent() <= configured_opening && cold.percent() <= configured_opening,
                    "step {} exceeds the configured {}% opening limit",
                    index + 1,
                    configured_opening
                ),
                plan::Demand::Targets {
                    temperature_c,
                    flow_lpm,
                    ..
                } => {
                    let supply = config
                        .supply
                        .context("controller plan requires configured supply")?;
                    validation
                        .set_temperature_target(temperature_c, supply.into())
                        .with_context(|| format!("step {} temperature target", index + 1))?;
                    ensure!(
                        flow_lpm <= max_flow_lpm,
                        "step {} exceeds the run flow limit",
                        index + 1
                    );
                }
                plan::Demand::Stop => {}
            }
        }

        Ok((
            Setup {
                id: self.outlet.clone(),
                hot: hot.clone(),
                cold: cold.clone(),
                probe: probe_id.clone(),
                max_opening: configured_opening,
                max_flow_lpm,
                max_seconds,
                trip_temperature_c: *trip_temperature_c,
            },
            plan,
        ))
    }
}

pub(super) async fn run(args: Args, config_path: Option<&Path>) -> Result<()> {
    run_in(args, config_path, Path::new("docs/mixing/runs")).await
}

async fn run_in(args: Args, config_path: Option<&Path>, output_root: &Path) -> Result<()> {
    let mut config = load_config(config_path)?;
    let (setup, plan) = args.setup(&config)?;
    if plan.uses_controller() {
        config.outlets.retain(|outlet| outlet.id == setup.id);
        config.outlets[0].max_flow_lpm = setup.max_flow_lpm;
        config.outlets[0].max_run_seconds = u64::from(setup.max_seconds);
    }
    let output = RunOutput::create(output_root, args.simulate)?;
    let mut trace = Trace::new(output.file)?;
    let mode = if args.live { "Live" } else { "Simulated" };
    println!(
        "{mode} mix run on outlet {}: {} step(s), {} s planned; trace {}",
        args.outlet,
        plan.steps.len(),
        plan.total_seconds,
        output.csv_path.display()
    );
    let installation_mode = if args.live {
        Mode::Live
    } else {
        Mode::Simulate
    };
    let rig = open_rig(&setup, config.clone(), installation_mode, None).await?;
    let [hot_meter_device, cold_meter_device] = rig.meters()?;
    trace.event(
        &rig.id,
        "",
        Event::Settings,
        &format!(
            "simulated={}; outlet={}; valves={}/{}; meters={}/{}; probe={}; max_flow_lpm={:.2}; max_seconds={}; max_opening={}; flow_by_percent={}",
            args.simulate,
            args.outlet,
            rig.outlet.hot.valve().unit(),
            rig.outlet.cold.valve().unit(),
            hot_meter_device.unit(),
            cold_meter_device.unit(),
            rig.outlet.probe.unit(),
            setup.max_flow_lpm,
            setup.max_seconds,
            setup.max_opening,
            FLOW_BY_PERCENT
        ),
    )?;

    let started = Instant::now();
    if (args.live || plan.uses_controller())
        && let Err(error) = preflight(&rig, &mut trace).await
    {
        return match trace.event(&rig.id, "", Event::PreflightFailed, &format!("{error:#}")) {
            Ok(()) => Err(error),
            Err(trace_error) => {
                Err(error.context(format!("record failed live preflight: {trace_error:#}")))
            }
        };
    }
    let deadline = started + Duration::from_secs(u64::from(setup.max_seconds));
    let mut progress: [MeterProgress; 2] = Default::default();
    if plan.uses_controller() {
        return regulation::run(rig, &config, &setup, &plan, &mut trace, deadline).await;
    }
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            match signal {
                Ok(()) => Err(anyhow::anyhow!("mix run interrupted")),
                Err(error) => Err(error).context("listen for Ctrl+C during mix run"),
            }
        }
        run = timeout_at(
            deadline,
            run_plan(
                &rig,
                &setup,
                &plan,
                &mut trace,
                &mut progress,
            ),
        ) => {
            run.context("mix plan deadline reached").and_then(|result| result)
        }
    };
    if let Err(error) = &result
        && let Err(record_error) = trace.event(&rig.id, "", Event::Abort, &format!("{error:#}"))
    {
        tracing::error!(
            error = format_args!("{record_error:#}"),
            "could not record mix abort before closure"
        );
    }
    let failed_meter = result.as_ref().err().and_then(|error| {
        error
            .downcast_ref::<MeterStopped>()
            .map(|stopped| stopped.0)
            .or_else(|| error.downcast_ref::<MeterReset>().map(|reset| reset.unit))
            .or_else(|| error.downcast_ref::<MeterRead>().map(|read| read.0))
    });
    let close_result = close(&rig, &mut trace, &progress, failed_meter)
        .await
        .context("check the drain and isolate the supply if closure or flow is unverified");
    match (result, close_result) {
        (Ok(()), Ok(())) => {
            println!("Both valves closed; stopped flow verified.");
            Ok(())
        }
        (Err(run_error), Ok(())) => Err(run_error),
        (Ok(()), Err(close_error)) => Err(close_error),
        (Err(run_error), Err(close_error)) => {
            Err(run_error.context(format!("emergency closure also failed: {close_error:#}")))
        }
    }
}

async fn open_rig(
    setup: &Setup,
    config: ServiceConfig,
    mode: Mode,
    simulator: Option<Simulator>,
) -> Result<Rig> {
    let installation = if let Some(simulator) = simulator {
        Installation::with_simulator(config, simulator, IO_TIMEOUT).await?
    } else {
        Installation::open_with_timeout(config, mode, IO_TIMEOUT).await?
    };
    let outlet = MixingHandle::new(&installation, &setup.hot, &setup.cold, &setup.probe)?;
    Ok(Rig {
        installation,
        outlet,
        id: setup.id.clone(),
    })
}

impl Rig {
    fn meters(&self) -> Result<[DeviceHandle; 2]> {
        Ok([
            self.outlet
                .hot
                .meter()
                .context("hot branch needs a flowmeter")?,
            self.outlet
                .cold
                .meter()
                .context("cold branch needs a flowmeter")?,
        ])
    }
}

impl RunOutput {
    fn create(root: &Path, simulated: bool) -> Result<Self> {
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_secs();
        let prefix = if simulated { "sim-mix" } else { "mix" };
        for sequence in 0..u32::MAX {
            let path = root.join(format!(
                "{prefix}-{timestamp}-{}-{sequence}.csv",
                process::id()
            ));
            match File::create_new(&path) {
                Ok(file) => {
                    return Ok(Self {
                        csv_path: path,
                        file,
                    });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("create {}", path.display()));
                }
            }
        }
        bail!("no available mix trace name in {}", root.display())
    }
}

async fn preflight(rig: &Rig, trace: &mut Trace) -> Result<()> {
    rig.outlet
        .preflight(&rig.installation)
        .await
        .context("live preflight blocked")?;
    trace.event(
        &rig.id,
        "",
        Event::PreflightPassed,
        "valves closed; meters stationary with advancing clocks; probe responsive; meter flow detection not proven",
    )?;
    Ok(())
}

async fn run_plan(
    rig: &Rig,
    setup: &Setup,
    plan: &plan::Plan,
    trace: &mut Trace,
    progress: &mut [MeterProgress; 2],
) -> Result<()> {
    let mut previous_registers: Option<[u16; sbwr::reg::COUNT]> = None;
    let mut resends = Resends::default();
    let hot_valve = rig.outlet.hot.valve();
    let cold_valve = rig.outlet.cold.valve();
    let [hot_meter, cold_meter] = rig.meters()?;
    for step in &plan.steps {
        let plan::Demand::Openings {
            hot: hot_opening,
            cold: cold_opening,
        } = step.demand
        else {
            bail!("manual runner requires opening steps");
        };
        let step_started = Instant::now();
        let hot =
            a20::encode_percent(f64::from(hot_opening.percent())).context("encode hot opening")?;
        let cold = a20::encode_percent(f64::from(cold_opening.percent()))
            .context("encode cold opening")?;
        hot_valve.set_target(&rig.installation, hot).await?;
        tracing::info!(
            step = %step.label,
            hot_percent = hot_opening.percent(),
            cold_percent = cold_opening.percent(),
            hold_s = step.hold_seconds(),
            "starting mix step"
        );
        trace.event(
            &rig.id,
            &step.label,
            Event::StepStart,
            &format!(
                "hot={}%; cold={}%; hold={}s",
                hot_opening.percent(),
                cold_opening.percent(),
                step.hold_seconds()
            ),
        )?;
        cold_valve.set_target(&rig.installation, cold).await?;
        trace.event(
            &rig.id,
            &step.label,
            Event::Command,
            &format!("hot={hot}; cold={cold} register units"),
        )?;

        let step_deadline = step_started + Duration::from_secs(u64::from(step.hold_seconds()));
        loop {
            if Instant::now() >= step_deadline {
                break;
            }
            let sample_started = Instant::now();
            let cycle = rig
                .outlet
                .sample(&rig.installation, true, true, None)
                .await?;
            let (probe, _) = cycle
                .probe
                .context("mixing cycle did not include a probe sample")?;
            let hot_reading = cycle.hot;
            let cold_reading = cycle.cold;
            ensure!(
                hot_reading.valve.error == 0,
                "hot valve {} reports error status {}",
                hot_valve.unit(),
                hot_reading.valve.error
            );
            ensure!(
                cold_reading.valve.error == 0,
                "cold valve {} reports error status {}",
                cold_valve.unit(),
                cold_reading.valve.error
            );
            let combined_flow =
                hot_reading.meter.snapshot.flow_lpm + cold_reading.meter.snapshot.flow_lpm;
            ensure!(
                combined_flow <= setup.max_flow_lpm,
                "combined flow {combined_flow:.2} L/min exceeds limit {:.2} L/min",
                setup.max_flow_lpm
            );
            ensure!(
                probe.temperature_c < setup.trip_temperature_c,
                "probe reached the configured temperature trip ({:.1} C)",
                setup.trip_temperature_c
            );
            let now = Instant::now();
            progress[0].check(
                hot_meter.unit(),
                hot_opening.percent(),
                hot_reading.meter.snapshot,
                now,
            )?;
            progress[1].check(
                cold_meter.unit(),
                cold_opening.percent(),
                cold_reading.meter.snapshot,
                now,
            )?;
            for (side, valve, status, target) in [
                ("hot", hot_valve, hot_reading.valve, hot),
                ("cold", cold_valve, cold_reading.valve, cold),
            ] {
                let outcome = valve
                    .reconcile_target(&rig.installation, status, target, &mut resends)
                    .await?;
                if let Some(event) = Event::for_target(outcome) {
                    trace.event(
                        &rig.id,
                        &step.label,
                        event,
                        &format!(
                            "{side} valve target read {}, wanted {target}",
                            status.target
                        ),
                    )?;
                }
            }
            let changed = previous_registers
                .as_ref()
                .map(|previous| {
                    previous
                        .iter()
                        .zip(probe.registers)
                        .enumerate()
                        .filter_map(|(index, (before, after))| (before != &after).then_some(index))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let other_changes = changed
                .iter()
                .copied()
                .filter(|index| ![sbwr::reg::TEMPERATURE, 7, 9].contains(index))
                .collect::<Vec<_>>();
            if !other_changes.is_empty() {
                trace.event(
                    &rig.id,
                    &step.label,
                    Event::ProbeRegisterChange,
                    &format!("registers={other_changes:?}"),
                )?;
            }
            trace.sample(
                &rig.id,
                &step.label,
                SampleChannels::Mixing(cycle),
                &changed,
            )?;
            previous_registers = Some(probe.registers);
            tokio::time::sleep_until((sample_started + SAMPLE_INTERVAL).min(step_deadline)).await;
        }
    }
    Ok(())
}

async fn close(
    rig: &Rig,
    trace: &mut Trace,
    progress: &[MeterProgress; 2],
    failed_meter: Option<u8>,
) -> Result<()> {
    let [hot_meter, cold_meter] = rig.meters()?;
    let start_trace = trace.event(
        &rig.id,
        "",
        Event::Closing,
        "requesting zero targets on both valves",
    );
    let branches = [
        (rig.outlet.hot.valve(), hot_meter),
        (rig.outlet.cold.valve(), cold_meter),
    ];
    let closure = close_and_verify(
        &rig.installation,
        std::array::from_fn::<_, 2, _>(|index| {
            let (valve, meter) = branches[index];
            CloseBranch {
                valve,
                meter: Some(meter),
                last_proven: progress[index]
                    .last_proven()
                    .filter(|_| failed_meter != Some(meter.unit())),
            }
        }),
        CLOSE_TIMEOUT,
    )
    .await;
    let (event, detail) = match &closure {
        Ok(()) => (
            Event::ClosedVerified,
            "feedback closed, flow stopped, volume stationary".to_owned(),
        ),
        Err(error)
            if matches!(
                error.downcast_ref::<CloseError>(),
                Some(CloseError::FlowUnverified(_))
            ) =>
        {
            (Event::FlowUnverified, format!("{error:#}"))
        }
        Err(error) => (Event::ClosureUnverified, format!("{error:#}")),
    };
    let end_trace = trace.event(&rig.id, "", event, &detail);
    let trace = start_trace.and(end_trace);
    match (closure, trace) {
        (Err(error), Err(trace)) => {
            Err(error.context(format!("closure trace also failed: {trace:#}")))
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(()), trace) => {
            trace.context("valves closed and verified, but the trace could not be completed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        num::NonZeroU8,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "plestev-mix-{}-{}",
                process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("could not clean up {}: {error}", self.0.display());
            }
        }
    }

    #[tokio::test]
    async fn simulated_plan_runs_and_verifies_both_valves_closed() {
        let dir = TestDir::new();
        let plan_path = dir.0.join("plan.toml");
        fs::write(
            &plan_path,
            r#"[[step]]
label = "mixed flow with meter proof"
hot = 25
cold = 25
hold_s = 8
"#,
        )
        .unwrap();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
        ])
        .unwrap();
        run_in(args, Some(&config_path), &dir.0).await.unwrap();
        let trace = fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "csv")
            })
            .unwrap();
        let content = fs::read_to_string(trace.path()).unwrap();
        assert!(content.contains("step_start"));
        assert!(content.contains("closed_verified"));
        assert!(content.contains("probe_temperature_c"));
    }

    #[tokio::test(start_paused = true)]
    async fn controller_plan_runs_from_start_through_flow_step_and_stop() {
        let dir = TestDir::new();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let plan = root.join("docs/mixing/plans/regulation.toml");
        let flags = [
            "mix",
            "--outlet",
            "shower",
            "--plan",
            plan.to_str().unwrap(),
        ];
        let config = root.join("config.toml");
        let args = Args::try_parse_from(flags.into_iter().chain(["--simulate"])).unwrap();
        run_in(args, Some(&config), &dir.0).await.unwrap();

        let path = fs::read_dir(&dir.0)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let content = fs::read_to_string(path).unwrap();
        let sample = |step: &str| {
            content
                .lines()
                .rev()
                .find_map(|line| {
                    let mut fields = line.split(',');
                    fields.next()?;
                    if !fields.next()?.is_empty() || fields.next()? != step {
                        return None;
                    }
                    let fields: Vec<_> = line.split(',').collect();
                    Some((
                        fields[21].parse::<f64>().unwrap(),
                        fields[11].parse::<f64>().unwrap() + fields[16].parse::<f64>().unwrap(),
                    ))
                })
                .unwrap_or_else(|| panic!("no sample for {step}"))
        };
        let (temperature, flow) = sample("raise to 38 C");
        assert!((temperature - 38.0).abs() <= 0.5, "{temperature} C");
        assert!((flow - 6.0).abs() <= 0.5, "{flow} L/min");
        let (_, flow) = sample("reduce flow");
        assert!((flow - 5.0).abs() <= 0.5, "{flow} L/min");
        assert_eq!(sample("stop").1, 0.0);
        assert!(content.contains(",closed_verified,"), "{content}");
    }

    #[tokio::test]
    async fn restarted_valve_target_is_resent() {
        let dir = TestDir::new();
        let plan_path = dir.0.join("restart.toml");
        fs::write(
            &plan_path,
            r#"[[step]]
label = "opening after restart"
hot = 25
cold = 25
hold_s = 2
"#,
        )
        .unwrap();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = load_config(Some(&config_path)).unwrap();
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
        ])
        .unwrap();
        let (setup, plan) = args.setup(&config).unwrap();
        let simulator = Simulator::start_with_valve_speed(
            config.simulated_installation().unwrap(),
            NonZeroU8::new(5).unwrap(),
        )
        .await
        .unwrap();
        let hot = config.valves.iter().find(|valve| valve.unit == 70).unwrap();
        simulator
            .restart_valve_on_reversals(&hot.gateway, hot.unit, 1)
            .unwrap();
        let rig = open_rig(&setup, config, Mode::Simulate, Some(simulator))
            .await
            .unwrap();
        let mut trace = Trace::create(&dir.0.join("restart.csv")).unwrap();
        let mut progress = Default::default();
        run_plan(&rig, &setup, &plan, &mut trace, &mut progress)
            .await
            .unwrap();
        assert!(progress.iter().all(MeterProgress::can_verify_stopped_flow));
        close(&rig, &mut trace, &progress, None).await.unwrap();
        let content = fs::read_to_string(dir.0.join("restart.csv")).unwrap();
        assert!(content.contains("target_resent"), "{content}");
        assert!(content.contains("closed_verified"), "{content}");
    }

    #[tokio::test]
    async fn live_preflight_checks_the_simulated_installation_without_writing() {
        let dir = TestDir::new();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = load_config(Some(&config_path)).unwrap();
        let plan_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/mixing/plans/streams.toml");
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
        ])
        .unwrap();
        let (setup, _) = args.setup(&config).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let rig = open_rig(&setup, config, Mode::Simulate, Some(simulator))
            .await
            .unwrap();
        let mut trace = Trace::create(&dir.0.join("preflight.csv")).unwrap();
        preflight(&rig, &mut trace).await.unwrap();
        let hot = rig.outlet.hot.valve();
        assert_eq!(
            hot.read_valve(&rig.installation).await.unwrap().target,
            a20::UNSET_TARGET
        );

        let target = a20::encode_percent(10.0).unwrap();
        hot.set_target(&rig.installation, target).await.unwrap();
        let error = preflight(&rig, &mut trace).await.unwrap_err();
        assert!(format!("{error:#}").contains("target is not unset or zero"));
        assert_eq!(
            hot.read_valve(&rig.installation).await.unwrap().target,
            target
        );
    }

    #[tokio::test]
    async fn over_limit_flow_aborts_without_claiming_unproven_meter_closure() {
        let dir = TestDir::new();
        let plan_path = dir.0.join("over-limit.toml");
        fs::write(
            &plan_path,
            r#"[[step]]
label = "over limit"
hot = 25
cold = 25
hold_s = 5
"#,
        )
        .unwrap();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
            "--max-flow-lpm",
            "0.2",
        ])
        .unwrap();
        let error = run_in(args, Some(&config_path), &dir.0).await.unwrap_err();
        assert!(format!("{error:#}").contains("exceeds limit"), "{error:#}");
        let trace = fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "csv")
            })
            .unwrap();
        let content = fs::read_to_string(trace.path()).unwrap();
        assert!(content.contains("abort"), "{content}");
        assert!(content.contains("flow_unverified"), "{content}");
        assert!(!content.contains("closed_verified"), "{content}");
    }

    #[tokio::test]
    async fn stalled_meter_does_not_prove_stopped_flow() {
        let dir = TestDir::new();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = load_config(Some(&config_path)).unwrap();
        let plan_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/mixing/plans/streams.toml");
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
        ])
        .unwrap();
        let (setup, _) = args.setup(&config).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let hot = config
            .flowmeters
            .iter()
            .find(|meter| meter.unit == 50)
            .unwrap();
        simulator
            .drop_out_flowmeter(&hot.gateway, hot.unit, 60.0)
            .unwrap();
        let rig = open_rig(&setup, config, Mode::Simulate, Some(simulator))
            .await
            .unwrap();
        let mut trace = Trace::create(&dir.0.join("stalled.csv")).unwrap();
        let progress = Default::default();
        let error = close(&rig, &mut trace, &progress, None).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CloseError>(),
            Some(CloseError::FlowUnverified(50))
        ));
        for branch in [rig.outlet.hot, rig.outlet.cold] {
            assert_eq!(
                branch
                    .valve()
                    .read_valve(&rig.installation)
                    .await
                    .unwrap()
                    .target,
                0
            );
        }
        let content = fs::read_to_string(dir.0.join("stalled.csv")).unwrap();
        assert!(content.contains(",flow_unverified,"), "{content}");
        assert!(!content.contains(",closed_verified,"), "{content}");
    }

    #[test]
    fn checked_in_plans_fit_configured_limits() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = load_config(Some(&config_path)).unwrap();
        let plans = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/mixing/plans");
        for name in ["streams", "grid", "dynamics", "fronts"] {
            let plan_path = plans.join(format!("{name}.toml"));
            let args = Args::try_parse_from([
                "mix",
                "--simulate",
                "--outlet",
                "shower",
                "--plan",
                plan_path.to_str().unwrap(),
            ])
            .unwrap();
            args.setup(&config)
                .unwrap_or_else(|error| panic!("{name} plan: {error:#}"));
        }
    }

    #[test]
    fn outlet_and_plan_limits_are_checked_before_connecting() {
        let dir = TestDir::new();
        let plan_path = dir.0.join("long.toml");
        fs::write(
            &plan_path,
            r#"[[step]]
label = "too long"
hot = 10
cold = 10
hold_s = 901
"#,
        )
        .unwrap();
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = load_config(Some(&config_path)).unwrap();
        let args = Args::try_parse_from([
            "mix",
            "--simulate",
            "--outlet",
            "shower",
            "--plan",
            plan_path.to_str().unwrap(),
        ])
        .unwrap();
        assert!(args.setup(&config).is_err());
    }
}
