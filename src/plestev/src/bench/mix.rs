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
use plestev_devices::{a20, k24, sbwr};
use plestev_sim::Simulator;
use thiserror::Error;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{Buses, Resends, Unanswered, load_config, resolve};
use crate::{
    config::{OutletKind, ServiceConfig},
    modbus::{Bus, NoReply},
};

const IO_TIMEOUT: Duration = Duration::from_secs(1);
const WRITE_GAP: Duration = Duration::from_millis(200);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(60);
const CLOSED_TOLERANCE: i16 = 150;
const CLOSED_FLOW_LPM: f64 = 0.1;
const FLOW_BY_PERCENT: u8 = 25;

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

#[derive(Clone)]
struct Device {
    unit: u8,
    gateway: String,
    endpoint: crate::net::Endpoint,
}

struct Setup {
    hot_valve: Device,
    cold_valve: Device,
    hot_meter: Device,
    cold_meter: Device,
    probe: Device,
    max_opening: u8,
    max_flow_lpm: f64,
    max_seconds: u32,
}

struct RunOutput {
    csv_path: PathBuf,
    file: File,
}

struct Rig {
    buses: Buses,
    _simulator: Option<Simulator>,
}

struct Cycle {
    hot_valve: a20::Status,
    cold_valve: a20::Status,
    hot_meter: k24::Snapshot,
    cold_meter: k24::Snapshot,
    probe: sbwr::Snapshot,
    timings: [f64; 5],
}

#[derive(Debug, Error)]
#[error("K24 unit {0} measured volume stopped rising while its valve was open")]
struct MeterStopped(u8);

#[derive(Debug, Error)]
#[error("K24 unit {unit} reported a reversed clock or decreasing volume")]
struct MeterReset {
    unit: u8,
}

#[derive(Default)]
struct MeterProgress {
    previous: Option<k24::Snapshot>,
    growth_due: Option<Instant>,
}

impl MeterProgress {
    fn check(&mut self, unit: u8, opening: u8, meter: k24::Snapshot, now: Instant) -> Result<()> {
        let previous = self.previous.replace(meter);
        if previous.is_some_and(|previous| {
            meter.measured_liters < previous.measured_liters
                || meter.total_liters < previous.total_liters
                || meter.timestamp < previous.timestamp
        }) {
            bail!(MeterReset { unit });
        }
        if opening < FLOW_BY_PERCENT {
            self.growth_due = None;
        } else {
            let due = self.growth_due.get_or_insert(now + Duration::from_secs(12));
            if previous.is_some_and(|previous| meter.measured_liters > previous.measured_liters) {
                *due = now + Duration::from_secs(12);
            } else if now >= *due {
                bail!(MeterStopped(unit));
            }
        }
        Ok(())
    }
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
        let hot_meter = hot_branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("hot branch {hot} has no configured flowmeter"))?;
        let cold_meter = cold_branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("cold branch {cold} has no configured flowmeter"))?;
        let probe = config.locate_probe(probe_id)?;
        ensure!(
            hot_branch.valve.endpoint == cold_branch.valve.endpoint,
            "both mixing valves must share one gateway"
        );
        ensure!(
            hot_meter.endpoint == cold_meter.endpoint && hot_meter.endpoint == probe.endpoint,
            "both meters and the temperature probe must share one sensor gateway"
        );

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
        let hot_branch_inventory = config
            .branches
            .iter()
            .find(|branch| branch.id == *hot)
            .context("configured hot branch disappeared")?;
        let cold_branch_inventory = config
            .branches
            .iter()
            .find(|branch| branch.id == *cold)
            .context("configured cold branch disappeared")?;
        let hot_valve_id = &hot_branch_inventory.valve;
        let cold_valve_id = &cold_branch_inventory.valve;
        let hot_meter_id = hot_branch_inventory
            .flowmeter
            .as_deref()
            .context("hot branch has no configured flowmeter")?;
        let cold_meter_id = cold_branch_inventory
            .flowmeter
            .as_deref()
            .context("cold branch has no configured flowmeter")?;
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
                hot_valve: Device {
                    unit: hot_branch.valve.unit,
                    gateway: config
                        .valves
                        .iter()
                        .find(|valve| valve.id == *hot_valve_id)
                        .context("configured hot valve disappeared")?
                        .gateway
                        .clone(),
                    endpoint: hot_branch.valve.endpoint,
                },
                cold_valve: Device {
                    unit: cold_branch.valve.unit,
                    gateway: config
                        .valves
                        .iter()
                        .find(|valve| valve.id == *cold_valve_id)
                        .context("configured cold valve disappeared")?
                        .gateway
                        .clone(),
                    endpoint: cold_branch.valve.endpoint,
                },
                hot_meter: Device {
                    unit: hot_meter.unit,
                    gateway: config
                        .flowmeters
                        .iter()
                        .find(|meter| meter.id == *hot_meter_id)
                        .context("configured hot flowmeter disappeared")?
                        .gateway
                        .clone(),
                    endpoint: hot_meter.endpoint.clone(),
                },
                cold_meter: Device {
                    unit: cold_meter.unit,
                    gateway: config
                        .flowmeters
                        .iter()
                        .find(|meter| meter.id == *cold_meter_id)
                        .context("configured cold flowmeter disappeared")?
                        .gateway
                        .clone(),
                    endpoint: cold_meter.endpoint.clone(),
                },
                probe: Device {
                    unit: probe.unit,
                    gateway: config
                        .probes
                        .iter()
                        .find(|sensor| sensor.id == *probe_id)
                        .context("configured temperature probe disappeared")?
                        .gateway
                        .clone(),
                    endpoint: probe.endpoint,
                },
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
    let simulator = if args.simulate {
        let simulator = Simulator::start(config.simulated_installation()?)
            .await
            .context("start configured simulator for mix plan")?;
        Some(simulator)
    } else {
        None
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
    record_event(
        &mut file,
        0.0,
        "settings",
        "",
        &format!(
            "simulated={}; outlet={}; valves={}/{}; meters={}/{}; probe={}; max_flow_lpm={:.2}; max_seconds={}; max_opening={}; flow_by_percent={}",
            args.simulate,
            args.outlet,
            setup.hot_valve.unit,
            setup.cold_valve.unit,
            setup.hot_meter.unit,
            setup.cold_meter.unit,
            setup.probe.unit,
            setup.max_flow_lpm,
            setup.max_seconds,
            setup.max_opening,
            FLOW_BY_PERCENT
        ),
    )?;

    let mut rig = open_rig(&setup, simulator).await?;
    let started = Instant::now();
    if args.live
        && let Err(error) = preflight(&mut rig.buses, &setup, &mut file, started).await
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
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            match signal {
                Ok(()) => Err(anyhow::anyhow!("mix run interrupted")),
                Err(error) => Err(error).context("listen for Ctrl+C during mix run"),
            }
        }
        run = timeout_at(deadline, run_plan(&mut rig.buses, &setup, &plan, &mut file, started)) => {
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
    let unreliable_meter = result.as_ref().err().and_then(|error| {
        error
            .downcast_ref::<MeterStopped>()
            .map(|stopped| stopped.0)
            .or_else(|| error.downcast_ref::<MeterReset>().map(|reset| reset.unit))
            .or_else(|| {
                error
                    .downcast_ref::<NoReply>()
                    .map(|reply| reply.unit)
                    .filter(|unit| [setup.hot_meter.unit, setup.cold_meter.unit].contains(unit))
            })
    });
    let close_result = timeout(
        CLOSE_TIMEOUT,
        close(&mut rig.buses, &setup, &mut file, started, unreliable_meter),
    )
    .await
    .context("close timed out")
    .and_then(|result| result)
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

async fn open_rig(setup: &Setup, simulator: Option<Simulator>) -> Result<Rig> {
    let valve_endpoint = if let Some(simulator) = &simulator {
        simulator
            .address(&setup.hot_valve.gateway)
            .with_context(|| format!("simulator has no gateway {}", setup.hot_valve.gateway))?
    } else {
        resolve(&setup.hot_valve.endpoint).await?
    };
    let sensor_endpoint = if let Some(simulator) = &simulator {
        simulator
            .address(&setup.probe.gateway)
            .with_context(|| format!("simulator has no gateway {}", setup.probe.gateway))?
    } else {
        resolve(&setup.probe.endpoint).await?
    };
    Ok(Rig {
        buses: Buses::new(valve_endpoint, sensor_endpoint, IO_TIMEOUT),
        _simulator: simulator,
    })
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

async fn read_device<T>(
    bus: &mut Bus,
    unit: u8,
    retry: bool,
    read: impl AsyncFn(&mut Bus, u8) -> Result<T>,
) -> Result<T> {
    if !retry {
        return read(bus, unit).await;
    }
    let mut unanswered = Unanswered::default();
    loop {
        if let Some(reply) = unanswered.tolerate(read(bus, unit).await)? {
            return Ok(reply);
        }
    }
}

async fn read_cycle(
    buses: &mut Buses,
    setup: &Setup,
    started: Instant,
    retry: bool,
) -> Result<Cycle> {
    let valve_reads = async |bus: &mut Bus| {
        let hot = read_device(bus, setup.hot_valve.unit, retry, Bus::read_valve).await?;
        let hot_at = Instant::now();
        let cold = read_device(bus, setup.cold_valve.unit, retry, Bus::read_valve).await?;
        anyhow::Ok((hot, cold, hot_at, Instant::now()))
    };
    let sensor_reads = async |bus: &mut Bus| {
        let (hot, hot_at) =
            read_device(bus, setup.hot_meter.unit, retry, Bus::read_flowmeter_timed).await?;
        let (cold, cold_at) =
            read_device(bus, setup.cold_meter.unit, retry, Bus::read_flowmeter_timed).await?;
        let probe = read_device(bus, setup.probe.unit, retry, Bus::read_probe_snapshot).await?;
        anyhow::Ok((hot, cold, probe, hot_at, cold_at, Instant::now()))
    };
    let (
        (hot_valve, cold_valve, hot_valve_at, cold_valve_at),
        (hot_meter, cold_meter, probe, hot_meter_at, cold_meter_at, probe_at),
    ) = match buses.separate() {
        Some((valves, sensors)) => tokio::try_join!(valve_reads(valves), sensor_reads(sensors))?,
        None => (
            valve_reads(&mut buses.valve).await?,
            sensor_reads(&mut buses.valve).await?,
        ),
    };
    Ok(Cycle {
        hot_valve,
        cold_valve,
        hot_meter,
        cold_meter,
        probe,
        timings: [
            hot_valve_at,
            cold_valve_at,
            hot_meter_at,
            cold_meter_at,
            probe_at,
        ]
        .map(|at| (at - started).as_secs_f64()),
    })
}

fn record_cycle(
    file: &mut File,
    started: Instant,
    step: &str,
    cycle: &Cycle,
    changed: &[usize],
) -> Result<()> {
    let mut fields = vec![String::new(); 27];
    fields[0] = format!("{:.3}", started.elapsed().as_secs_f64());
    fields[2] = step.to_owned();
    fields[3] = cycle.hot_valve.target.to_string();
    fields[4] = cycle.hot_valve.feedback.to_string();
    fields[5] = cycle.hot_valve.error.to_string();
    fields[6] = format!("{:.3}", cycle.timings[0]);
    fields[7] = cycle.cold_valve.target.to_string();
    fields[8] = cycle.cold_valve.feedback.to_string();
    fields[9] = cycle.cold_valve.error.to_string();
    fields[10] = format!("{:.3}", cycle.timings[1]);
    fields[11] = format!("{:.3}", cycle.hot_meter.flow_lpm);
    fields[12] = format!("{:.3}", cycle.hot_meter.total_liters);
    fields[13] = format!("{:.3}", cycle.hot_meter.measured_liters);
    fields[14] = cycle.hot_meter.timestamp.to_string();
    fields[15] = format!("{:.3}", cycle.timings[2]);
    fields[16] = format!("{:.3}", cycle.cold_meter.flow_lpm);
    fields[17] = format!("{:.3}", cycle.cold_meter.total_liters);
    fields[18] = format!("{:.3}", cycle.cold_meter.measured_liters);
    fields[19] = cycle.cold_meter.timestamp.to_string();
    fields[20] = format!("{:.3}", cycle.timings[3]);
    fields[21] = format!("{:.1}", cycle.probe.temperature_c);
    fields[22] = cycle.probe.registers[7].to_string();
    fields[23] = cycle.probe.registers[9].to_string();
    fields[24] = format!("{:.3}", cycle.timings[4]);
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

async fn preflight(
    buses: &mut Buses,
    setup: &Setup,
    file: &mut File,
    started: Instant,
) -> Result<()> {
    let first = read_cycle(buses, setup, started, false).await?;
    for (unit, address) in [
        (setup.hot_valve.unit, first.hot_valve.address),
        (setup.cold_valve.unit, first.cold_valve.address),
        (setup.hot_meter.unit, first.hot_meter.address),
        (setup.cold_meter.unit, first.cold_meter.address),
        (setup.probe.unit, first.probe.address),
    ] {
        ensure!(
            u16::from(unit) == address,
            "live preflight blocked: configured unit {unit} replied as unit {address}"
        );
    }
    ensure!(
        first.hot_meter.unit == k24::UNIT_LITERS && first.cold_meter.unit == k24::UNIT_LITERS,
        "live preflight blocked: both K24 meters must report litres"
    );
    check_closed(first.hot_valve, setup.hot_valve.unit)?;
    check_closed(first.cold_valve, setup.cold_valve.unit)?;
    ensure!(
        first.hot_meter.flow_lpm <= CLOSED_FLOW_LPM && first.cold_meter.flow_lpm <= CLOSED_FLOW_LPM,
        "live preflight blocked: a meter reports flow"
    );
    sleep(Duration::from_millis(1100)).await;
    let second = read_cycle(buses, setup, started, false).await?;
    for (unit, before, after) in [
        (setup.hot_meter.unit, first.hot_meter, second.hot_meter),
        (setup.cold_meter.unit, first.cold_meter, second.cold_meter),
    ] {
        ensure!(
            after.timestamp > before.timestamp,
            "live preflight blocked: K24 unit {unit} clock did not advance"
        );
        ensure!(
            after.total_liters == before.total_liters
                && after.measured_liters == before.measured_liters,
            "live preflight blocked: K24 unit {unit} volume changed while valves should be closed"
        );
        ensure!(
            after.flow_lpm <= CLOSED_FLOW_LPM,
            "live preflight blocked: K24 unit {unit} reports flow"
        );
    }
    check_closed(second.hot_valve, setup.hot_valve.unit)?;
    check_closed(second.cold_valve, setup.cold_valve.unit)?;
    record_event(
        file,
        started.elapsed().as_secs_f64(),
        "preflight_passed",
        "",
        "valves closed; meters stationary with advancing clocks; probe responsive",
    )?;
    Ok(())
}

fn check_closed(status: a20::Status, unit: u8) -> Result<()> {
    ensure!(
        status.error == 0,
        "live preflight blocked: valve {unit} reports error status {}",
        status.error
    );
    ensure!(
        status.target == a20::UNSET_TARGET || status.target == 0,
        "live preflight blocked: valve {unit} target is not unset or zero"
    );
    ensure!(
        (i32::from(status.feedback)).unsigned_abs() <= CLOSED_TOLERANCE as u32,
        "live preflight blocked: valve {unit} feedback is not within 1.5% of closed"
    );
    Ok(())
}

async fn run_plan(
    buses: &mut Buses,
    setup: &Setup,
    plan: &plan::Plan,
    file: &mut File,
    started: Instant,
) -> Result<()> {
    let mut previous_registers: Option<[u16; sbwr::reg::COUNT]> = None;
    let mut resends = Resends::default();
    let mut hot_meter = MeterProgress::default();
    let mut cold_meter = MeterProgress::default();
    for step in &plan.steps {
        let step_started = Instant::now();
        let hot =
            a20::encode_percent(f64::from(step.hot.percent())).context("encode hot opening")?;
        let cold =
            a20::encode_percent(f64::from(step.cold.percent())).context("encode cold opening")?;
        buses
            .valve
            .set_valve_target(setup.hot_valve.unit, hot)
            .await?;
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
        sleep(WRITE_GAP).await;
        buses
            .valve
            .set_valve_target(setup.cold_valve.unit, cold)
            .await?;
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
            let cycle = read_cycle(buses, setup, started, true).await?;
            ensure!(
                cycle.hot_valve.error == 0,
                "hot valve {} reports error status {}",
                setup.hot_valve.unit,
                cycle.hot_valve.error
            );
            ensure!(
                cycle.cold_valve.error == 0,
                "cold valve {} reports error status {}",
                setup.cold_valve.unit,
                cycle.cold_valve.error
            );
            ensure!(
                cycle.hot_meter.flow_lpm + cycle.cold_meter.flow_lpm <= setup.max_flow_lpm,
                "combined flow {:.2} L/min exceeds limit {:.2} L/min",
                cycle.hot_meter.flow_lpm + cycle.cold_meter.flow_lpm,
                setup.max_flow_lpm
            );
            let now = Instant::now();
            hot_meter.check(
                setup.hot_meter.unit,
                step.hot.percent(),
                cycle.hot_meter,
                now,
            )?;
            cold_meter.check(
                setup.cold_meter.unit,
                step.cold.percent(),
                cycle.cold_meter,
                now,
            )?;
            if needs_resend(cycle.hot_valve, hot) {
                resends
                    .resend(&mut buses.valve, setup.hot_valve.unit, hot)
                    .await?;
                record_event(
                    file,
                    started.elapsed().as_secs_f64(),
                    "target_resent",
                    &step.label,
                    "hot valve target was unset",
                )?;
            }
            if needs_resend(cycle.cold_valve, cold) {
                sleep(WRITE_GAP).await;
                resends
                    .resend(&mut buses.valve, setup.cold_valve.unit, cold)
                    .await?;
                record_event(
                    file,
                    started.elapsed().as_secs_f64(),
                    "target_resent",
                    &step.label,
                    "cold valve target was unset",
                )?;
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

fn needs_resend(status: a20::Status, target: u16) -> bool {
    status.target == a20::UNSET_TARGET
        && (i32::from(status.feedback) - i32::from(target)).unsigned_abs() > 110
}

async fn close(
    buses: &mut Buses,
    setup: &Setup,
    file: &mut File,
    started: Instant,
    unreliable_meter: Option<u8>,
) -> Result<()> {
    let hot_result = buses.valve.set_valve_target(setup.hot_valve.unit, 0).await;
    sleep(WRITE_GAP).await;
    let cold_result = buses.valve.set_valve_target(setup.cold_valve.unit, 0).await;
    for (unit, result) in [
        (setup.hot_valve.unit, hot_result),
        (setup.cold_valve.unit, cold_result),
    ] {
        if let Err(error) = result {
            tracing::warn!(
                unit,
                error = format_args!("{error:#}"),
                "zero write was not acknowledged; checking valve position and target"
            );
        }
    }
    let mut trace_error = None;
    if let Err(error) = record_event(
        file,
        started.elapsed().as_secs_f64(),
        "closing",
        "",
        "sent zero targets to both valves",
    ) {
        trace_error.get_or_insert(error);
    }

    let mut stable = 0u8;
    let mut stopped_since = None;
    loop {
        let mut valves_closed = true;
        for unit in [setup.hot_valve.unit, setup.cold_valve.unit] {
            match buses.valve.read_valve(unit).await {
                Ok(status) if status.target != 0 => {
                    valves_closed = false;
                    let result = buses.valve.set_valve_target(unit, 0).await;
                    sleep(WRITE_GAP).await;
                    let (event, detail) = match result {
                        Ok(()) => (
                            "close_target_resent",
                            format!("valve {unit} target was not zero"),
                        ),
                        Err(error) => ("closure_retry_failed", format!("valve {unit}: {error:#}")),
                    };
                    if let Err(error) =
                        record_event(file, started.elapsed().as_secs_f64(), event, "", &detail)
                    {
                        trace_error.get_or_insert(error);
                    }
                }
                Ok(status) => {
                    valves_closed &= status.error == 0
                        && status.feedback.unsigned_abs() <= CLOSED_TOLERANCE as u16;
                }
                Err(error) => {
                    valves_closed = false;
                    tracing::warn!(
                        unit,
                        error = format_args!("{error:#}"),
                        "could not verify valve closure; retrying"
                    );
                }
            }
        }
        if !valves_closed {
            stable = 0;
            stopped_since = None;
            sleep(SAMPLE_INTERVAL).await;
            continue;
        }
        let hot_meter = buses.meter().read_flowmeter(setup.hot_meter.unit).await?;
        let cold_meter = buses.meter().read_flowmeter(setup.cold_meter.unit).await?;
        let flows_stopped =
            hot_meter.flow_lpm <= CLOSED_FLOW_LPM && cold_meter.flow_lpm <= CLOSED_FLOW_LPM;
        let volumes = (
            hot_meter.total_liters,
            hot_meter.measured_liters,
            cold_meter.total_liters,
            cold_meter.measured_liters,
        );
        if !flows_stopped {
            stable = 0;
            stopped_since = None;
        } else if let Some((previous_volumes, hot_clock, cold_clock)) = stopped_since
            && previous_volumes == volumes
        {
            stable = (stable + 1).min(3);
            if stable >= 3 && hot_meter.timestamp > hot_clock && cold_meter.timestamp > cold_clock {
                if let Some(unit) = unreliable_meter {
                    if let Err(error) = record_event(
                        file,
                        started.elapsed().as_secs_f64(),
                        "flow_unverified",
                        "",
                        &format!("K24 unit {unit} may be stalled; verify the drain"),
                    ) {
                        trace_error.get_or_insert(error);
                    }
                    let message = format!(
                        "valves are closed, but flow is unverified because K24 unit {unit} may be stalled; check the drain manually"
                    );
                    return Err(match trace_error {
                        Some(error) => error.context(message),
                        None => anyhow::anyhow!(message),
                    });
                }
                if let Err(error) = record_event(
                    file,
                    started.elapsed().as_secs_f64(),
                    "closed_verified",
                    "",
                    "feedback closed, flow stopped, volume stationary",
                ) {
                    trace_error.get_or_insert(error);
                }
                if let Some(error) = trace_error {
                    return Err(error).context(
                        "valves closed and verified, but the trace could not be completed",
                    );
                }
                return Ok(());
            }
        } else {
            stable = 0;
            stopped_since = Some((volumes, hot_meter.timestamp, cold_meter.timestamp));
        }
        tokio::time::sleep(SAMPLE_INTERVAL).await;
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
label = "brief mixed flow"
hot = 25
cold = 25
hold_s = 1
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
        simulator
            .restart_valve_on_reversals(&setup.hot_valve.gateway, setup.hot_valve.unit, 1)
            .unwrap();
        let mut rig = open_rig(&setup, Some(simulator)).await.unwrap();
        let mut trace = File::create(dir.0.join("restart.csv")).unwrap();
        writeln!(trace, "{CSV_HEADER}").unwrap();
        let started = Instant::now();
        run_plan(&mut rig.buses, &setup, &plan, &mut trace, started)
            .await
            .unwrap();
        close(&mut rig.buses, &setup, &mut trace, started, None)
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
        let mut rig = open_rig(&setup, Some(simulator)).await.unwrap();
        let mut trace = File::create(dir.0.join("preflight.csv")).unwrap();
        let started = Instant::now();
        preflight(&mut rig.buses, &setup, &mut trace, started)
            .await
            .unwrap();
        assert_eq!(
            rig.buses
                .valve
                .read_valve(setup.hot_valve.unit)
                .await
                .unwrap()
                .target,
            a20::UNSET_TARGET
        );

        let target = a20::encode_percent(10.0).unwrap();
        rig.buses
            .valve
            .set_valve_target(setup.hot_valve.unit, target)
            .await
            .unwrap();
        let error = preflight(&mut rig.buses, &setup, &mut trace, started)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("target is not unset or zero"));
        assert_eq!(
            rig.buses
                .valve
                .read_valve(setup.hot_valve.unit)
                .await
                .unwrap()
                .target,
            target
        );
    }

    #[tokio::test]
    async fn over_limit_flow_aborts_and_still_verifies_closure() {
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
        assert!(error.to_string().contains("exceeds limit"), "{error:#}");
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
        assert!(content.contains("closed_verified"), "{content}");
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
        let unit = setup.hot_meter.unit;
        simulator
            .drop_out_flowmeter(&setup.hot_meter.gateway, unit, 60.0)
            .unwrap();
        let mut rig = open_rig(&setup, Some(simulator)).await.unwrap();
        let mut trace = File::create(dir.0.join("stalled.csv")).unwrap();
        let started = Instant::now();
        let meter = rig.buses.meter().read_flowmeter(unit).await.unwrap();
        let mut progress = MeterProgress::default();
        progress.check(unit, 25, meter, started).unwrap();
        let stalled = progress
            .check(unit, 27, meter, started + Duration::from_secs(12))
            .unwrap_err();
        let unreliable = stalled.downcast_ref::<MeterStopped>().unwrap().0;
        assert!(
            close(
                &mut rig.buses,
                &setup,
                &mut trace,
                started,
                Some(unreliable)
            )
            .await
            .is_err()
        );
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
