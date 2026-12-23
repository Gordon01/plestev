//! Bench tools for the Modbus devices behind any endpoint, real or simulated: decoded probes,
//! raw register access, valve moves sampled alongside a flowmeter, and serial gateway set-up.

use std::{
    fmt::{self, Write as _},
    fs::File,
    io::{BufWriter, Write as _},
    net::SocketAddr,
    num::ParseIntError,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use plestev_devices::{
    a20,
    bus::{Branch, FlowmeterId, default_valve_unit},
    k24::{self, reg},
};
use plestev_sim::{PlantOptions, Simulator};
use thiserror::Error;
use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use crate::{gateway, modbus::Bus, net};

mod calibrate;

const DEFAULT_PORT: u16 = 502;
/// Re-sends of a lost target allowed per move. A re-sent opening can restart the controller
/// again; the bench valve once lost its target at three starts in a row.
const MAX_RESENDS: u8 = 5;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Decode every known register of A20-485 valves and K24 flowmeters.
    Probe {
        #[command(flatten)]
        connection: Connection,
        /// A20-485 valve unit ID; repeat for several valves.
        #[arg(long)]
        valve: Vec<u8>,
        /// K24 flowmeter unit ID; repeat for several meters.
        #[arg(long)]
        flowmeter: Vec<u8>,
    },
    /// Read raw registers.
    Read {
        #[command(flatten)]
        connection: Connection,
        #[arg(long)]
        unit: u8,
        /// First register, decimal or 0x-prefixed hex.
        #[arg(long, value_parser = parse_u16)]
        address: u16,
        #[arg(long, default_value_t = 1)]
        count: u16,
        /// Read input registers (function 4) instead of holding registers (function 3).
        #[arg(long)]
        input: bool,
    },
    /// Write raw holding registers: one value uses function 6, several use function 16.
    Write {
        #[command(flatten)]
        connection: Connection,
        #[arg(long)]
        unit: u8,
        /// First register, decimal or 0x-prefixed hex.
        #[arg(long, value_parser = parse_u16)]
        address: u16,
        /// Use function 16 for a single value too. A20-485 valves never answer function 6,
        /// and an unanswered request can stall a gateway until it is rebooted.
        #[arg(long)]
        multiple: bool,
        #[arg(required = true, value_parser = parse_u16)]
        values: Vec<u16>,
    },
    /// Move or watch an A20-485 valve.
    #[command(subcommand)]
    Valve(ValveCommand),
    /// Measure opening and closing curves for one valve and its branch meter.
    Calibrate(calibrate::Args),
    /// Find, show and set up serial gateways over their management port.
    #[command(subcommand)]
    Gateway(gateway::Command),
}

#[derive(Debug, Subcommand)]
pub enum ValveCommand {
    /// Set a target, then sample until the feedback stays within tolerance of it.
    Move {
        #[command(flatten)]
        connection: Connection,
        #[command(flatten)]
        units: ValveUnits,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        recording: Recording,
        /// Give up if the valve has not settled after this many seconds.
        #[arg(long, default_value_t = 20.0)]
        timeout: f64,
        /// Settled means within this many percent of the target...
        #[arg(long, default_value_t = 1.0)]
        tolerance: f64,
        /// ...for this many seconds.
        #[arg(long, default_value_t = 0.5)]
        stable_for: f64,
    },
    /// Sample a valve, and optionally a flowmeter, without writing anything.
    Watch {
        #[command(flatten)]
        connection: Connection,
        #[command(flatten)]
        units: ValveUnits,
        #[command(flatten)]
        recording: Recording,
        /// Stop after this many samples instead of running until Ctrl+C.
        #[arg(long)]
        samples: Option<usize>,
    },
}

#[derive(Debug, Args)]
pub struct Connection {
    /// Modbus TCP endpoint as HOST or HOST:PORT; the port defaults to 502.
    #[arg(long, env = "PLESTEV_ENDPOINT")]
    pub endpoint: Option<String>,
    /// Use an in-process simulator instead of --endpoint.
    #[arg(long)]
    pub simulate: bool,
    /// Per-request timeout in milliseconds.
    #[arg(long, default_value_t = 1000)]
    pub io_timeout_ms: u64,
}

/// An open bus; keeps the simulator alive when `--simulate` is used.
pub struct Session {
    pub bus: Bus,
    _simulator: Option<Simulator>,
}

impl Connection {
    pub async fn open(&self) -> Result<Session> {
        let io_timeout = Duration::from_millis(self.io_timeout_ms);
        if self.simulate {
            let simulator = Simulator::start(PlantOptions {
                channels: 1,
                capacity_lpm: 20.0,
            })
            .await?;
            let unit = |branch| {
                let valve = default_valve_unit(0, branch).expect("channel 0 has valves");
                let meter = FlowmeterId::new(0, branch).expect("channel 0 has meters");
                (valve, meter.unit_id())
            };
            let ((hot_valve, hot_meter), (cold_valve, cold_meter)) =
                (unit(Branch::Hot), unit(Branch::Cold));
            eprintln!(
                "simulator on {}: valves {hot_valve} (hot) and {cold_valve} (cold), \
                 flowmeters {hot_meter} (hot) and {cold_meter} (cold)",
                simulator.address()
            );
            return Ok(Session {
                bus: Bus::new(simulator.address(), io_timeout),
                _simulator: Some(simulator),
            });
        }
        let endpoint = self
            .endpoint
            .as_deref()
            .context("pass --endpoint HOST:PORT (or set PLESTEV_ENDPOINT), or --simulate")?;
        Ok(Session {
            bus: Bus::new(resolve(endpoint).await?, io_timeout),
            _simulator: None,
        })
    }
}

async fn resolve(endpoint: &str) -> Result<SocketAddr> {
    net::resolve(endpoint, DEFAULT_PORT)
        .await?
        .into_iter()
        .next()
        .with_context(|| format!("Modbus endpoint {endpoint} has no address"))
}

/// The valve to drive or watch, and the flowmeter sampled with it.
#[derive(Clone, Copy, Debug, Args)]
pub struct ValveUnits {
    /// A20-485 valve unit ID.
    #[arg(long)]
    pub unit: u8,
    /// K24 flowmeter unit ID whose flow is sampled alongside.
    #[arg(long)]
    pub flowmeter: Option<u8>,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct TargetArgs {
    /// Target opening in percent, 0-100.
    #[arg(long)]
    to: Option<f64>,
    /// Raw target register value, sent without checking the 0-10,000 scale.
    #[arg(long)]
    raw: Option<u16>,
}

impl TargetArgs {
    fn register(&self) -> Result<u16> {
        match (self.to, self.raw) {
            (Some(percent), None) => a20::encode_percent(percent)
                .with_context(|| format!("--to {percent} is outside 0-100 %")),
            (None, Some(raw)) => Ok(raw),
            _ => bail!("pass exactly one of --to and --raw"),
        }
    }
}

#[derive(Debug, Args)]
pub struct Recording {
    /// Sampling interval in milliseconds.
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u64).range(100..))]
    pub interval_ms: u64,
    /// Also write the samples to this CSV file.
    #[arg(long)]
    pub csv: Option<PathBuf>,
}

impl Recording {
    fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// When the valve reading arrived; the flow is read after it.
    pub elapsed_s: f64,
    pub valve: a20::Status,
    pub flow_lpm: Option<f64>,
}

impl Sample {
    pub const CSV_HEADER: &str = "elapsed_s,target,feedback,feedback_percent,error,flow_lpm";

    pub fn csv_row(&self) -> String {
        let percent = a20::feedback_percent(self.valve.feedback);
        let flow = self
            .flow_lpm
            .map(|flow| format!("{flow:.2}"))
            .unwrap_or_default();
        format!(
            "{:.3},{},{},{percent:.2},{},{flow}",
            self.elapsed_s, self.valve.target, self.valve.feedback, self.valve.error
        )
    }
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:8.2} s  target {}  feedback {}  error {}",
            self.elapsed_s,
            Position(self.valve.target),
            Feedback(self.valve.feedback),
            self.valve.error
        )?;
        if let Some(flow) = self.flow_lpm {
            write!(f, "  flow {flow:6.2} L/min")?;
        }
        Ok(())
    }
}

/// A raw target register with its percentage, or a flag when it is off the documented scale.
struct Position(u16);

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.0, a20::decode_percent(self.0)) {
            (_, Some(percent)) => write!(f, "{:5} ({percent:6.2} %)", self.0),
            (a20::UNSET_TARGET, None) => write!(f, "{:5} (unset)", self.0),
            (_, None) => write!(f, "{:5} (off-scale)", self.0),
        }
    }
}

/// The signed feedback register with its percentage.
struct Feedback(i16);

impl fmt::Display for Feedback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = a20::feedback_percent(self.0);
        write!(f, "{:5} ({percent:6.2} %)", self.0)
    }
}

pub async fn read_sample(bus: &mut Bus, units: ValveUnits, started: Instant) -> Result<Sample> {
    let valve = bus.read_valve(units.unit).await?;
    let elapsed_s = started.elapsed().as_secs_f64();
    let flow_lpm = match units.flowmeter {
        Some(unit) => Some(bus.read_flow_lpm(unit).await?),
        None => None,
    };
    Ok(Sample {
        elapsed_s,
        valve,
        flow_lpm,
    })
}

fn ticker(interval: Duration) -> Interval {
    let mut ticker = time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

#[derive(Clone, Copy, Debug)]
pub struct MoveOptions {
    pub interval: Duration,
    pub timeout: Duration,
    /// Raw position units.
    pub tolerance: u16,
    pub stable_for: Duration,
}

#[derive(Default)]
struct Settlement {
    since: Option<f64>,
}

impl Settlement {
    fn observe(
        &mut self,
        target: u16,
        feedback: i16,
        elapsed_s: f64,
        options: MoveOptions,
    ) -> Option<f64> {
        if (i32::from(feedback) - i32::from(target)).unsigned_abs() > options.tolerance.into() {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(elapsed_s);
        (elapsed_s - since >= options.stable_for.as_secs_f64()).then_some(since)
    }
}

/// The valve kept losing its target to controller restarts.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("valve {unit} lost its target {losses} times in one move; its controller keeps restarting")]
pub struct LostTarget {
    pub unit: u8,
    pub losses: u8,
}

/// Re-sends a target that the valve lost when its controller restarted (see `docs/a20/`).
#[derive(Default)]
struct Resends(u8);

impl Resends {
    async fn resend(&mut self, bus: &mut Bus, unit: u8, target: u16) -> Result<()> {
        self.0 += 1;
        ensure!(
            self.0 <= MAX_RESENDS,
            LostTarget {
                unit,
                losses: self.0
            }
        );
        tracing::warn!(
            unit,
            target,
            resends = self.0,
            "valve lost its target; re-sending it"
        );
        bus.set_valve_target(unit, target).await
    }
}

#[derive(Debug)]
pub struct MoveReport {
    pub samples: Vec<Sample>,
    /// When the feedback entered the tolerance band for good.
    pub reached_after_s: f64,
    pub settled_after_s: f64,
    /// Times the valve lost the target and it was re-sent.
    pub resends: u8,
}

/// Writes `target`, then samples until the feedback stays within tolerance for `stable_for`.
/// Re-sends the target if the valve loses it, which also restarts the settling time.
pub async fn move_valve(
    bus: &mut Bus,
    units: ValveUnits,
    target: u16,
    options: MoveOptions,
    mut on_sample: impl FnMut(&Sample) -> Result<()>,
) -> Result<MoveReport> {
    let started = Instant::now();
    bus.set_valve_target(units.unit, target).await?;
    let mut ticker = ticker(options.interval);
    let mut samples = Vec::new();
    let mut settlement = Settlement::default();
    let mut resends = Resends::default();
    loop {
        ticker.tick().await;
        let sample = read_sample(bus, units, started).await?;
        on_sample(&sample)?;
        samples.push(sample);
        let feedback = sample.valve.feedback;
        if sample.valve.error != 0 {
            bail!(
                "valve {} reports error status {} at feedback {}",
                units.unit,
                sample.valve.error,
                Feedback(feedback)
            );
        }
        if sample.valve.target == a20::UNSET_TARGET {
            settlement = Settlement::default();
            resends.resend(bus, units.unit, target).await?;
        } else if let Some(since) = settlement.observe(target, feedback, sample.elapsed_s, options)
        {
            return Ok(MoveReport {
                samples,
                reached_after_s: since,
                settled_after_s: sample.elapsed_s,
                resends: resends.0,
            });
        }
        if started.elapsed() >= options.timeout {
            bail!(
                "valve {} did not settle at {} within {:.1} s; last feedback {}",
                units.unit,
                Position(target),
                options.timeout.as_secs_f64(),
                Feedback(feedback)
            );
        }
    }
}

/// Samples without writing, `samples` times or forever.
pub async fn watch(
    bus: &mut Bus,
    units: ValveUnits,
    interval: Duration,
    samples: Option<usize>,
    mut on_sample: impl FnMut(&Sample) -> Result<()>,
) -> Result<()> {
    let started = Instant::now();
    let mut ticker = ticker(interval);
    for _ in 0..samples.unwrap_or(usize::MAX) {
        ticker.tick().await;
        on_sample(&read_sample(bus, units, started).await?)?;
    }
    Ok(())
}

/// Prints samples and mirrors them into an optional CSV file, flushed per row so an
/// interrupted run keeps its data.
struct Recorder {
    csv: Option<BufWriter<File>>,
}

impl Recorder {
    fn create(path: Option<&Path>) -> Result<Self> {
        let csv = path
            .map(|path| -> Result<_> {
                let file =
                    File::create(path).with_context(|| format!("create {}", path.display()))?;
                let mut csv = BufWriter::new(file);
                writeln!(csv, "{}", Sample::CSV_HEADER)?;
                Ok(csv)
            })
            .transpose()?;
        Ok(Self { csv })
    }

    fn record(&mut self, sample: &Sample) -> Result<()> {
        println!("{sample}");
        if let Some(csv) = &mut self.csv {
            writeln!(csv, "{}", sample.csv_row())?;
            csv.flush()?;
        }
        Ok(())
    }
}

fn line(out: &mut String, address: u16, name: &str, value: impl fmt::Display) {
    let _ = writeln!(out, "  {address:#06x}  {name:<18} {value}");
}

fn address_note(address: u16, unit: u8) -> String {
    if address == u16::from(unit) {
        address.to_string()
    } else {
        format!("{address} (differs from the unit ID)")
    }
}

pub fn describe_valve(unit: u8, status: a20::Status, (delay, action): (u16, u16)) -> String {
    let mut out = format!("A20-485 valve, unit {unit}\n");
    line(
        &mut out,
        a20::ADDRESS,
        "address",
        address_note(status.address, unit),
    );
    line(
        &mut out,
        a20::POSITION_SETTING,
        "target",
        Position(status.target),
    );
    let error = match status.error {
        0 => "0 (normal)".to_owned(),
        1 => "1 (stalled)".to_owned(),
        other => format!("{other} (undocumented)"),
    };
    line(&mut out, a20::ERROR_STATUS, "error status", error);
    line(
        &mut out,
        a20::POSITION_FEEDBACK,
        "feedback",
        Feedback(status.feedback),
    );
    let delay = match delay {
        0 => "0 (disabled)".to_owned(),
        seconds => format!("{seconds} s"),
    };
    line(&mut out, a20::COMMUNICATION_LOSS_DELAY, "loss delay", delay);
    line(
        &mut out,
        a20::COMMUNICATION_LOSS_ACTION,
        "loss action",
        Position(action),
    );
    out
}

pub fn describe_flowmeter(unit: u8, meter: &k24::Snapshot) -> String {
    let mut out = format!("K24 flowmeter, unit {unit}\n");
    let mut line =
        |address: usize, name, value: String| line(&mut out, address as u16, name, value);
    line(reg::ADDRESS, "address", address_note(meter.address, unit));
    line(reg::BAUD_RATE, "baud rate", meter.baud_rate.to_string());
    line(
        reg::PRODUCT_INFO,
        "product info",
        format!("{:#010x}", meter.product_info),
    );
    line(
        reg::HARDWARE_INFO,
        "hardware info",
        format!("{:#010x}", meter.hardware_info),
    );
    line(
        reg::SOFTWARE_INFO,
        "software info",
        format!("{:#010x}", meter.software_info),
    );
    line(
        reg::MEASURED_VALUE,
        "measured value",
        format!("{:.3} L", meter.measured_liters),
    );
    line(
        reg::SHIFT_TOTAL,
        "shift total",
        format!("{} (raw, scale unknown)", meter.shift_total),
    );
    line(reg::TOTAL, "total", format!("{:.2} L", meter.total_liters));
    line(
        reg::AVERAGE_FLOW,
        "average flow",
        format!("{} (raw, scale unknown)", meter.average_flow),
    );
    let unit_code = match meter.unit {
        k24::UNIT_LITERS => "3 (litres)".to_owned(),
        other => format!("{other} (totals above assume litres)"),
    };
    line(reg::UNIT, "unit", unit_code);
    line(
        reg::COEFFICIENT,
        "coefficient",
        meter.coefficient.to_string(),
    );
    line(
        reg::CORRECTION_PULSE,
        "correction pulse",
        meter.correction_pulse.to_string(),
    );
    line(reg::TIMESTAMP, "timestamp", meter.timestamp.to_string());
    line(
        reg::INSTANTANEOUS_FLOW,
        "flow",
        format!("{:.2} L/min", meter.flow_lpm),
    );
    line(
        reg::TIME_UNIT,
        "time unit",
        format!("{} (per minute)", k24::TIME_UNIT_MINUTE),
    );
    out
}

pub fn format_registers(address: u16, values: &[u16]) -> String {
    values
        .iter()
        .enumerate()
        .map(|(offset, value)| {
            let register = u32::from(address) + offset as u32;
            format!("{register:#06x}  {value:5}  {value:#06x}\n")
        })
        .collect()
}

/// A register address or value, in decimal or with a 0x prefix.
fn parse_u16(text: &str) -> Result<u16, ParseIntError> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16),
        None => text.parse(),
    }
}

fn seconds(value: f64, flag: &str) -> Result<Duration> {
    Duration::try_from_secs_f64(value)
        .with_context(|| format!("{flag} must be a non-negative number of seconds"))
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Probe {
            connection,
            valve,
            flowmeter,
        } => probe(&connection, &valve, &flowmeter).await,
        Command::Read {
            connection,
            unit,
            address,
            count,
            input,
        } => {
            let mut session = connection.open().await?;
            let values = if input {
                session.bus.read_input(unit, address, count).await?
            } else {
                session.bus.read_holding(unit, address, count).await?
            };
            print!("{}", format_registers(address, &values));
            Ok(())
        }
        Command::Write {
            connection,
            unit,
            address,
            multiple,
            values,
        } => {
            let mut session = connection.open().await?;
            match values.as_slice() {
                [value] if !multiple => session.bus.write_register(unit, address, *value).await?,
                values => session.bus.write_registers(unit, address, values).await?,
            }
            println!(
                "wrote {} register(s) from {address:#06x} on unit {unit}",
                values.len()
            );
            Ok(())
        }
        Command::Valve(ValveCommand::Move {
            connection,
            units,
            target,
            recording,
            timeout,
            tolerance,
            stable_for,
        }) => {
            let target = target.register()?;
            let options = MoveOptions {
                interval: recording.interval(),
                timeout: seconds(timeout, "--timeout")?,
                tolerance: a20::encode_percent(tolerance)
                    .context("--tolerance must be within 0-100 %")?,
                stable_for: seconds(stable_for, "--stable-for")?,
            };
            let mut recorder = Recorder::create(recording.csv.as_deref())?;
            let mut session = connection.open().await?;
            let report = move_valve(&mut session.bus, units, target, options, |sample| {
                recorder.record(sample)
            })
            .await?;
            print!(
                "reached {} after {:.2} s, settled after {:.2} s",
                Position(target),
                report.reached_after_s,
                report.settled_after_s
            );
            if report.resends > 0 {
                print!(
                    "; re-sent the target {} time(s) after the valve lost it",
                    report.resends
                );
            }
            println!();
            Ok(())
        }
        Command::Valve(ValveCommand::Watch {
            connection,
            units,
            recording,
            samples,
        }) => {
            let mut recorder = Recorder::create(recording.csv.as_deref())?;
            let mut session = connection.open().await?;
            watch(
                &mut session.bus,
                units,
                recording.interval(),
                samples,
                |sample| recorder.record(sample),
            )
            .await
        }
        Command::Calibrate(args) => calibrate::run(args).await,
        Command::Gateway(command) => gateway::run(command).await,
    }
}

async fn probe(connection: &Connection, valves: &[u8], flowmeters: &[u8]) -> Result<()> {
    if valves.is_empty() && flowmeters.is_empty() {
        bail!("pass at least one --valve or --flowmeter unit ID");
    }
    let mut session = connection.open().await?;
    let bus = &mut session.bus;
    let mut failures = 0;
    for &unit in valves {
        let described = async {
            let status = bus.read_valve(unit).await?;
            let loss = bus.read_valve_loss(unit).await?;
            anyhow::Ok(describe_valve(unit, status, loss))
        };
        match described.await {
            Ok(text) => print!("{text}"),
            Err(error) => {
                failures += 1;
                eprintln!("A20-485 valve, unit {unit}: {error:#}");
            }
        }
    }
    for &unit in flowmeters {
        match bus.read_flowmeter(unit).await {
            Ok(meter) => print!("{}", describe_flowmeter(unit, &meter)),
            Err(error) => {
                failures += 1;
                eprintln!("K24 flowmeter, unit {unit}: {error:#}");
            }
        }
    }
    if failures > 0 {
        bail!("{failures} device(s) could not be probed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn simulated() -> (Simulator, Bus, ValveUnits) {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 20.0,
        })
        .await
        .unwrap();
        let bus = Bus::new(simulator.address(), Duration::from_millis(400));
        let units = ValveUnits {
            unit: default_valve_unit(0, Branch::Hot).unwrap(),
            flowmeter: Some(FlowmeterId::new(0, Branch::Hot).unwrap().unit_id()),
        };
        (simulator, bus, units)
    }

    fn options() -> MoveOptions {
        MoveOptions {
            interval: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
            tolerance: 100,
            stable_for: Duration::from_millis(200),
        }
    }

    #[tokio::test]
    async fn move_samples_until_the_feedback_settles_and_records_flow() {
        let (_simulator, mut bus, units) = simulated().await;
        let mut seen = 0;
        let report = move_valve(&mut bus, units, 1000, options(), |_| {
            seen += 1;
            Ok(())
        })
        .await
        .unwrap();
        // A 0.3 s pause before the first move, then about 1.4 s to cover 9 % while speeding up.
        assert!((1.5..2.5).contains(&report.reached_after_s), "{report:?}");
        assert_eq!(seen, report.samples.len());
        assert!(report.samples[0].valve.feedback < 900);
        let last = report.samples.last().unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (1000, 1000));
        assert!((last.flow_lpm.unwrap() - 1.0).abs() < 0.01, "{last:?}");
    }

    #[tokio::test]
    async fn move_stops_when_the_valve_reports_a_stall() {
        let (_simulator, mut bus, units) = simulated().await;
        bus.write_registers(units.unit, a20::ERROR_STATUS, &[1])
            .await
            .unwrap();
        let error = move_valve(&mut bus, units, 5000, options(), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("error status 1"), "{error:#}");
    }

    #[tokio::test]
    async fn move_re_sends_a_lost_target_and_ignores_reads_during_the_restart() {
        let (simulator, mut bus, units) = simulated().await;
        move_valve(&mut bus, units, 1000, options(), |_| Ok(()))
            .await
            .unwrap();
        simulator.restart_valve_on_reversals(units.unit, 1).unwrap();
        let report = move_valve(&mut bus, units, 0, options(), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(report.resends, 1);
        let lost = |sample: &&Sample| sample.valve.target == a20::UNSET_TARGET;
        assert!(
            report
                .samples
                .iter()
                .filter(lost)
                .any(|s| s.valve.feedback == 0)
        );
        // Two reversal pauses and 1.4 s of travel, counted from the first write.
        assert!(report.reached_after_s > 1.8, "{report:?}");
        let last = report.samples.last().unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (0, 0));
    }

    #[tokio::test]
    async fn move_gives_up_on_a_valve_that_keeps_losing_its_target() {
        let (simulator, mut bus, units) = simulated().await;
        simulator
            .restart_valve_on_reversals(units.unit, MAX_RESENDS + 1)
            .unwrap();
        let options = MoveOptions {
            timeout: Duration::from_secs(10),
            ..options()
        };
        let error = move_valve(&mut bus, units, 1000, options, |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<LostTarget>(),
            Some(&LostTarget {
                unit: units.unit,
                losses: MAX_RESENDS + 1
            })
        );
    }

    #[tokio::test]
    async fn watch_samples_without_writing() {
        let (_simulator, mut bus, units) = simulated().await;
        let mut samples = Vec::new();
        watch(
            &mut bus,
            units,
            Duration::from_millis(20),
            Some(3),
            |sample| {
                samples.push(*sample);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(samples.len(), 3);
        assert!(
            samples
                .iter()
                .all(|sample| sample.valve.target == a20::UNSET_TARGET)
        );
    }

    #[test]
    fn probe_flags_registers_outside_the_documented_map() {
        // Read from a real A20-485 (unit 71) before it had been commanded.
        let status = a20::Status {
            address: 71,
            target: 32768,
            error: 0,
            feedback: 975,
        };
        let text = describe_valve(71, status, (0, 0));
        assert!(text.contains("32768 (unset)"), "{text}");
        assert!(text.contains("975 (  9.75 %)"), "{text}");
        assert!(text.contains("0 (disabled)"), "{text}");
        // The same valve once closed.
        let status = a20::Status {
            address: 70,
            target: 10_001,
            error: 2,
            feedback: -16,
        };
        let text = describe_valve(71, status, (5, 0));
        assert!(text.contains("70 (differs from the unit ID)"), "{text}");
        assert!(text.contains("10001 (off-scale)"), "{text}");
        assert!(text.contains("2 (undocumented)"), "{text}");
        assert!(text.contains("-16 ( -0.16 %)"), "{text}");
    }

    #[test]
    fn register_dumps_and_arguments_handle_the_edges_of_the_address_space() {
        assert_eq!(format_registers(0xffff, &[71]), "0xffff     71  0x0047\n");
        assert_eq!(parse_u16("0x11"), Ok(0x11));
        assert_eq!(parse_u16("17"), Ok(17));
        assert!(parse_u16("0x10000").is_err());
    }
}
