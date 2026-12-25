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

use crate::net::Endpoint;
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use plestev_devices::{
    a20,
    k24::{self, reg},
    sbwr,
};
use plestev_sim::Simulator;
use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use crate::{
    config::{DEFAULT_CONFIG, ServiceConfig},
    gateway,
    modbus::{Bus, NoReply},
};

mod calibrate;
mod mix;

/// Reads of one device in a row that may go unanswered. The bench valve left at most one at a
/// time, as its controller restarted, and meter 50 left one. More point to a dead device or
/// bus, and a series of unanswered requests can stall the gateway.
const UNANSWERED_READS: u8 = 2;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Decode every known register of A20-485 valves, K24 flowmeters and SBWR temperature
    /// probes.
    Probe {
        #[command(flatten)]
        connection: Connection,
        /// A20-485 valve unit ID; repeat for several valves.
        #[arg(long)]
        valve: Vec<u8>,
        /// K24 flowmeter unit ID; repeat for several meters.
        #[arg(long)]
        flowmeter: Vec<u8>,
        /// SBWR temperature probe unit ID; repeat for several probes.
        #[arg(long)]
        temperature: Vec<u8>,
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
    /// Drive both valves of a mixing outlet through a recorded experiment plan.
    Mix(mix::Args),
    /// Find, show and set up serial gateways through their management interfaces.
    #[command(subcommand)]
    Gateway(gateway::Command),
}

#[derive(Debug, Subcommand)]
pub enum ValveCommand {
    /// Set a target, then sample until the feedback stays within tolerance of it.
    Move {
        #[command(flatten)]
        rig: RigArgs,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        recording: Recording,
        /// Give up if the valve has not settled this many seconds after the target was last
        /// sent. A lost target is re-sent as often as the valve loses it.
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
        rig: RigArgs,
        #[command(flatten)]
        recording: Recording,
        /// Stop after this many samples instead of running until Ctrl+C.
        #[arg(long)]
        samples: Option<usize>,
    },
}

#[derive(Debug, Args)]
pub struct Connection {
    /// Gateway ID from the selected configuration.
    #[arg(long)]
    gateway: String,
    /// Simulate the configured installation instead of connecting to its gateway.
    #[arg(long)]
    simulate: bool,
    /// Per-request timeout in milliseconds.
    #[arg(long, default_value_t = 1000)]
    io_timeout_ms: u64,
}

/// An open bus; keeps the simulator alive when `--simulate` is used.
struct Session {
    bus: Bus,
    _simulator: Option<Simulator>,
}

impl Connection {
    async fn open(&self, config_path: Option<&Path>) -> Result<Session> {
        let io_timeout = Duration::from_millis(self.io_timeout_ms);
        let config = load_config(config_path)?;
        let gateway = config
            .gateways
            .iter()
            .find(|gateway| gateway.id == self.gateway)
            .with_context(|| format!("no gateway {} in the configuration", self.gateway))?;
        if self.simulate {
            let simulator = Simulator::start(config.simulated_installation()?).await?;
            let address = simulator
                .address(&self.gateway)
                .with_context(|| format!("simulator has no gateway {}", self.gateway))?;
            eprintln!("simulated gateway {} on {address}", self.gateway);
            return Ok(Session::simulated(address, io_timeout, simulator));
        }
        let address = resolve(&gateway.modbus_endpoint).await?;
        Session::live(address, io_timeout).await
    }
}

impl Session {
    async fn live(endpoint: SocketAddr, io_timeout: Duration) -> Result<Self> {
        Ok(Self {
            bus: Bus::new(endpoint, io_timeout),
            _simulator: None,
        })
    }

    fn simulated(endpoint: SocketAddr, io_timeout: Duration, simulator: Simulator) -> Self {
        Self {
            bus: Bus::new(endpoint, io_timeout),
            _simulator: Some(simulator),
        }
    }
}

async fn resolve(endpoint: &Endpoint) -> Result<SocketAddr> {
    endpoint
        .resolve()
        .await?
        .into_iter()
        .next()
        .with_context(|| format!("Modbus endpoint {endpoint} has no address"))
}

fn load_config(path: Option<&Path>) -> Result<ServiceConfig> {
    ServiceConfig::load(path.unwrap_or(Path::new(DEFAULT_CONFIG)))
}

/// The bus a valve is on and, when it is another one, the bus its flowmeter is on. Units
/// behind one endpoint share a connection, so their requests keep taking turns.
pub struct Buses {
    pub valve: Bus,
    meter: Option<Bus>,
}

impl Buses {
    pub fn new(valve: SocketAddr, meter: SocketAddr, timeout: Duration) -> Self {
        Self {
            valve: Bus::new(valve, timeout),
            meter: (meter != valve).then(|| Bus::new(meter, timeout)),
        }
    }

    pub fn shared(bus: Bus) -> Self {
        Self {
            valve: bus,
            meter: None,
        }
    }

    pub fn meter(&mut self) -> &mut Bus {
        self.meter.as_mut().unwrap_or(&mut self.valve)
    }

    fn separate(&mut self) -> Option<(&mut Bus, &mut Bus)> {
        self.meter.as_mut().map(|meter| (&mut self.valve, meter))
    }

    /// Drops every connection, so that the next request on each bus reconnects.
    fn reconnect(&mut self, timeout: Duration) {
        for bus in [Some(&mut self.valve), self.meter.as_mut()]
            .into_iter()
            .flatten()
        {
            *bus = Bus::new(bus.endpoint(), timeout);
        }
    }
}

/// The valve to drive or watch, and the flowmeter sampled with it.
#[derive(Clone, Copy, Debug)]
pub struct ValveUnits {
    pub unit: u8,
    pub flowmeter: Option<u8>,
}

#[derive(Debug, Args)]
pub struct RigArgs {
    #[command(flatten)]
    selection: Selection,
    /// Simulate the configured installation rather than reaching physical gateways.
    #[arg(long)]
    simulate: bool,
    /// Per-request timeout in milliseconds.
    #[arg(long, default_value_t = 1000)]
    io_timeout_ms: u64,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct Selection {
    /// Branch ID from the configuration. Its flowmeter is sampled alongside the valve, through
    /// its own gateway.
    #[arg(long)]
    branch: Option<String>,
    /// Valve ID from the configuration, sampled without a flowmeter.
    #[arg(long)]
    valve: Option<String>,
}

/// The buses and units picked on the command line; keeps the simulator alive.
struct Rig {
    buses: Buses,
    units: ValveUnits,
    _simulator: Option<Simulator>,
}

impl RigArgs {
    async fn open(&self, config: Option<&Path>) -> Result<Rig> {
        let timeout = Duration::from_millis(self.io_timeout_ms);
        let Selection { branch, valve } = &self.selection;
        let mut config = load_config(config)?;
        let simulator = if self.simulate {
            let simulator = Simulator::start(config.simulated_installation()?).await?;
            config.use_simulated_endpoints(simulator.addresses())?;
            Some(simulator)
        } else {
            None
        };
        let (valve, flowmeter) = match (branch, valve) {
            (Some(id), _) => {
                let branch = config.locate_branch(id)?;
                (branch.valve, branch.flowmeter)
            }
            (None, Some(id)) => (config.locate_valve(id)?, None),
            (None, None) => bail!("pass --branch or --valve"),
        };
        let valve_address = resolve(&valve.endpoint).await?;
        let meter_address = match &flowmeter {
            Some(meter) => resolve(&meter.endpoint).await?,
            None => valve_address,
        };
        Ok(Rig {
            buses: Buses::new(valve_address, meter_address, timeout),
            units: ValveUnits {
                unit: valve.unit,
                flowmeter: flowmeter.map(|meter| meter.unit),
            },
            _simulator: simulator,
        })
    }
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

/// Times a valve reading and adds the flow, read straight after it.
async fn sample(
    buses: &mut Buses,
    units: ValveUnits,
    started: Instant,
    valve: a20::Status,
) -> Result<Sample> {
    let elapsed_s = started.elapsed().as_secs_f64();
    let flow_lpm = match units.flowmeter {
        Some(unit) => Some(buses.meter().read_flow_lpm(unit).await?),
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

/// Re-sends a target that the valve lost when its controller restarted (see `docs/a20/`), as
/// often as it loses it: a re-sent opening can restart the controller again.
#[derive(Default)]
struct Resends(u32);

impl Resends {
    async fn resend(&mut self, bus: &mut Bus, unit: u8, target: u16) -> Result<()> {
        self.0 += 1;
        tracing::warn!(
            unit,
            target,
            resends = self.0,
            "valve lost its target; re-sending it"
        );
        bus.set_valve_target(unit, target).await
    }
}

/// Reads of one device that went unanswered in a row.
#[derive(Default)]
struct Unanswered(u8);

impl Unanswered {
    /// Passes a reply on, or turns a missing one into `None` until more than
    /// [`UNANSWERED_READS`] go unanswered in a row.
    fn tolerate<T>(&mut self, read: Result<T>) -> Result<Option<T>> {
        match read {
            Ok(reply) => {
                self.0 = 0;
                Ok(Some(reply))
            }
            Err(error) if error.is::<NoReply>() && self.0 < UNANSWERED_READS => {
                self.0 += 1;
                tracing::warn!(
                    error = format_args!("{error:#}"),
                    in_a_row = self.0,
                    "read went unanswered; reading again"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug)]
pub struct MoveReport {
    pub samples: Vec<Sample>,
    /// When the feedback entered the tolerance band for good.
    pub reached_after_s: f64,
    pub settled_after_s: f64,
    /// Times the valve lost the target and it was re-sent.
    pub resends: u32,
}

/// Writes `target`, then samples until the feedback stays within tolerance for `stable_for`.
/// Re-sends the target whenever the valve loses it, which restarts both the settling and the
/// timeout, and reads again after a valve read goes unanswered.
pub async fn move_valve(
    buses: &mut Buses,
    units: ValveUnits,
    target: u16,
    options: MoveOptions,
    mut on_sample: impl FnMut(&Sample) -> Result<()>,
) -> Result<MoveReport> {
    let started = Instant::now();
    buses.valve.set_valve_target(units.unit, target).await?;
    let mut sent = started;
    let mut ticker = ticker(options.interval);
    let mut samples = Vec::new();
    let mut settlement = Settlement::default();
    let mut resends = Resends::default();
    let mut unanswered = Unanswered::default();
    loop {
        ticker.tick().await;
        let Some(valve) = unanswered.tolerate(buses.valve.read_valve(units.unit).await)? else {
            continue;
        };
        let sample = sample(buses, units, started, valve).await?;
        on_sample(&sample)?;
        samples.push(sample);
        if valve.error != 0 {
            bail!(
                "valve {} reports error status {} at feedback {}",
                units.unit,
                valve.error,
                Feedback(valve.feedback)
            );
        }
        if valve.target == a20::UNSET_TARGET {
            settlement = Settlement::default();
            sent = Instant::now();
            resends.resend(&mut buses.valve, units.unit, target).await?;
        } else if let Some(since) =
            settlement.observe(target, valve.feedback, sample.elapsed_s, options)
        {
            return Ok(MoveReport {
                samples,
                reached_after_s: since,
                settled_after_s: sample.elapsed_s,
                resends: resends.0,
            });
        }
        if sent.elapsed() >= options.timeout {
            bail!(
                "valve {} did not settle at {} within {:.1} s of the target being sent; last \
                 feedback {}",
                units.unit,
                Position(target),
                options.timeout.as_secs_f64(),
                Feedback(valve.feedback)
            );
        }
    }
}

/// Samples without writing, `samples` times or forever.
pub async fn watch(
    buses: &mut Buses,
    units: ValveUnits,
    interval: Duration,
    samples: Option<usize>,
    mut on_sample: impl FnMut(&Sample) -> Result<()>,
) -> Result<()> {
    let started = Instant::now();
    let mut ticker = ticker(interval);
    for _ in 0..samples.unwrap_or(usize::MAX) {
        ticker.tick().await;
        let valve = buses.valve.read_valve(units.unit).await?;
        on_sample(&sample(buses, units, started, valve).await?)?;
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

pub fn describe_temperature_probe(unit: u8, probe: &sbwr::Snapshot) -> String {
    let mut out = format!("SBWR temperature probe, unit {unit}\n");
    for (address, &value) in probe.registers.iter().enumerate() {
        let (name, value) = match address {
            sbwr::reg::ADDRESS => ("address", address_note(probe.address, unit)),
            sbwr::reg::BAUD => (
                "baud rate",
                format!("{value} ({})", probe.baud.bits_per_second()),
            ),
            sbwr::reg::DECIMALS => ("decimals", value.to_string()),
            sbwr::reg::TEMPERATURE => ("temperature", format!("{:.1} °C", probe.temperature_c)),
            _ => ("unknown", value.to_string()),
        };
        line(&mut out, address as u16, name, value);
    }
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

pub async fn run(command: Command, config: Option<&Path>) -> Result<()> {
    match command {
        Command::Probe {
            connection,
            valve,
            flowmeter,
            temperature,
        } => probe(&connection, config, &valve, &flowmeter, &temperature).await,
        Command::Read {
            connection,
            unit,
            address,
            count,
            input,
        } => {
            let mut session = connection.open(config).await?;
            let values: Vec<u16> = if input {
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
            let mut session = connection.open(config).await?;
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
            rig,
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
            let mut rig = rig.open(config).await?;
            let report = move_valve(&mut rig.buses, rig.units, target, options, |sample| {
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
            rig,
            recording,
            samples,
        }) => {
            let mut recorder = Recorder::create(recording.csv.as_deref())?;
            let mut rig = rig.open(config).await?;
            watch(
                &mut rig.buses,
                rig.units,
                recording.interval(),
                samples,
                |sample| recorder.record(sample),
            )
            .await
        }
        Command::Calibrate(args) => calibrate::run(args, config).await,
        Command::Mix(args) => mix::run(args, config).await,
        Command::Gateway(command) => gateway::run(command).await,
    }
}

async fn probe(
    connection: &Connection,
    config: Option<&Path>,
    valves: &[u8],
    flowmeters: &[u8],
    temperature_probes: &[u8],
) -> Result<()> {
    if valves.is_empty() && flowmeters.is_empty() && temperature_probes.is_empty() {
        bail!("pass at least one --valve, --flowmeter or --temperature unit ID");
    }
    let mut session = connection.open(config).await?;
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
    for &unit in temperature_probes {
        let range = sbwr::REGISTERS;
        let described = async {
            let registers: Vec<u16> = bus.read_holding(unit, range.address, range.count).await?;
            let probe = sbwr::Snapshot::decode(&registers)
                .with_context(|| format!("decode the registers of SBWR unit {unit}"))?;
            anyhow::Ok(describe_temperature_probe(unit, &probe))
        };
        match described.await {
            Ok(text) => print!("{text}"),
            Err(error) => {
                failures += 1;
                eprintln!("SBWR temperature probe, unit {unit}: {error:#}");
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
    use plestev_devices::curve::ValveFlowModel;
    use plestev_sim::{
        Branch as SimBranch, Gateway, Installation, MeterConfig, Outlet, ValveConfig,
    };

    async fn simulated() -> (Simulator, Buses, ValveUnits) {
        let simulator = Simulator::start(Installation {
            gateways: vec![Gateway {
                id: "sim".to_owned(),
            }],
            valves: vec![ValveConfig {
                gateway: "sim".to_owned(),
                unit: 70,
                flow_model: ValveFlowModel::Linear,
            }],
            meters: vec![MeterConfig {
                gateway: "sim".to_owned(),
                unit: 50,
            }],
            branches: vec![SimBranch {
                id: "branch".to_owned(),
                valve_gateway: "sim".to_owned(),
                valve_unit: 70,
                meter_gateway: Some("sim".to_owned()),
                meter_unit: Some(50),
            }],
            outlets: vec![Outlet::Clean {
                branch: "branch".to_owned(),
            }],
            ..Installation::default()
        })
        .await
        .unwrap();
        let buses = Buses::shared(Bus::new(
            simulator.address("sim").unwrap(),
            Duration::from_millis(400),
        ));
        let units = ValveUnits {
            unit: 70,
            flowmeter: Some(50),
        };
        (simulator, buses, units)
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
        let (_simulator, mut buses, units) = simulated().await;
        let mut seen = 0;
        let report = move_valve(&mut buses, units, 1000, options(), |_| {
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
        // The meter's reading is still creeping up to the 1 L/min the valve now passes.
        assert!(
            last.flow_lpm.is_some_and(|flow| flow > 0.0 && flow < 1.0),
            "{last:?}"
        );
    }

    #[tokio::test]
    async fn move_stops_when_the_valve_reports_a_stall() {
        let (_simulator, mut buses, units) = simulated().await;
        buses
            .valve
            .write_registers(units.unit, a20::ERROR_STATUS, &[1])
            .await
            .unwrap();
        let error = move_valve(&mut buses, units, 5000, options(), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("error status 1"), "{error:#}");
    }

    #[tokio::test]
    async fn move_re_sends_a_lost_target_and_ignores_reads_during_the_restart() {
        let (simulator, mut buses, units) = simulated().await;
        move_valve(&mut buses, units, 1000, options(), |_| Ok(()))
            .await
            .unwrap();
        simulator
            .restart_valve_on_reversals("sim", units.unit, 1)
            .unwrap();
        let report = move_valve(&mut buses, units, 0, options(), |_| Ok(()))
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
    async fn move_never_gives_up_on_restarts_and_times_out_from_the_last_send() {
        let (simulator, mut buses, units) = simulated().await;
        // More restarts in a row than the bench valve ever showed, and a read lost to them.
        simulator
            .restart_valve_on_reversals("sim", units.unit, 8)
            .unwrap();
        simulator
            .leave_valve_reads_unanswered("sim", units.unit, UNANSWERED_READS)
            .unwrap();
        let options = MoveOptions {
            timeout: Duration::from_secs(3),
            ..options()
        };
        let report = move_valve(&mut buses, units, 1000, options, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(report.resends, 8);
        assert!(
            report.settled_after_s > options.timeout.as_secs_f64(),
            "{report:?}"
        );
        let last = report.samples.last().unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (1000, 1000));
    }

    #[tokio::test]
    async fn move_stops_when_the_valve_stops_answering() {
        let (simulator, mut buses, units) = simulated().await;
        simulator
            .leave_valve_reads_unanswered("sim", units.unit, UNANSWERED_READS + 1)
            .unwrap();
        let error = move_valve(&mut buses, units, 1000, options(), |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<NoReply>().map(|missing| missing.unit),
            Some(units.unit)
        );
    }

    #[tokio::test]
    async fn watch_samples_without_writing() {
        let (_simulator, mut buses, units) = simulated().await;
        let mut samples = Vec::new();
        watch(
            &mut buses,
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

    #[tokio::test]
    async fn the_flowmeter_is_read_through_its_own_gateway() {
        let (valve_side, _, units) = simulated().await;
        let (meter_side, mut meter_bus, _) = simulated().await;
        meter_bus
            .valve
            .set_valve_target(units.unit, 10_000)
            .await
            .unwrap();
        let flowing = time::timeout(Duration::from_secs(10), async {
            while meter_bus
                .meter()
                .read_flow_lpm(units.flowmeter.unwrap())
                .await
                .unwrap()
                == 0.0
            {
                time::sleep(Duration::from_millis(20)).await;
            }
        });
        flowing.await.unwrap();
        let mut buses = Buses::new(
            valve_side.address("sim").unwrap(),
            meter_side.address("sim").unwrap(),
            Duration::from_millis(400),
        );
        let mut samples = Vec::new();
        watch(
            &mut buses,
            units,
            Duration::from_millis(20),
            Some(1),
            |sample| {
                samples.push(*sample);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(samples[0].valve.target, a20::UNSET_TARGET);
        assert!(samples[0].flow_lpm.is_some_and(|flow| flow > 0.0));
    }

    #[tokio::test]
    #[ignore = "reads bench hardware selected by PLESTEV_HIL_CONFIG"]
    async fn hardware_branch_reads() -> Result<()> {
        use anyhow::ensure;

        let path = std::env::var_os("PLESTEV_HIL_CONFIG")
            .map(PathBuf::from)
            .context("set PLESTEV_HIL_CONFIG to the bench configuration file")?;
        let config = ServiceConfig::load(&path)?;
        ensure!(
            !config.branches.is_empty(),
            "{} declares no physical branches",
            path.display()
        );
        for branch in &config.branches {
            let id = &branch.id;
            let branch = config.locate_branch(id)?;
            let valve_unit = branch.valve.unit;
            let meter = branch
                .flowmeter
                .context("hardware branch read test requires a configured flowmeter")?;
            let meter_unit = meter.unit;
            let valve_address = resolve(&branch.valve.endpoint).await?;
            let meter_address = resolve(&meter.endpoint).await?;
            let mut buses = Buses::new(valve_address, meter_address, Duration::from_millis(1500));
            let valve = buses
                .valve
                .read_valve(valve_unit)
                .await
                .with_context(|| format!("{id}: read valve {valve_unit} at {valve_address}"))?;
            ensure!(
                valve.address == u16::from(valve_unit),
                "{id}: valve {valve_unit} at {valve_address} reports address {}",
                valve.address
            );
            let meter = buses
                .meter()
                .read_flowmeter(meter_unit)
                .await
                .with_context(|| format!("{id}: read flowmeter {meter_unit} at {meter_address}"))?;
            ensure!(
                meter.address == u16::from(meter_unit),
                "{id}: flowmeter {meter_unit} at {meter_address} reports address {}",
                meter.address
            );
            println!(
                "{id}: read valve {valve_unit} at {valve_address} and flowmeter {meter_unit} at {meter_address}"
            );
        }
        Ok(())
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
    fn temperature_probe_names_its_known_registers_and_keeps_the_rest_raw() {
        // Read from the bench probe, unit 30.
        let registers = [
            30, 3, 0, 1, 265, 0, 1000, 1103, 0, 5431, 4923, 6816, 0, 0, 0, 0,
        ];
        let probe = sbwr::Snapshot::decode(&registers).unwrap();
        let text = describe_temperature_probe(30, &probe);
        assert!(text.contains("0x0000  address            30\n"), "{text}");
        assert!(
            text.contains("0x0001  baud rate          3 (9600)\n"),
            "{text}"
        );
        assert!(
            text.contains("0x0004  temperature        26.5 °C\n"),
            "{text}"
        );
        assert!(text.contains("0x0009  unknown            5431\n"), "{text}");
        assert_eq!(text.lines().count(), 17);
    }

    #[test]
    fn register_dumps_and_arguments_handle_the_edges_of_the_address_space() {
        assert_eq!(format_registers(0xffff, &[71]), "0xffff     71  0x0047\n");
        assert_eq!(parse_u16("0x11"), Ok(0x11));
        assert_eq!(parse_u16("17"), Ok(17));
        assert!(parse_u16("0x10000").is_err());
    }
}
