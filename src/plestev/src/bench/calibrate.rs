//! Attended calibration of one valve and the meter downstream of it.

mod curve;
#[cfg(test)]
mod tests;

use std::{
    fs::File,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use plestev_devices::{a20, k24};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::{self, Instant};

use super::{Bus, Connection, MoveOptions, Resends, Settlement, Unanswered, ticker};
use curve::{Calibration, Point};

const STEP: u8 = 5;
const SAMPLES: usize = 5;
const MIN_FLOW_LPM: f64 = 0.1;
const IO_TIMEOUT: Duration = Duration::from_secs(1);
/// `timeout` bounds each step from the last time its target was sent.
const MOTION: MoveOptions = MoveOptions {
    interval: Duration::from_millis(250),
    timeout: Duration::from_secs(20),
    tolerance: 100,
    stable_for: Duration::from_millis(500),
};
/// Bounds the whole emergency close, which re-sends a lost target as often as a step does.
const CLOSE_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, clap::Parser)]
pub struct Args {
    /// Run on the loopback simulator (cold pair: --valve 129 --flowmeter 3).
    #[arg(long, conflicts_with = "live", required_unless_present = "live")]
    simulate: bool,
    /// Authorize motion. Confirm the pair, meter response and an attended independent shutoff.
    #[arg(long, requires_all = ["endpoint", "max_percent", "prove_by_percent", "max_flow_lpm", "max_seconds"])]
    live: bool,
    /// Explicit Modbus HOST[:PORT] for live runs. PLESTEV_ENDPOINT is not used.
    #[arg(long, requires = "live")]
    endpoint: Option<String>,
    /// A20-485 unit ID.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=254))]
    valve: u8,
    /// K24 unit ID on the same branch.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=254))]
    flowmeter: u8,
    /// Maximum live target in percent, a multiple of 5.
    #[arg(long, requires = "live")]
    max_percent: Option<u8>,
    /// Require measurable flow by this live opening in percent, a multiple of 5.
    #[arg(long, requires = "live")]
    prove_by_percent: Option<u8>,
    /// Abort at this indicated flow in L/min (above 0.1, at most 50).
    #[arg(long, requires = "live")]
    max_flow_lpm: Option<f64>,
    /// Live run deadline in seconds, excluding emergency closure.
    #[arg(long, requires = "live")]
    max_seconds: Option<u32>,
    /// New file for raw samples, retained on failure.
    #[arg(long)]
    csv: PathBuf,
    /// TOML calibration, published only on success.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Settings {
    simulated: bool,
    valve: u8,
    flowmeter: u8,
    max_percent: u8,
    prove_by_percent: u8,
    max_flow_lpm: f64,
    max_seconds: u32,
}

impl Settings {
    fn validate(self) -> Result<()> {
        ensure!(
            (1..=254).contains(&self.valve)
                && (1..=254).contains(&self.flowmeter)
                && self.valve != self.flowmeter,
            "expected distinct valve and meter IDs in 1..=254"
        );
        ensure!(
            (STEP..=100).contains(&self.max_percent)
                && self.max_percent.is_multiple_of(STEP)
                && (STEP..=self.max_percent).contains(&self.prove_by_percent)
                && self.prove_by_percent.is_multiple_of(STEP),
            "expected multiples of {STEP} with {STEP} <= prove-by-percent <= max-percent <= 100"
        );
        ensure!(
            self.max_flow_lpm > MIN_FLOW_LPM && self.max_flow_lpm <= 50.0 && self.max_seconds > 0,
            "expected 0.1 < max-flow-lpm <= 50 and max-seconds > 0"
        );
        Ok(())
    }
}

impl Args {
    fn settings(&self) -> Result<Settings> {
        let (max_percent, prove_by_percent, max_flow_lpm, max_seconds) = if self.simulate {
            (100, STEP, 50.0, 300)
        } else {
            ensure!(
                self.live && self.endpoint.is_some(),
                "explicit live authorization and endpoint required"
            );
            (
                self.max_percent.context("missing maximum opening")?,
                self.prove_by_percent
                    .context("missing flow proof position")?,
                self.max_flow_lpm.context("missing flow limit")?,
                self.max_seconds.context("missing run deadline")?,
            )
        };
        let settings = Settings {
            simulated: self.simulate,
            valve: self.valve,
            flowmeter: self.flowmeter,
            max_percent,
            prove_by_percent,
            max_flow_lpm,
            max_seconds,
        };
        settings.validate()?;
        Ok(settings)
    }
}

fn destination(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().context("expected a file name")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = parent
        .canonicalize()
        .with_context(|| format!("resolve {}", parent.display()))?
        .join(name);
    ensure!(!path.try_exists()?, "{} already exists", path.display());
    Ok(path)
}

pub(super) async fn run(args: Args) -> Result<()> {
    let settings = args.settings()?;
    let csv = destination(&args.csv)?;
    let output = destination(&args.output)?;
    let temporary = destination(&output.with_added_extension("tmp"))?;
    ensure!(
        csv != output && csv != temporary,
        "CSV, TOML and temporary TOML paths must differ"
    );
    let connection = Connection {
        simulate: settings.simulated,
        endpoint: args.endpoint,
        io_timeout_ms: IO_TIMEOUT.as_millis() as u64,
    };
    let mut session = connection.open().await?;
    let mut file = File::create_new(&csv).with_context(|| format!("create {}", csv.display()))?;
    let points = acquire(
        &mut session.bus,
        settings,
        &mut file,
        tokio::signal::ctrl_c(),
    )
    .await?;
    let calibration = Calibration::fit(settings, &points)?;
    calibration.publish(&temporary, &output)?;
    println!(
        "Verified stopped. Saved {} and {}",
        csv.display(),
        output.display()
    );
    Ok(())
}

#[derive(Debug, Error)]
enum Stop {
    #[error("interrupted")]
    Interrupted,
    #[error("calibration deadline reached")]
    Deadline,
    #[error("valve error status {0}")]
    Valve(u16),
    #[error("expected a stationary closed valve and stopped flow before calibration")]
    NotClosed,
    #[error("K24 clock is stale or reversed")]
    Stale,
    #[error("K24 total decreased, or rose before the valve was opened")]
    Meter,
    #[error("flow limit reached at {0} L/min")]
    FlowLimit(f64),
    #[error("no measurable flow at {0}%")]
    NoFlow(u8),
    #[error("no stable readings at {0}% before the step deadline")]
    Unsettled(u8),
    #[error("CLOSURE UNVERIFIED: isolate the supply manually NOW; close failed: {0:#}")]
    Unverified(anyhow::Error),
}

struct Sweep<'a> {
    bus: &'a mut Bus,
    settings: Settings,
    csv: &'a mut dyn Write,
    started: Instant,
    armed: bool,
    previous: Option<k24::Snapshot>,
    last_tick: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Opening,
    Turn,
    Closing,
    Recovery,
}

async fn acquire(
    bus: &mut Bus,
    settings: Settings,
    csv: &mut dyn Write,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Vec<Point>> {
    writeln!(
        csv,
        "simulated,valve,flowmeter,valve_s,flow_s,direction,phase,target_percent,target,feedback,error,flow_lpm,total_liters,meter_timestamp"
    )?;
    csv.flush()?;
    let mut sweep = Sweep {
        bus,
        settings,
        csv,
        started: Instant::now(),
        armed: false,
        previous: None,
        last_tick: Instant::now(),
    };
    let result = tokio::select! {
        biased;
        signal = interrupt => match signal {
            Ok(()) => Err(Stop::Interrupted.into()),
            Err(error) => Err(anyhow::Error::new(error).context("listen for Ctrl+C")),
        },
        _ = time::sleep(Duration::from_secs(settings.max_seconds.into())) => Err(Stop::Deadline.into()),
        result = sweep.collect() => result,
    };
    if sweep.armed && result.is_err() {
        // Cancellation may have left a request half-read. Never depend on its connection,
        // the original deadline or a functioning CSV writer to send the emergency close.
        *sweep.bus = Bus::new(sweep.bus.endpoint(), IO_TIMEOUT);
        sweep.previous = None;
        let close = time::timeout(CLOSE_LIMIT, sweep.step(0, Direction::Recovery))
            .await
            .unwrap_or_else(|_| Err(anyhow!("not verified within {CLOSE_LIMIT:?}")));
        if let Err(close) = close {
            return result.context(Stop::Unverified(close));
        }
        return result.context("calibration aborted; verified stopped");
    }
    result
}

impl Sweep<'_> {
    async fn collect(&mut self) -> Result<Vec<Point>> {
        let mut points = vec![self.step(0, Direction::Opening).await?];
        let cap = self.settings.max_percent;
        // A failed write can still have reached the valve.
        self.armed = true;
        for percent in (STEP..=cap).step_by(STEP.into()) {
            let direction = if percent == cap {
                Direction::Turn
            } else {
                Direction::Opening
            };
            let point = self.step(percent, direction).await?;
            ensure!(
                percent < self.settings.prove_by_percent || point.mean_lpm >= MIN_FLOW_LPM,
                Stop::NoFlow(percent)
            );
            points.push(point);
        }
        for percent in (0..cap).step_by(STEP.into()).rev() {
            points.push(self.step(percent, Direction::Closing).await?);
        }
        Ok(points)
    }

    /// Sends the target if armed, re-sending it whenever the valve loses it, and samples until
    /// the readings settle. The deadline counts from the last time the target was sent.
    async fn step(&mut self, percent: u8, direction: Direction) -> Result<Point> {
        let target = u16::from(percent) * (a20::FULL_SCALE / 100);
        let mut deadline = Instant::now() + MOTION.timeout;
        if self.armed {
            self.bus
                .set_valve_target(self.settings.valve, target)
                .await?;
        }
        let mut ticks = ticker(MOTION.interval);
        let mut settlement = Settlement::default();
        let mut resends = Resends::default();
        let mut unanswered = Unanswered::default();
        let mut window = Vec::with_capacity(SAMPLES);
        loop {
            ticks.tick().await;
            ensure!(Instant::now() < deadline, Stop::Unsettled(percent));
            let read = self.bus.read_valve(self.settings.valve).await;
            // Before arming nothing was sent, so a missing reply cannot be a restart.
            let valve = if self.armed {
                unanswered.tolerate(read)?
            } else {
                Some(read?)
            };
            let valve_s = self.started.elapsed().as_secs_f64();
            let meter = self.bus.read_flowmeter(self.settings.flowmeter).await?;
            let flow_s = self.started.elapsed().as_secs_f64();
            let restarted = self.armed && valve.is_some_and(|v| v.target == a20::UNSET_TARGET);
            let settled = !restarted
                && valve.is_some_and(|v| {
                    settlement
                        .observe(target, v.feedback, valve_s, MOTION)
                        .is_some()
                });
            let phase = if valve.is_none() {
                "unanswered"
            } else if !self.armed {
                "preflight"
            } else if restarted {
                "restart"
            } else if percent == 0 {
                "closure"
            } else if settled {
                "settled"
            } else {
                "travel"
            };
            let label = match direction {
                Direction::Opening => Some("opening"),
                Direction::Turn => Some("turn"),
                Direction::Closing => Some("closing"),
                Direction::Recovery => None,
            };
            if let Some(label) = label {
                let (valve_s, status) = match valve {
                    Some(v) => (
                        valve_s.to_string(),
                        format!("{},{},{}", v.target, v.feedback, v.error),
                    ),
                    None => (String::new(), ",,".to_owned()),
                };
                writeln!(
                    self.csv,
                    "{},{},{},{valve_s},{flow_s},{label},{phase},{percent},{status},{},{},{}",
                    self.settings.simulated,
                    self.settings.valve,
                    self.settings.flowmeter,
                    meter.flow_lpm,
                    meter.total_liters,
                    meter.timestamp
                )?;
                self.csv.flush()?;
            }
            self.check(valve, meter, target)?;
            if direction != Direction::Recovery {
                ensure!(
                    meter.flow_lpm < self.settings.max_flow_lpm,
                    Stop::FlowLimit(meter.flow_lpm)
                );
            }
            if restarted {
                settlement = Settlement::default();
                deadline = Instant::now() + MOTION.timeout;
                resends
                    .resend(self.bus, self.settings.valve, target)
                    .await?;
            }
            let Some(valve) = valve.filter(|_| settled) else {
                window.clear();
                continue;
            };
            if percent == 0 && meter.flow_lpm != 0.0 {
                window.clear();
                continue;
            }
            if window.len() == SAMPLES {
                window.remove(0);
            }
            window.push((valve.feedback, meter));
            if window.len() == SAMPLES && stable(&window) {
                let mean = |sum: f64| sum / SAMPLES as f64;
                let point = Point {
                    target_percent: percent,
                    feedback_percent: mean(
                        window.iter().map(|(v, _)| a20::feedback_percent(*v)).sum(),
                    ),
                    mean_lpm: mean(window.iter().map(|(_, m)| m.flow_lpm).sum()),
                };
                tracing::info!(
                    target_percent = percent,
                    feedback_percent = point.feedback_percent,
                    flow_lpm = point.mean_lpm,
                    "settled"
                );
                return Ok(point);
            }
        }
    }

    /// Checks a pair of readings; `valve` is `None` when the valve left its read unanswered.
    fn check(
        &mut self,
        valve: Option<a20::Status>,
        meter: k24::Snapshot,
        target: u16,
    ) -> Result<()> {
        ensure!(
            valve.is_none_or(|v| v.address == u16::from(self.settings.valve))
                && meter.address == u16::from(self.settings.flowmeter),
            "unit IDs do not match the requested pair"
        );
        if let Some(valve) = valve {
            ensure!(valve.error == 0, Stop::Valve(valve.error));
            if !self.armed {
                ensure!(
                    matches!(valve.target, 0 | a20::UNSET_TARGET)
                        && valve.feedback.unsigned_abs() <= MOTION.tolerance
                        && meter.flow_lpm == 0.0,
                    Stop::NotClosed
                );
            } else {
                ensure!(
                    valve.target == target || valve.target == a20::UNSET_TARGET,
                    "valve target changed unexpectedly to {}",
                    valve.target
                );
            }
        }
        ensure!(
            meter.unit == k24::UNIT_LITERS,
            "expected K24 litre unit, got {}",
            meter.unit
        );
        if let Some(previous) = self.previous {
            ensure!(
                meter.total_liters >= previous.total_liters
                    && (self.armed || meter.total_liters == previous.total_liters),
                Stop::Meter
            );
            ensure!(meter.timestamp >= previous.timestamp, Stop::Stale);
            if meter.timestamp == previous.timestamp {
                ensure!(
                    self.last_tick.elapsed() < Duration::from_secs(3),
                    Stop::Stale
                );
            } else {
                self.last_tick = Instant::now();
            }
        } else {
            self.last_tick = Instant::now();
        }
        self.previous = Some(meter);
        Ok(())
    }
}

fn stable(window: &[(i16, k24::Snapshot)]) -> bool {
    let first = window[0].1;
    let last = window[SAMPLES - 1].1;
    let (mut low, mut high) = (window[0].0, window[0].0);
    let (mut min, mut max) = (first.flow_lpm, first.flow_lpm);
    for (feedback, meter) in window {
        low = low.min(*feedback);
        high = high.max(*feedback);
        min = min.min(meter.flow_lpm);
        max = max.max(meter.flow_lpm);
    }
    last.timestamp > first.timestamp
        && high.abs_diff(low) <= 16
        && max - min <= (min * 0.05).max(0.02)
        && if max == 0.0 {
            last.total_liters == first.total_liters
        } else {
            last.total_liters > first.total_liters
        }
}
