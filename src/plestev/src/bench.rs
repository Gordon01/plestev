//! Bench tools for the Modbus devices behind any endpoint, real or simulated: decoded probes,
//! raw register access, valve moves sampled alongside a flowmeter, and serial gateway set-up.

use std::{
    fmt::{self, Write as _},
    net::SocketAddr,
    num::ParseIntError,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use plestev_devices::{
    a20,
    k24::{self, reg},
    sbwr,
};
use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use crate::{
    config::{DEFAULT_CONFIG, ServiceConfig},
    device_io::{BranchHandle, DeviceHandle},
    gateway,
    installation::{Installation, Mode},
    modbus::{Bus, Resends, Unanswered},
};

mod calibrate;
mod mix;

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
    /// Move an A20-485 valve.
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
        /// Sampling interval in milliseconds.
        #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u64).range(100..))]
        interval_ms: u64,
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

impl Connection {
    async fn open(&self, config_path: Option<&Path>) -> Result<(Installation, usize)> {
        let io_timeout = Duration::from_millis(self.io_timeout_ms);
        let mode = if self.simulate {
            Mode::Simulate
        } else {
            Mode::Live
        };
        let installation =
            Installation::open_with_timeout(load_config(config_path)?, mode, io_timeout).await?;
        let endpoint = installation.gateway_endpoint(&self.gateway)?;
        if self.simulate {
            eprintln!("simulated gateway {} on {endpoint}", self.gateway);
        }
        let bus = installation.bus_index(&endpoint)?;
        Ok((installation, bus))
    }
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
        let valve_bus = Bus::new(valve, timeout);
        let meter_bus = (meter != valve).then(|| Bus::new(meter, timeout));
        Self::from_parts(valve_bus, meter_bus)
    }

    pub(crate) fn from_parts(valve: Bus, meter: Option<Bus>) -> Self {
        Self { valve, meter }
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

    /// Drops every connection, so that the next request on each bus reconnects.
    fn reconnect(&mut self) {
        for bus in [Some(&mut self.valve), self.meter.as_mut()]
            .into_iter()
            .flatten()
        {
            bus.disconnect();
        }
    }
}

/// The valve to drive or watch, and the flowmeter sampled with it.
#[derive(Clone, Copy)]
struct ValveDevices {
    valve: DeviceHandle,
    meter: Option<DeviceHandle>,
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

impl RigArgs {
    async fn open(&self, config: Option<&Path>) -> Result<(Installation, ValveDevices)> {
        let timeout = Duration::from_millis(self.io_timeout_ms);
        let Selection { branch, valve } = &self.selection;
        let mode = if self.simulate {
            Mode::Simulate
        } else {
            Mode::Live
        };
        let installation =
            Installation::open_with_timeout(load_config(config)?, mode, timeout).await?;
        let devices = match (branch, valve) {
            (Some(id), _) => {
                let branch = BranchHandle::new(&installation, id)?;
                ValveDevices {
                    valve: branch.valve(),
                    meter: branch.meter(),
                }
            }
            (None, Some(id)) => {
                let valve = installation.config().locate_valve(id)?;
                ValveDevices {
                    valve: DeviceHandle::new(&installation, &valve.endpoint, valve.unit)?,
                    meter: None,
                }
            }
            (None, None) => bail!("pass --branch or --valve"),
        };
        Ok((installation, devices))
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

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    /// When the valve reading arrived; the flow is read after it.
    pub elapsed_s: f64,
    pub valve: a20::Status,
    pub flow_lpm: Option<f64>,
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
    installation: &Installation,
    meter: Option<DeviceHandle>,
    started: Instant,
    valve: a20::Status,
) -> Result<Sample> {
    let elapsed_s = started.elapsed().as_secs_f64();
    let flow_lpm = match meter {
        Some(meter) => Some(meter.read_flow(installation).await?),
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

#[derive(Debug)]
struct MoveReport {
    /// When the feedback entered the tolerance band for good.
    pub reached_after_s: f64,
    pub settled_after_s: f64,
    /// Times the valve lost the target and it was re-sent.
    pub resends: u32,
}

/// Writes `target`, then samples until the feedback stays within tolerance for `stable_for`.
/// Re-sends the target whenever the valve loses it, which restarts both the settling and the
/// timeout, and reads again after a valve read goes unanswered.
async fn move_valve(
    installation: &Installation,
    devices: ValveDevices,
    target: u16,
    options: MoveOptions,
    mut on_sample: impl FnMut(Sample),
) -> Result<MoveReport> {
    let started = Instant::now();
    devices.valve.set_target(installation, target).await?;
    let mut sent = started;
    let mut ticker = ticker(options.interval);
    let mut settlement = Settlement::default();
    let mut resends = Resends::default();
    let mut unanswered = Unanswered::default();
    loop {
        ticker.tick().await;
        let Some(valve) = unanswered.tolerate(devices.valve.read_valve(installation).await)? else {
            continue;
        };
        let sample = sample(installation, devices.meter, started, valve).await?;
        on_sample(sample);
        if valve.error != 0 {
            bail!(
                "valve {} reports error status {} at feedback {}",
                devices.valve.unit(),
                valve.error,
                Feedback(valve.feedback)
            );
        }
        if valve.target == a20::UNSET_TARGET {
            settlement = Settlement::default();
            sent = Instant::now();
            devices
                .valve
                .resend(installation, target, &mut resends)
                .await?;
        } else if let Some(since) =
            settlement.observe(target, valve.feedback, sample.elapsed_s, options)
        {
            return Ok(MoveReport {
                reached_after_s: since,
                settled_after_s: sample.elapsed_s,
                resends: resends.count(),
            });
        }
        if sent.elapsed() >= options.timeout {
            bail!(
                "valve {} did not settle at {} within {:.1} s of the target being sent; last \
                 feedback {}",
                devices.valve.unit(),
                Position(target),
                options.timeout.as_secs_f64(),
                Feedback(valve.feedback)
            );
        }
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
            let (installation, bus) = connection.open(config).await?;
            let mut bus = installation.bus(bus).await?;
            let values: Vec<u16> = if input {
                bus.read_input(unit, address, count).await?
            } else {
                bus.read_holding(unit, address, count).await?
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
            let (installation, bus) = connection.open(config).await?;
            let mut bus = installation.bus(bus).await?;
            match values.as_slice() {
                [value] if !multiple => bus.write_register(unit, address, *value).await?,
                values => bus.write_registers(unit, address, values).await?,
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
            interval_ms,
            timeout,
            tolerance,
            stable_for,
        }) => {
            let target = target.register()?;
            let options = MoveOptions {
                interval: Duration::from_millis(interval_ms),
                timeout: seconds(timeout, "--timeout")?,
                tolerance: a20::encode_percent(tolerance)
                    .context("--tolerance must be within 0-100 %")?,
                stable_for: seconds(stable_for, "--stable-for")?,
            };
            let (installation, devices) = rig.open(config).await?;
            let report = move_valve(&installation, devices, target, options, |sample| {
                println!("{sample}");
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
    let (installation, bus) = connection.open(config).await?;
    let mut bus = installation.bus(bus).await?;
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
    use crate::modbus::{NoReply, UNANSWERED_READS};
    use std::path::PathBuf;

    async fn simulated() -> (Installation, ValveDevices) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let mut config = ServiceConfig::load(&path).unwrap();
        config.valves[0].flow_model = plestev_devices::curve::ValveFlowModel::Linear;
        let installation =
            Installation::open_with_timeout(config, Mode::Simulate, Duration::from_millis(400))
                .await
                .unwrap();
        let branch = BranchHandle::new(&installation, "shower-hot").unwrap();
        (
            installation,
            ValveDevices {
                valve: branch.valve(),
                meter: branch.meter(),
            },
        )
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
    async fn move_samples_feedback_and_flow_from_the_configured_gateways() {
        let (installation, devices) = simulated().await;
        let mut samples = Vec::new();
        let report = move_valve(&installation, devices, 1000, options(), |sample| {
            samples.push(sample)
        })
        .await
        .unwrap();
        // A 0.3 s pause before the first move, then about 1.4 s to cover 9 % while speeding up.
        assert!((1.5..2.5).contains(&report.reached_after_s), "{report:?}");
        assert!(samples[0].valve.feedback < 900);
        let last = samples.last().unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (1000, 1000));
        // The meter's reading is still creeping up to the 1 L/min the valve now passes.
        assert!(
            last.flow_lpm.is_some_and(|flow| flow > 0.0 && flow < 1.0),
            "{last:?}"
        );
    }

    #[tokio::test]
    async fn move_stops_when_the_valve_reports_a_stall() {
        let (installation, devices) = simulated().await;
        let endpoint = installation.gateway_endpoint("waveshare").unwrap();
        installation
            .bus(installation.bus_index(&endpoint).unwrap())
            .await
            .unwrap()
            .write_registers(devices.valve.unit(), a20::ERROR_STATUS, &[1])
            .await
            .unwrap();
        let error = move_valve(&installation, devices, 5000, options(), |_| ())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("error status 1"), "{error:#}");
    }

    #[tokio::test]
    async fn move_re_sends_a_lost_target_and_ignores_reads_during_the_restart() {
        let (installation, devices) = simulated().await;
        move_valve(&installation, devices, 1000, options(), |_| ())
            .await
            .unwrap();
        installation
            .simulator()
            .unwrap()
            .restart_valve_on_reversals("waveshare", devices.valve.unit(), 1)
            .unwrap();
        let mut samples = Vec::new();
        let report = move_valve(&installation, devices, 0, options(), |sample| {
            samples.push(sample)
        })
        .await
        .unwrap();
        assert_eq!(report.resends, 1);
        let lost = |sample: &&Sample| sample.valve.target == a20::UNSET_TARGET;
        assert!(samples.iter().filter(lost).any(|s| s.valve.feedback == 0));
        // Two reversal pauses and 1.4 s of travel, counted from the first write.
        assert!(report.reached_after_s > 1.8, "{report:?}");
        let last = samples.last().unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (0, 0));
    }

    #[tokio::test]
    async fn move_never_gives_up_on_restarts_and_times_out_from_the_last_send() {
        let (installation, devices) = simulated().await;
        let simulator = installation.simulator().unwrap();
        // More restarts in a row than the bench valve ever showed, and a read lost to them.
        simulator
            .restart_valve_on_reversals("waveshare", devices.valve.unit(), 8)
            .unwrap();
        simulator
            .leave_valve_reads_unanswered("waveshare", devices.valve.unit(), UNANSWERED_READS)
            .unwrap();
        let options = MoveOptions {
            timeout: Duration::from_secs(3),
            ..options()
        };
        let mut last = None;
        let report = move_valve(&installation, devices, 1000, options, |sample| {
            last = Some(sample)
        })
        .await
        .unwrap();
        assert_eq!(report.resends, 8);
        assert!(
            report.settled_after_s > options.timeout.as_secs_f64(),
            "{report:?}"
        );
        let last = last.unwrap();
        assert_eq!((last.valve.target, last.valve.feedback), (1000, 1000));
    }

    #[tokio::test]
    async fn move_stops_when_the_valve_stops_answering() {
        let (installation, devices) = simulated().await;
        installation
            .simulator()
            .unwrap()
            .leave_valve_reads_unanswered("waveshare", devices.valve.unit(), UNANSWERED_READS + 1)
            .unwrap();
        let error = move_valve(&installation, devices, 1000, options(), |_| ())
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<NoReply>().map(|missing| missing.unit),
            Some(devices.valve.unit())
        );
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
        let installation =
            Installation::open_with_timeout(config, Mode::Live, Duration::from_millis(1500))
                .await?;
        for branch in &installation.config().branches {
            let id = &branch.id;
            let branch = BranchHandle::new(&installation, id)?;
            let valve_unit = branch.valve().unit();
            let meter = branch
                .meter()
                .context("hardware branch read test requires a configured flowmeter")?;
            let meter_unit = meter.unit();
            let valve = branch
                .valve()
                .read_valve(&installation)
                .await
                .with_context(|| format!("{id}: read valve {valve_unit}"))?;
            ensure!(
                valve.address == u16::from(valve_unit),
                "{id}: valve {valve_unit} reports address {}",
                valve.address
            );
            let (meter, _) = meter
                .read_meter(&installation)
                .await
                .with_context(|| format!("{id}: read flowmeter {meter_unit}"))?;
            ensure!(
                meter.address == u16::from(meter_unit),
                "{id}: flowmeter {meter_unit} reports address {}",
                meter.address
            );
            println!("{id}: read valve {valve_unit} and flowmeter {meter_unit}");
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
