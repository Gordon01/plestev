//! Attended experiments on a configured hot/cold mixing outlet.

mod plan;

use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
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
    device_io::{
        CloseBranch, CloseError, DeviceHandle, MeterRead, MixingHandle, MixingSample,
        close_and_verify,
    },
    installation::{Installation, Mode},
    meter_progress::{FLOW_BY_PERCENT, MeterProgress, MeterReset, MeterStopped},
    modbus::{IO_TIMEOUT, Resends, TargetOutcome},
};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(60);
const CSV_HEADER: &str = concat!(
    "elapsed_s,event,step,hot_target,hot_feedback,hot_error,hot_valve_s,",
    "cold_target,cold_feedback,cold_error,cold_valve_s,",
    "hot_flow_lpm,hot_total_l,hot_measured_l,hot_clock,hot_meter_s,",
    "cold_flow_lpm,cold_total_l,cold_measured_l,cold_clock,cold_meter_s,",
    "probe_temperature_c,probe_r7,probe_r9,probe_s,probe_changed_registers,detail"
);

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
    hot: String,
    cold: String,
    probe: String,
    max_opening: u8,
    max_flow_lpm: f64,
    max_seconds: u32,
}

struct RunOutput {
    csv_path: PathBuf,
    file: File,
}

struct Rig {
    installation: Installation,
    outlet: MixingHandle,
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
        let configured_flow = hot_flow.min(cold_flow);
        let [Some(hot_seconds), Some(cold_seconds)] = [
            hot_branch.calibration_limits.max_seconds,
            cold_branch.calibration_limits.max_seconds,
        ] else {
            bail!("both mixing branches need configured max_seconds limits");
        };
        let configured_seconds = hot_seconds.min(cold_seconds);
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

        let plan = plan::Plan::load(&self.plan)?;
        let run_budget_seconds =
            u64::from(plan.total_seconds) + u64::try_from(plan.steps.len())? * 5;
        ensure!(
            run_budget_seconds <= u64::from(max_seconds),
            "plan holds total {} s plus a 5 s per-step margin, exceeding the {} s run limit",
            plan.total_seconds,
            max_seconds
        );
        for (index, step) in plan.steps.iter().enumerate() {
            ensure!(
                step.hot.percent() <= configured_opening
                    && step.cold.percent() <= configured_opening,
                "step {} exceeds the configured {}% opening limit",
                index + 1,
                configured_opening
            );
        }

        Ok((
            Setup {
                hot: hot.clone(),
                cold: cold.clone(),
                probe: probe_id.clone(),
                max_opening: configured_opening,
                max_flow_lpm,
                max_seconds,
            },
            plan,
        ))
    }
}

pub(super) async fn run(args: Args, config_path: Option<&Path>) -> Result<()> {
    run_in(args, config_path, Path::new("docs/mixing/runs")).await
}

async fn run_in(args: Args, config_path: Option<&Path>, output_root: &Path) -> Result<()> {
    let config = load_config(config_path)?;
    let (setup, plan) = args.setup(&config)?;
    let installation_mode = if args.simulate {
        Mode::Simulate
    } else {
        Mode::Live
    };
    let output = RunOutput::create(output_root, args.simulate)?;
    let mut file = output.file;
    writeln!(file, "{CSV_HEADER}")?;
    let mode = if args.live { "Live" } else { "Simulated" };
    println!(
        "{mode} mix run on outlet {}: {} step(s), {} s planned; trace {}",
        args.outlet,
        plan.steps.len(),
        plan.total_seconds,
        output.csv_path.display()
    );
    let rig = open_rig(&setup, config, installation_mode, None).await?;
    let [hot_meter_device, cold_meter_device] = rig.meters()?;
    record_event(
        &mut file,
        0.0,
        "settings",
        "",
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
    if args.live
        && let Err(error) = preflight(&rig, &mut file, started).await
    {
        record_event(
            &mut file,
            started.elapsed().as_secs_f64(),
            "preflight_failed",
            "",
            &format!("{error:#}"),
        )
        .context("record failed live preflight")?;
        return Err(error);
    }
    let deadline = started + Duration::from_secs(u64::from(setup.max_seconds));
    let mut progress: [MeterProgress; 2] = Default::default();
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
                setup.max_flow_lpm,
                &plan,
                &mut file,
                started,
                &mut progress,
            ),
        ) => {
            run.context("mix plan deadline reached").and_then(|result| result)
        }
    };
    if let Err(error) = &result
        && let Err(record_error) = record_event(
            &mut file,
            started.elapsed().as_secs_f64(),
            "abort",
            "",
            &format!("{error:#}"),
        )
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
    let close_result = close(&rig, &mut file, started, &progress, failed_meter)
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

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn record_event(
    file: &mut File,
    elapsed_s: f64,
    event: &str,
    step: &str,
    detail: &str,
) -> Result<()> {
    let mut fields = vec![String::new(); 27];
    fields[0] = format!("{elapsed_s:.3}");
    fields[1] = event.to_owned();
    fields[2] = step.to_owned();
    fields[26] = detail.to_owned();
    writeln!(
        file,
        "{}",
        fields
            .iter()
            .map(|field| csv_field(field))
            .collect::<Vec<_>>()
            .join(",")
    )?;
    file.flush()?;
    Ok(())
}

fn record_cycle(
    file: &mut File,
    started: Instant,
    step: &str,
    cycle: &MixingSample,
    changed: &[usize],
) -> Result<()> {
    let times = cycle.received_at.map(|at| (at - started).as_secs_f64());
    let mut fields = vec![String::new(); 27];
    fields[0] = format!("{:.3}", started.elapsed().as_secs_f64());
    fields[2] = step.to_owned();
    fields[3] = cycle.hot_valve.target.to_string();
    fields[4] = cycle.hot_valve.feedback.to_string();
    fields[5] = cycle.hot_valve.error.to_string();
    fields[6] = format!("{:.3}", times[0]);
    fields[7] = cycle.cold_valve.target.to_string();
    fields[8] = cycle.cold_valve.feedback.to_string();
    fields[9] = cycle.cold_valve.error.to_string();
    fields[10] = format!("{:.3}", times[1]);
    fields[11] = format!("{:.3}", cycle.hot_meter.flow_lpm);
    fields[12] = format!("{:.3}", cycle.hot_meter.total_liters);
    fields[13] = format!("{:.3}", cycle.hot_meter.measured_liters);
    fields[14] = cycle.hot_meter.timestamp.to_string();
    fields[15] = format!("{:.3}", times[2]);
    fields[16] = format!("{:.3}", cycle.cold_meter.flow_lpm);
    fields[17] = format!("{:.3}", cycle.cold_meter.total_liters);
    fields[18] = format!("{:.3}", cycle.cold_meter.measured_liters);
    fields[19] = cycle.cold_meter.timestamp.to_string();
    fields[20] = format!("{:.3}", times[3]);
    fields[21] = format!("{:.1}", cycle.probe.temperature_c);
    fields[22] = cycle.probe.registers[7].to_string();
    fields[23] = cycle.probe.registers[9].to_string();
    fields[24] = format!("{:.3}", times[4]);
    fields[25] = changed
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(";");
    write_csv_row(file, &fields)
}

fn write_csv_row(file: &mut File, fields: &[String]) -> Result<()> {
    writeln!(
        file,
        "{}",
        fields
            .iter()
            .map(|field| csv_field(field))
            .collect::<Vec<_>>()
            .join(",")
    )?;
    file.flush()?;
    Ok(())
}

async fn preflight(rig: &Rig, file: &mut File, started: Instant) -> Result<()> {
    rig.outlet
        .preflight(&rig.installation)
        .await
        .context("live preflight blocked")?;
    record_event(
        file,
        started.elapsed().as_secs_f64(),
        "preflight_passed",
        "",
        "valves closed; meters stationary with advancing clocks; probe responsive; meter flow detection not proven",
    )?;
    Ok(())
}

async fn run_plan(
    rig: &Rig,
    max_flow_lpm: f64,
    plan: &plan::Plan,
    file: &mut File,
    started: Instant,
    progress: &mut [MeterProgress; 2],
) -> Result<()> {
    let mut previous_registers: Option<[u16; sbwr::reg::COUNT]> = None;
    let mut resends = Resends::default();
    let hot_valve = rig.outlet.hot.valve();
    let cold_valve = rig.outlet.cold.valve();
    let [hot_meter, cold_meter] = rig.meters()?;
    for step in &plan.steps {
        let step_started = Instant::now();
        let hot =
            a20::encode_percent(f64::from(step.hot.percent())).context("encode hot opening")?;
        let cold =
            a20::encode_percent(f64::from(step.cold.percent())).context("encode cold opening")?;
        hot_valve.set_target(&rig.installation, hot).await?;
        tracing::info!(
            step = %step.label,
            hot_percent = step.hot.percent(),
            cold_percent = step.cold.percent(),
            hold_s = step.hold_seconds(),
            "starting mix step"
        );
        record_event(
            file,
            started.elapsed().as_secs_f64(),
            "step_start",
            &step.label,
            &format!(
                "hot={}%; cold={}%; hold={}s",
                step.hot.percent(),
                step.cold.percent(),
                step.hold_seconds()
            ),
        )?;
        cold_valve.set_target(&rig.installation, cold).await?;
        record_event(
            file,
            started.elapsed().as_secs_f64(),
            "write_acknowledged",
            &step.label,
            &format!("cold target={} register units", cold),
        )?;

        let step_deadline = step_started + Duration::from_secs(u64::from(step.hold_seconds()));
        loop {
            if Instant::now() >= step_deadline {
                break;
            }
            let sample_started = Instant::now();
            let cycle = rig.outlet.sample(&rig.installation, true).await?;
            ensure!(
                cycle.hot_valve.error == 0,
                "hot valve {} reports error status {}",
                hot_valve.unit(),
                cycle.hot_valve.error
            );
            ensure!(
                cycle.cold_valve.error == 0,
                "cold valve {} reports error status {}",
                cold_valve.unit(),
                cycle.cold_valve.error
            );
            ensure!(
                cycle.hot_meter.flow_lpm + cycle.cold_meter.flow_lpm <= max_flow_lpm,
                "combined flow {:.2} L/min exceeds limit {:.2} L/min",
                cycle.hot_meter.flow_lpm + cycle.cold_meter.flow_lpm,
                max_flow_lpm
            );
            let now = Instant::now();
            progress[0].check(hot_meter.unit(), step.hot.percent(), cycle.hot_meter, now)?;
            progress[1].check(
                cold_meter.unit(),
                step.cold.percent(),
                cycle.cold_meter,
                now,
            )?;
            for (side, valve, status, target) in [
                ("hot", hot_valve, cycle.hot_valve, hot),
                ("cold", cold_valve, cycle.cold_valve, cold),
            ] {
                let outcome = valve
                    .reconcile_target(&rig.installation, status, target, &mut resends)
                    .await?;
                let event = match outcome {
                    TargetOutcome::Unchanged => continue,
                    TargetOutcome::Written => "target_written",
                    TargetOutcome::ResentAfterRestart => "target_resent",
                };
                {
                    record_event(
                        file,
                        started.elapsed().as_secs_f64(),
                        event,
                        &step.label,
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
                        .zip(cycle.probe.registers)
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
                record_event(
                    file,
                    started.elapsed().as_secs_f64(),
                    "probe_register_change",
                    &step.label,
                    &format!("registers={other_changes:?}"),
                )?;
            }
            record_cycle(file, started, &step.label, &cycle, &changed)?;
            previous_registers = Some(cycle.probe.registers);
            tokio::time::sleep_until((sample_started + SAMPLE_INTERVAL).min(step_deadline)).await;
        }
    }
    Ok(())
}

async fn close(
    rig: &Rig,
    file: &mut File,
    started: Instant,
    progress: &[MeterProgress; 2],
    failed_meter: Option<u8>,
) -> Result<()> {
    let [hot_meter, cold_meter] = rig.meters()?;
    let start_trace = record_event(
        file,
        started.elapsed().as_secs_f64(),
        "closing",
        "",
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
                meter,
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
            "closed_verified",
            "feedback closed, flow stopped, volume stationary".to_owned(),
        ),
        Err(error)
            if matches!(
                error.downcast_ref::<CloseError>(),
                Some(CloseError::FlowUnverified(_))
            ) =>
        {
            ("flow_unverified", format!("{error:#}"))
        }
        Err(error) => ("closure_unverified", format!("{error:#}")),
    };
    let end_trace = record_event(file, started.elapsed().as_secs_f64(), event, "", &detail);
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
        let mut trace = File::create(dir.0.join("restart.csv")).unwrap();
        writeln!(trace, "{CSV_HEADER}").unwrap();
        let started = Instant::now();
        let mut progress = Default::default();
        run_plan(
            &rig,
            setup.max_flow_lpm,
            &plan,
            &mut trace,
            started,
            &mut progress,
        )
        .await
        .unwrap();
        assert!(progress.iter().all(MeterProgress::can_verify_stopped_flow));
        close(&rig, &mut trace, started, &progress, None)
            .await
            .unwrap();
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
            "--live",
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
        let mut trace = File::create(dir.0.join("preflight.csv")).unwrap();
        let started = Instant::now();
        preflight(&rig, &mut trace, started).await.unwrap();
        let hot = rig.outlet.hot.valve();
        assert_eq!(
            hot.read_valve(&rig.installation).await.unwrap().target,
            a20::UNSET_TARGET
        );

        let target = a20::encode_percent(10.0).unwrap();
        hot.set_target(&rig.installation, target).await.unwrap();
        let error = preflight(&rig, &mut trace, started).await.unwrap_err();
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
        let mut trace = File::create(dir.0.join("stalled.csv")).unwrap();
        let started = Instant::now();
        let progress = Default::default();
        let error = close(&rig, &mut trace, started, &progress, None)
            .await
            .unwrap_err();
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
