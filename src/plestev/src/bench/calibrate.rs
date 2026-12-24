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
/// How long a window must last for plateaus and for no flow, where flow repeats.
const SHORT_WINDOW: Duration = Duration::from_secs(4);
const WINDOW: Duration = Duration::from_secs(5);
const LONG_WINDOW: Duration = Duration::from_secs(7);
/// Feedback reads that must agree before a step timeout counts as unsettled flow.
const POSITION_READS: usize = 3;
/// Bounds how far a reply time can be from the moment the meter read its registers. On the
/// bench, reply times strayed up to 0.08 s from a steady rise of the measured value.
const REPLY_JITTER_S: f64 = 0.1;
/// How far the meter's flow readings may move between a window's halves for their mean to count
/// as caught up. Steady bench readings moved at most 0.025 L/min, lagging ones at least 0.066.
const READING_DRIFT_LPM: f64 = 0.05;
const FINE: u8 = 3;
const COARSE: u8 = 8;
/// The bench valve reached the same flow about 1 % lower in feedback while closing than while
/// opening, so the closing pass compares its steps with the opening flow this far beyond them.
const DIRECTION_SHIFT: u8 = 2;
const STEEP_LPM_PER_PERCENT: f64 = 0.15;
const FEEDBACK_SPREAD: u16 = 40;
const CSV_HEADER: &str = "simulated,valve,flowmeter,valve_s,flow_s,direction,phase,target_percent,target,feedback,error,flow_lpm,total_liters,measured_liters,meter_timestamp,event,detail";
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
            (100, STEP, 50.0, 600)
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
    let mut file = File::create_new(&csv).with_context(|| format!("create {}", csv.display()))?;
    let started = Instant::now();
    let mut session = match connection.open().await {
        Ok(session) => session,
        Err(error) => {
            writeln!(file, "{CSV_HEADER}")?;
            event_on_failure(&mut file, settings, started, "connect_failed", &error);
            return Err(error);
        }
    };
    let points = acquire(
        &mut session.bus,
        settings,
        &mut file,
        tokio::signal::ctrl_c(),
    )
    .await?;
    let result = Calibration::fit(settings, &points).and_then(|calibration| {
        event(&mut file, settings, started, None, "fit_accepted", "")?;
        calibration.publish(&temporary, &output)
    });
    if let Err(error) = result {
        event_on_failure(&mut file, settings, started, "output_failed", &error);
        return Err(error);
    }
    event(
        &mut file,
        settings,
        started,
        None,
        "published",
        &output.display().to_string(),
    )
    .context("calibration TOML was published, but its final trace row could not be written")?;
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
    #[error("K24 total or measured value decreased, or rose before the valve was opened")]
    Meter,
    #[error("flow limit reached at {0} L/min")]
    FlowLimit(f64),
    #[error("no measurable flow at {0}%")]
    NoFlow(u8),
    #[error("no stable readings at {0}% before the step deadline")]
    Unsettled(u8),
    #[error("valve position was not stable at {0}% before the step deadline")]
    Position(u8),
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
    /// The flow of the last accepted point.
    last_lpm: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Opening,
    Turn,
    Closing,
    Recovery,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Turn => "turn",
            Self::Closing => "closing",
            Self::Recovery => "recovery",
        }
    }
}

fn event(
    csv: &mut dyn Write,
    settings: Settings,
    started: Instant,
    step: Option<(Direction, u8)>,
    name: &str,
    detail: &str,
) -> std::io::Result<()> {
    let (direction, percent) =
        step.map_or(("", String::new()), |(d, p)| (d.label(), p.to_string()));
    writeln!(
        csv,
        "{},{},{},,{},{},,{percent},,,,,,,,{name},\"{}\"",
        settings.simulated,
        settings.valve,
        settings.flowmeter,
        started.elapsed().as_secs_f64(),
        direction,
        detail.replace('"', "\"\"").replace(['\r', '\n'], " "),
    )?;
    csv.flush()
}

fn event_on_failure(
    csv: &mut dyn Write,
    settings: Settings,
    started: Instant,
    name: &str,
    error: &anyhow::Error,
) {
    if let Err(log_error) = event(csv, settings, started, None, name, &format!("{error:#}")) {
        tracing::error!(%log_error, "could not record calibration failure");
    }
}

async fn acquire(
    bus: &mut Bus,
    settings: Settings,
    csv: &mut dyn Write,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Vec<Point>> {
    writeln!(csv, "{CSV_HEADER}")?;
    let mut sweep = Sweep {
        bus,
        settings,
        csv,
        started: Instant::now(),
        armed: false,
        previous: None,
        last_tick: Instant::now(),
        last_lpm: None,
    };
    sweep.record_event(None, "settings", &format!("{settings:?}"))?;
    let result = tokio::select! {
        biased;
        signal = interrupt => match signal {
            Ok(()) => Err(Stop::Interrupted.into()),
            Err(error) => Err(anyhow::Error::new(error).context("listen for Ctrl+C")),
        },
        _ = time::sleep(Duration::from_secs(settings.max_seconds.into())) => Err(Stop::Deadline.into()),
        result = sweep.collect() => result,
    };
    if let Err(error) = &result {
        event_on_failure(sweep.csv, settings, sweep.started, "aborted", error);
    }
    if sweep.armed && result.is_err() {
        // Cancellation may have left a request half-read. Never depend on its connection,
        // the original deadline or a functioning CSV writer to send the emergency close.
        *sweep.bus = Bus::new(sweep.bus.endpoint(), IO_TIMEOUT);
        sweep.previous = None;
        let close = time::timeout(
            CLOSE_LIMIT,
            sweep.step(0, Direction::Recovery, SHORT_WINDOW),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow!("not verified within {CLOSE_LIMIT:?}")));
        if let Err(close) = close {
            event_on_failure(
                sweep.csv,
                settings,
                sweep.started,
                "closure_unverified",
                &close,
            );
            return result.context(Stop::Unverified(close));
        }
        return result.context("calibration aborted; verified stopped");
    }
    result
}

impl Sweep<'_> {
    fn record_event(
        &mut self,
        step: Option<(Direction, u8)>,
        name: &str,
        detail: &str,
    ) -> Result<()> {
        let result = event(self.csv, self.settings, self.started, step, name, detail);
        self.record_result(step.map(|(direction, _)| direction), result)
    }

    fn record_result(
        &self,
        direction: Option<Direction>,
        result: std::io::Result<()>,
    ) -> Result<()> {
        match result {
            Err(error) if direction == Some(Direction::Recovery) => {
                tracing::error!(%error, "could not record emergency closure");
                Ok(())
            }
            result => Ok(result?),
        }
    }

    async fn collect(&mut self) -> Result<Vec<Point>> {
        let mut points = vec![self.step(0, Direction::Opening, SHORT_WINDOW).await?];
        let cap = self.settings.max_percent;
        let proof = self.settings.prove_by_percent;
        // A failed write can still have reached the valve.
        self.armed = true;
        let mut percent = 0;
        let mut recent = &points[..];
        while percent < cap {
            let (increment, window, reason) = sampling(recent);
            let boundary = if percent < proof { proof } else { cap };
            percent += advance(boundary - percent, increment);
            let direction = if percent == cap {
                Direction::Turn
            } else {
                Direction::Opening
            };
            if let Some(point) = self
                .measure(
                    percent,
                    direction,
                    window,
                    reason,
                    percent == proof || percent == cap,
                )
                .await?
            {
                ensure!(
                    percent < proof || point.mean_lpm >= MIN_FLOW_LPM,
                    Stop::NoFlow(percent)
                );
                points.push(point);
                recent = &points[points.len().saturating_sub(3)..];
            } else {
                recent = &[];
            }
        }
        let turn = points.len() - 1;
        recent = &points[turn..];
        while percent > 0 {
            let (mut increment, mut window, mut reason) = sampling(recent);
            if increment > FINE && skips_opening_change(&points[..=turn], percent, increment) {
                (increment, window, reason) = (FINE, WINDOW, "opening flow changes here");
            }
            percent -= advance(percent, increment);
            if let Some(point) = self
                .measure(percent, Direction::Closing, window, reason, percent == 0)
                .await?
            {
                points.push(point);
                recent = &points[(turn.max(points.len().saturating_sub(3)))..];
            } else {
                recent = &[];
            }
        }
        Ok(points)
    }

    async fn measure(
        &mut self,
        percent: u8,
        direction: Direction,
        window: Duration,
        reason: &str,
        required: bool,
    ) -> Result<Option<Point>> {
        let step = Some((direction, percent));
        self.record_event(
            step,
            "sampling_plan",
            &format!("{reason}; window={window:?}; required={required}"),
        )?;
        match self.step(percent, direction, window).await {
            Ok(point) => Ok(Some(point)),
            Err(error)
                if !required
                    && matches!(error.downcast_ref::<Stop>(), Some(Stop::Unsettled(_))) =>
            {
                tracing::warn!(
                    percent,
                    error = format_args!("{error:#}"),
                    "skipping calibration point"
                );
                self.record_event(step, "skipped", &format!("{error:#}"))?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn send_target(&mut self, percent: u8, direction: Direction, target: u16) -> Result<()> {
        let step = Some((direction, percent));
        self.record_event(step, "write_target", &target.to_string())?;
        let result = self.bus.set_valve_target(self.settings.valve, target).await;
        if target == 0
            && let Err(error) = &result
            && ambiguous_write(error)
        {
            self.record_event(step, "close_retry", &format!("{error:#}"))?;
            tracing::warn!(
                error = format_args!("{error:#}"),
                "zero write acknowledgement failed; retrying on a new connection"
            );
            if let Err(error) = self.bus.set_valve_target(self.settings.valve, 0).await {
                if !ambiguous_write(&error) {
                    return Err(error);
                }
                tracing::warn!(
                    error = format_args!("{error:#}"),
                    "zero retry acknowledgement failed; checking the valve state"
                );
                return self.record_event(step, "close_readback", &format!("{error:#}"));
            }
        } else {
            result?;
        }
        self.record_event(step, "write_acknowledged", &target.to_string())
    }

    /// Sends the target if armed, re-sending it whenever the valve loses it, and samples until
    /// the valve holds still and the flow is steady for `span`. The flow is the measured
    /// value's rise over the meter's reply times, because the instantaneous flow can lag the
    /// real flow for 20 s. The deadline counts from the last time the target was sent.
    async fn step(
        &mut self,
        percent: u8,
        direction: Direction,
        mut span: Duration,
    ) -> Result<Point> {
        let target = u16::from(percent) * (a20::FULL_SCALE / 100);
        let mut deadline = Instant::now() + MOTION.timeout;
        if self.armed {
            self.send_target(percent, direction, target).await?;
        }
        let mut ticks = ticker(MOTION.interval);
        let mut settlement = Settlement::default();
        let mut resends = Resends::default();
        let mut unanswered = Unanswered::default();
        let mut window: Vec<Sample> = Vec::new();
        let mut position = Vec::with_capacity(POSITION_READS);
        loop {
            ticks.tick().await;
            if Instant::now() >= deadline {
                let error = if position.len() == POSITION_READS
                    && feedback_span(position.iter().copied()) <= FEEDBACK_SPREAD
                {
                    Stop::Unsettled(percent)
                } else {
                    Stop::Position(percent)
                };
                self.record_event(
                    Some((direction, percent)),
                    "step_timeout",
                    &error.to_string(),
                )?;
                return Err(error.into());
            }
            let read = self.bus.read_valve(self.settings.valve).await;
            if let Err(error) = &read {
                self.record_event(
                    Some((direction, percent)),
                    "valve_read_failed",
                    &format!("{error:#}"),
                )?;
            }
            // Before arming nothing was sent, so a missing reply cannot be a restart.
            let valve = if self.armed {
                unanswered.tolerate(read)?
            } else {
                Some(read?)
            };
            let valve_s = self.started.elapsed().as_secs_f64();
            let meter = self.bus.read_flowmeter(self.settings.flowmeter).await;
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
            {
                let label = direction.label();
                let (valve_s, status) = match valve {
                    Some(v) => (
                        valve_s.to_string(),
                        format!("{},{},{}", v.target, v.feedback, v.error),
                    ),
                    None => (String::new(), ",,".to_owned()),
                };
                let (flow_s, values, detail) = match &meter {
                    Ok(m) => (
                        flow_s.to_string(),
                        format!(
                            "{},{},{},{}",
                            m.flow_lpm, m.total_liters, m.measured_liters, m.timestamp
                        ),
                        String::new(),
                    ),
                    Err(error) => (
                        String::new(),
                        ",,,".to_owned(),
                        format!("{error:#}")
                            .replace('"', "\"\"")
                            .replace(['\r', '\n'], " "),
                    ),
                };
                let result = writeln!(
                    self.csv,
                    "{},{},{},{valve_s},{flow_s},{label},{phase},{percent},{status},{values},sample,\"{detail}\"",
                    self.settings.simulated,
                    self.settings.valve,
                    self.settings.flowmeter
                ).and_then(|()| self.csv.flush());
                self.record_result(Some(direction), result)?;
            }
            let meter = meter?;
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
                self.record_event(Some((direction, percent)), "resend", &target.to_string())?;
                resends
                    .resend(self.bus, self.settings.valve, target)
                    .await?;
            }
            let Some(valve) = valve.filter(|_| settled) else {
                window.clear();
                position.clear();
                if valve.is_none() {
                    settlement = Settlement::default();
                }
                continue;
            };
            if position.len() == POSITION_READS {
                position.remove(0);
            }
            position.push(valve.feedback);
            if percent == 0 && meter.flow_lpm != 0.0 {
                window.clear();
                continue;
            }
            window.push(Sample {
                feedback: valve.feedback,
                meter,
                at: flow_s,
            });
            let seconds = span.as_secs_f64();
            while window.len() > 2 && window[window.len() - 1].at - window[1].at >= seconds {
                window.remove(0);
            }
            let (first, last) = (window[0], window[window.len() - 1]);
            if last.at - first.at < seconds {
                continue;
            }
            let flow = WindowFlow::of(&window);
            let mean_lpm = flow.lpm();
            if direction != Direction::Recovery {
                ensure!(
                    flow.volume_lpm < self.settings.max_flow_lpm,
                    Stop::FlowLimit(flow.volume_lpm)
                );
            }
            if span == SHORT_WINDOW
                && percent != 0
                && mean_lpm >= MIN_FLOW_LPM
                && self
                    .last_lpm
                    .is_some_and(|previous| !similar_flow(previous, mean_lpm))
            {
                span = LONG_WINDOW;
                self.record_event(Some((direction, percent)), "extend_window", "new flow")?;
                continue;
            }
            if percent == 0 && flow.volume_lpm != 0.0 {
                continue;
            }
            let Some((early, late)) = steady_halves(&window) else {
                continue;
            };
            let feedback = window.iter().map(|s| a20::feedback_percent(s.feedback));
            let point = Point {
                target_percent: percent,
                feedback_percent: feedback.sum::<f64>() / window.len() as f64,
                mean_lpm,
            };
            self.last_lpm = Some(mean_lpm);
            tracing::info!(
                target_percent = percent,
                feedback_percent = point.feedback_percent,
                flow_lpm = point.mean_lpm,
                window_s = last.at - first.at,
                "settled"
            );
            self.record_event(
                Some((direction, percent)),
                "accepted",
                &format!(
                    "window_s={}; samples={}; feedback_span={}; halves_lpm={early}/{late}; volume_lpm={}; reading_lpm={}; reading_drift_lpm={}; mean_lpm={}",
                    last.at - first.at,
                    window.len(),
                    feedback_span(window.iter().map(|s| s.feedback)),
                    flow.volume_lpm,
                    flow.reading_lpm,
                    flow.reading_drift_lpm,
                    point.mean_lpm
                ),
            )?;
            return Ok(point);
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
                    && meter.measured_liters >= previous.measured_liters
                    && (self.armed
                        || (meter.total_liters == previous.total_liters
                            && meter.measured_liters == previous.measured_liters)),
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

/// One poll of the pair, timed by the meter's reply.
#[derive(Clone, Copy, Debug)]
struct Sample {
    feedback: i16,
    meter: k24::Snapshot,
    /// Seconds into the sweep.
    at: f64,
}

/// The mean flow between two samples, from the measured value.
fn rate_lpm(from: Sample, to: Sample) -> f64 {
    (to.meter.measured_liters - from.meter.measured_liters) / (to.at - from.at) * 60.0
}

/// A window's flow, from the measured value's rise and from the meter's flow readings.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WindowFlow {
    volume_lpm: f64,
    reading_lpm: f64,
    /// The late half's mean reading less the early half's.
    reading_drift_lpm: f64,
    seconds: f64,
}

impl WindowFlow {
    fn of(window: &[Sample]) -> Self {
        let (first, last) = (window[0], window[window.len() - 1]);
        let mean = |samples: &[Sample]| {
            samples.iter().map(|s| s.meter.flow_lpm).sum::<f64>() / samples.len() as f64
        };
        let half = window.len() / 2;
        Self {
            volume_lpm: rate_lpm(first, last),
            reading_lpm: mean(window),
            reading_drift_lpm: mean(&window[window.len() - half..]) - mean(&window[..half]),
            seconds: last.at - first.at,
        }
    }

    /// The mean reading when it held still and the volume confirms it, because readings scatter
    /// less than a rise timed by replies; otherwise the volume rate, which stays right while the
    /// reading lags.
    fn lpm(self) -> f64 {
        let resolution = resolution_lpm(self.volume_lpm, self.seconds);
        if self.reading_drift_lpm.abs() <= READING_DRIFT_LPM
            && (self.reading_lpm - self.volume_lpm).abs() <= resolution
        {
            self.reading_lpm
        } else {
            self.volume_lpm
        }
    }
}

/// How far [`rate_lpm`] over `seconds` can be from the real mean flow: one meter pulse at each
/// end, plus the volume that passes while two reply times disagree with the meter's readings.
fn resolution_lpm(flow_lpm: f64, seconds: f64) -> f64 {
    (k24::PULSE_LITERS * 60.0 + 2.0 * REPLY_JITTER_S * flow_lpm) / seconds
}

/// The flows over the window's two halves, if the valve held still, the meter kept counting
/// and the halves agree within their resolution.
fn steady_halves(window: &[Sample]) -> Option<(f64, f64)> {
    let (first, last) = (window[0], window[window.len() - 1]);
    let middle = (first.at + last.at) / 2.0;
    let mid = *window[1..window.len() - 1]
        .iter()
        .min_by(|a, b| (a.at - middle).abs().total_cmp(&(b.at - middle).abs()))?;
    let (early, late) = (rate_lpm(first, mid), rate_lpm(mid, last));
    let tolerance = (early.min(late) * 0.05).max(0.02)
        + resolution_lpm(early, mid.at - first.at)
        + resolution_lpm(late, last.at - mid.at);
    (last.meter.timestamp > first.meter.timestamp
        && feedback_span(window.iter().map(|s| s.feedback)) <= FEEDBACK_SPREAD
        && (early - late).abs() <= tolerance)
        .then_some((early, late))
}

fn feedback_span(feedback: impl Iterator<Item = i16> + Clone) -> u16 {
    feedback
        .clone()
        .min()
        .zip(feedback.max())
        .map_or(0, |(low, high)| high.abs_diff(low))
}

fn similar_flow(a: f64, b: f64) -> bool {
    (a - b).abs() <= (a.min(b) * 0.02).max(0.05)
}

fn ambiguous_write(error: &anyhow::Error) -> bool {
    error.is::<crate::modbus::NoReply>() || error.is::<tokio_modbus::Error>()
}

fn advance(remaining: u8, increment: u8) -> u8 {
    if remaining <= increment + 1 {
        remaining
    } else {
        increment
    }
}

/// Whether a closing step from `percent` down by `increment` would pass over a change in the
/// flow the opening pass measured there, looking [`DIRECTION_SHIFT`] past each end.
fn skips_opening_change(opening: &[Point], percent: u8, increment: u8) -> bool {
    let low = percent.saturating_sub(increment + DIRECTION_SHIFT);
    let high = percent + DIRECTION_SHIFT;
    let below = opening
        .iter()
        .rposition(|p| p.target_percent <= low)
        .unwrap_or(0);
    let above = opening
        .iter()
        .position(|p| p.target_percent >= high)
        .unwrap_or(opening.len() - 1);
    let flows = opening[below..=above].iter().map(|p| p.mean_lpm);
    let least = flows.clone().fold(f64::INFINITY, f64::min);
    let most = flows.fold(0.0, f64::max);
    !similar_flow(least, most)
}

fn sampling(recent: &[Point]) -> (u8, Duration, &'static str) {
    if let [a, b, c] = recent
        && recent.iter().all(|p| p.mean_lpm >= MIN_FLOW_LPM)
        && similar_flow(a.mean_lpm, b.mean_lpm)
        && similar_flow(a.mean_lpm, c.mean_lpm)
    {
        (COARSE, SHORT_WINDOW, "sustained flat flow")
    } else if recent.last().is_some_and(|p| p.mean_lpm < MIN_FLOW_LPM) {
        (STEP, SHORT_WINDOW, "below flow onset")
    } else if let [.., a, b] = recent
        && (a.mean_lpm < MIN_FLOW_LPM
            || (a.mean_lpm - b.mean_lpm).abs()
                >= STEEP_LPM_PER_PERCENT * f64::from(a.target_percent.abs_diff(b.target_percent)))
    {
        (FINE, LONG_WINDOW, "resolve steep transition")
    } else {
        (STEP, WINDOW, "sample active range")
    }
}
