//! Attended calibration of one valve and the meter downstream of it.

mod args;
mod curve;
mod output;
#[cfg(test)]
mod tests;

use std::{
    fmt,
    future::Future,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use plestev_devices::{a20, k24};
use thiserror::Error;
use tokio::time::{self, Instant, timeout_at};

use super::{MoveOptions, Settlement, load_config, ticker};
use crate::{
    config::{CALIBRATION_STEP as STEP, MIN_CALIBRATION_FLOW_LPM as MIN_FLOW_LPM, ServiceConfig},
    device_io::{
        BranchHandle, CloseBranch, CloseError, DeviceHandle, MeterRead, PREFLIGHT_IDLE_WAIT,
        close_and_verify,
    },
    installation::{Installation, Mode},
    meter_progress::MeterProgress,
    modbus::{NoReply, Resends, Unanswered},
};
pub use args::Args;
use args::Settings;
use curve::{Calibration, Point};
use output::{Output, PublishMode};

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
/// `timeout` bounds each step from the last time its target was sent. Valve 70 stops up to 120
/// counts short of an opening target and stays there, inside its dead band.
const MOTION: MoveOptions = MoveOptions {
    interval: Duration::from_millis(250),
    timeout: Duration::from_secs(20),
    tolerance: 150,
    stable_for: Duration::from_millis(500),
};
/// Bounds the whole emergency close, independently of the sweep deadline.
const CLOSE_LIMIT: Duration = Duration::from_secs(60);
/// While opening, a point below this share of the previous point's flow is an outlier. Bench
/// meter 50 read 0 while water ran; opening further cannot halve the flow.
const OUTLIER_SHARE: f64 = 0.5;
/// How often an outlier is measured again, at the same opening, before the sweep stops.
const REMEASURES: u8 = 5;

pub(super) async fn run(args: Args, config: Option<&Path>) -> Result<()> {
    run_in(
        args,
        config,
        Path::new("docs/a20/calibrations"),
        &mut io::stderr(),
    )
    .await
}

async fn open(
    config: ServiceConfig,
    mode: Mode,
    branch_id: &str,
) -> Result<(Installation, BranchHandle)> {
    let installation = Installation::open(config, mode).await?;
    let branch = BranchHandle::new(&installation, branch_id)?;
    let preflight = branch
        .preflight(&installation, PREFLIGHT_IDLE_WAIT)
        .await
        .with_context(|| format!("preflight branch {branch_id}"))?;
    tracing::info!(
        branch = branch_id,
        valve_feedback = preflight.valve.feedback,
        meter_flow_lpm = preflight.meter.flow_lpm,
        meter_timestamp = preflight.meter.timestamp,
        "read-only preflight passed; idle flow does not prove that the meter detects flow"
    );
    Ok((installation, branch))
}

fn progress(out: &mut dyn Write, message: impl fmt::Display) {
    if let Err(error) = writeln!(out, "{message}") {
        tracing::error!(%error, "could not write calibration progress");
    }
}

async fn run_in(args: Args, config: Option<&Path>, root: &Path, out: &mut dyn Write) -> Result<()> {
    let config = load_config(config)?;
    let settings = args.settings(&config)?;
    let publish_mode = if args.replace {
        PublishMode::Replace
    } else {
        PublishMode::CreateNew
    };
    let (output, csv, mut file) = if args.learn_shut {
        let (csv, file) = Output::shut_trace(root, settings.valve)?;
        (None, csv, file)
    } else {
        let (output, file) = Output::prepare(root, settings, publish_mode)?;
        let csv = output.csv.clone();
        (Some(output), csv, file)
    };
    let (mode, label) = if settings.simulated {
        (Mode::Simulate, "Simulated")
    } else {
        (Mode::Live, "Live")
    };
    progress(
        out,
        format_args!(
            "{label} calibration: valve {}, flowmeter {}",
            settings.valve, settings.flowmeter
        ),
    );
    progress(out, format_args!("Trace: {}", csv.display()));
    progress(
        out,
        format_args!(
            "Limits: open to at most {}%; require at least {MIN_FLOW_LPM:.2} L/min by {}%; abort at {} L/min or after {} s.",
            settings.max_percent,
            settings.flow_by_percent,
            settings.max_flow_lpm,
            settings.max_seconds
        ),
    );
    let started = Instant::now();
    let deadline = started + Duration::from_secs(settings.max_seconds.into());
    progress(
        out,
        "Preflight: checking that the valve is closed and flow is stopped, without sending valve commands.",
    );
    let open_result = match timeout_at(deadline, open(config, mode, &args.branch)).await {
        Err(_) => Err(Stop::Deadline.into()),
        Ok(result) => result,
    };
    let (installation, branch) = match open_result {
        Ok(rig) => rig,
        Err(error) => {
            writeln!(file, "{CSV_HEADER}")?;
            if let Err(trace_error) = event(
                &mut file,
                settings,
                started,
                None,
                "settings",
                &format!("{settings:?}"),
            ) {
                tracing::error!(
                    error = format_args!("{trace_error:#}"),
                    "could not record calibration settings before preflight abort"
                );
            }
            event_on_failure(&mut file, settings, started, "aborted", &error);
            return Err(error);
        }
    };
    progress(
        out,
        "Read-only preflight passed. Idle checks do not prove the meter can detect flow.",
    );
    let sweep = Sweep::new(&installation, branch, settings, &mut file, out, started)?;
    let acquisition =
        acquire_until(sweep, deadline, tokio::signal::ctrl_c(), args.learn_shut).await?;
    let (points, output) = match (acquisition, output) {
        (Acquisition::Shut(percent), None) => {
            event(
                &mut file,
                settings,
                started,
                None,
                "shut_verified_in_simulation",
                &format!("learned_target_percent={percent}; final_target_percent=0"),
            )?;
            progress(
                out,
                format_args!(
                    "Simulated shut target: {percent}%. Returned to verified zero; no calibration saved."
                ),
            );
            return Ok(());
        }
        (Acquisition::Calibration(points), Some(output)) => (points, output),
        _ => unreachable!("acquisition and output use the same mode"),
    };
    progress(
        out,
        format_args!(
            "Valve closed and flow stopped. Fitting the opening and closing measurements."
        ),
    );
    let result = Calibration::fit(settings, &points).and_then(|calibration| {
        event(&mut file, settings, started, None, "fit_accepted", "")?;
        output.publish(&calibration)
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
        &output.toml.display().to_string(),
    )
    .with_context(|| {
        format!(
            "{} was published, but the final trace row could not be written",
            output.toml.display()
        )
    })?;
    progress(
        out,
        format_args!("Calibration saved: {}", output.toml.display()),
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
    #[error("no positive shut target with clearance from the last no-growth hold")]
    NoShutTarget,
    #[error("shut target at {0}% did not hold with stationary counters and zero indicated flow")]
    ShutTargetFlow(u8),
    #[error("flow fell from {from_lpm:.2} to {to_lpm:.2} L/min at {percent}% while opening")]
    FlowDrop {
        percent: u8,
        from_lpm: f64,
        to_lpm: f64,
    },
    #[error("no stable readings at {0}% before the step deadline")]
    Unsettled(u8),
    #[error("valve position was not stable at {0}% before the step deadline")]
    Position(u8),
    #[error("CLOSURE UNVERIFIED: isolate the supply manually NOW; close failed: {0:#}")]
    Unverified(anyhow::Error),
}

impl Stop {
    /// Whether `error` came from a meter whose zero cannot be told apart from stopped water.
    fn meter_unreliable(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref::<Self>(),
            Some(Self::FlowDrop { .. } | Self::Stale | Self::Meter | Self::NoFlow(_))
        ) || error.is::<MeterRead>()
    }
}

struct Sweep<'a> {
    installation: &'a Installation,
    valve: DeviceHandle,
    meter: DeviceHandle,
    settings: Settings,
    csv: &'a mut dyn Write,
    out: &'a mut dyn Write,
    started: Instant,
    armed: bool,
    meter_progress: MeterProgress,
    last_tick: Instant,
    /// The flow of the last accepted point.
    last_lpm: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Opening,
    Turn,
    Closing,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Turn => "turn",
            Self::Closing => "closing",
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

async fn acquire_until(
    mut sweep: Sweep<'_>,
    deadline: Instant,
    interrupt: impl Future<Output = std::io::Result<()>>,
    learn_shut: bool,
) -> Result<Acquisition> {
    let settings = sweep.settings;
    writeln!(sweep.csv, "{CSV_HEADER}")?;
    sweep.record_event(None, "settings", &format!("{settings:?}"))?;
    let result = tokio::select! {
        biased;
        signal = interrupt => match signal {
            Ok(()) => Err(Stop::Interrupted.into()),
            Err(error) => Err(anyhow::Error::new(error).context("listen for Ctrl+C")),
        },
        _ = time::sleep_until(deadline) => Err(Stop::Deadline.into()),
        result = sweep.acquire(learn_shut) => result,
    };
    if result.is_ok() && sweep.meter_progress.last_proven().is_none() {
        let error = CloseError::FlowUnverified(sweep.meter.unit()).into();
        event_on_failure(
            sweep.csv,
            settings,
            sweep.started,
            "closure_flow_unverified",
            &error,
        );
        return Err(error);
    }
    if let Err(error) = &result {
        event_on_failure(sweep.csv, settings, sweep.started, "aborted", error);
    }
    if let Err(error) = &result
        && sweep.armed
    {
        let reason = if matches!(error.downcast_ref::<Stop>(), Some(Stop::Interrupted)) {
            "Interrupted."
        } else {
            "Calibration aborted."
        };
        if Stop::meter_unreliable(error) {
            sweep.meter_progress.invalidate();
        }
        let last_proven = sweep.meter_progress.last_proven();
        let closing = if last_proven.is_none() {
            "Closing the valve. The meter was unreliable, so its zero will not prove that the flow stopped..."
        } else {
            "Closing the valve and checking that flow stops..."
        };
        progress(sweep.out, format_args!("{reason} {closing}"));
        let close = close_and_verify(
            sweep.installation,
            [CloseBranch {
                valve: sweep.valve,
                meter: Some(sweep.meter),
                last_proven,
            }],
            CLOSE_LIMIT,
        )
        .await;
        return match close {
            Ok(()) => {
                if let Err(error) = sweep.record_event(
                    None,
                    "closure_verified",
                    "valve closed and flow verified stopped",
                ) {
                    tracing::error!(
                        error = format_args!("{error:#}"),
                        "could not record emergency closure"
                    );
                }
                result.context("calibration aborted; valve closed and flow verified stopped")
            }
            Err(close) => {
                if let Some(&CloseError::FlowUnverified(unit)) = close.downcast_ref() {
                    event_on_failure(
                        sweep.csv,
                        settings,
                        sweep.started,
                        "closure_flow_unverified",
                        &close,
                    );
                    result.context(CloseError::FlowUnverified(unit))
                } else {
                    event_on_failure(
                        sweep.csv,
                        settings,
                        sweep.started,
                        "closure_unverified",
                        &close,
                    );
                    result.context(Stop::Unverified(close))
                }
            }
        };
    }
    result
}

enum Acquisition {
    Calibration(Vec<Point>),
    Shut(u8),
}

#[derive(PartialEq, Eq)]
enum FlowEvidence {
    Growth,
    NoGrowth,
    Inconclusive,
}

impl<'a> Sweep<'a> {
    fn new(
        installation: &'a Installation,
        branch: BranchHandle,
        settings: Settings,
        csv: &'a mut dyn Write,
        out: &'a mut dyn Write,
        started: Instant,
    ) -> Result<Self> {
        Ok(Self {
            installation,
            valve: branch.valve(),
            meter: branch.meter().context("calibration requires a flowmeter")?,
            settings,
            csv,
            out,
            started,
            armed: false,
            meter_progress: MeterProgress::default(),
            last_tick: started,
            last_lpm: None,
        })
    }

    fn record_event(
        &mut self,
        step: Option<(Direction, u8)>,
        name: &str,
        detail: &str,
    ) -> Result<()> {
        Ok(event(
            self.csv,
            self.settings,
            self.started,
            step,
            name,
            detail,
        )?)
    }

    async fn acquire(&mut self, learn_shut: bool) -> Result<Acquisition> {
        if learn_shut {
            return self.learn_shut().await.map(Acquisition::Shut);
        }
        self.collect().await.map(Acquisition::Calibration)
    }

    async fn learn_shut(&mut self) -> Result<u8> {
        self.step(0, Direction::Opening, SHORT_WINDOW).await?;
        self.armed = true;
        let cap = self.settings.max_percent;
        let mut flowing = self.settings.flow_by_percent;
        loop {
            let (point, evidence) = self.step(flowing, Direction::Opening, WINDOW).await?;
            if point.mean_lpm >= MIN_FLOW_LPM && evidence == FlowEvidence::Growth {
                break;
            }
            ensure!(flowing < cap, Stop::NoFlow(flowing));
            flowing += advance(cap - flowing, FINE);
        }
        let mut percent = flowing;
        let candidate = loop {
            percent = percent.saturating_sub(FINE);
            ensure!(percent > FINE, Stop::NoShutTarget);
            let (point, evidence) = self.step(percent, Direction::Closing, LONG_WINDOW).await?;
            if evidence == FlowEvidence::NoGrowth {
                // Leave more clearance than the valve's dead band, even when it lands
                // below the requested position.
                let candidate = f64::from(percent).min(point.feedback_percent).floor() as u8;
                let candidate = candidate.saturating_sub(FINE);
                ensure!(candidate > 0, Stop::NoShutTarget);
                break candidate;
            }
        };
        let (_, evidence) = self
            .step(candidate, Direction::Closing, LONG_WINDOW)
            .await?;
        ensure!(
            evidence == FlowEvidence::NoGrowth,
            Stop::ShutTargetFlow(candidate)
        );
        let (point, evidence) = self.step(flowing, Direction::Opening, WINDOW).await?;
        ensure!(
            point.mean_lpm >= MIN_FLOW_LPM && evidence == FlowEvidence::Growth,
            Stop::NoFlow(flowing)
        );
        self.step(0, Direction::Closing, LONG_WINDOW).await?;
        Ok(candidate)
    }

    async fn collect(&mut self) -> Result<Vec<Point>> {
        let mut points = vec![self.step(0, Direction::Opening, SHORT_WINDOW).await?.0];
        let cap = self.settings.max_percent;
        let flow_by = self.settings.flow_by_percent;
        progress(
            self.out,
            "Opening: starting from a verified stop. Waiting for steady flow at each step.",
        );
        // A failed write can still have reached the valve.
        self.armed = true;
        let mut percent = 0;
        let mut recent = &points[..];
        while percent < cap {
            let (increment, window, reason) = sampling(recent);
            let boundary = if percent < flow_by { flow_by } else { cap };
            percent += advance(boundary - percent, increment);
            let direction = if percent == cap {
                Direction::Turn
            } else {
                Direction::Opening
            };
            let required = percent == flow_by || percent == cap;
            let previous_lpm = points.last().map(|p| p.mean_lpm);
            if let Some(point) = self
                .measure_opening(percent, direction, window, reason, required, previous_lpm)
                .await?
            {
                ensure!(
                    percent < flow_by || point.mean_lpm >= MIN_FLOW_LPM,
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
        progress(
            self.out,
            "Closing: measuring on the way down to compare flow in both directions.",
        );
        while percent > 0 {
            let (mut increment, mut window, mut reason) = sampling(recent);
            if increment > FINE && skips_opening_change(&points[..=turn], percent, increment) {
                (increment, window, reason) = (FINE, WINDOW, "opening flow changes here");
            }
            percent -= advance(percent, increment);
            if percent == 0 {
                progress(
                    self.out,
                    "Verifying closure: checking valve position and sustained zero flow.",
                );
            }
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

    /// Measures an opening step, and measures it again while it is an outlier: from the flow-by
    /// opening on, once the previous point had flow, a point below [`OUTLIER_SHARE`] of it or
    /// without measurable flow. The valve stays put meanwhile, because the meter that enforces
    /// the flow limit may not be counting.
    async fn measure_opening(
        &mut self,
        percent: u8,
        direction: Direction,
        window: Duration,
        reason: &str,
        required: bool,
        previous_lpm: Option<f64>,
    ) -> Result<Option<Point>> {
        let mut point = self
            .measure(percent, direction, window, reason, required)
            .await?;
        let Some(from_lpm) = previous_lpm
            .filter(|&lpm| lpm >= MIN_FLOW_LPM && percent >= self.settings.flow_by_percent)
        else {
            return Ok(point);
        };
        let outlier = |point: Option<Point>| {
            point.filter(|p| p.mean_lpm < (from_lpm * OUTLIER_SHARE).max(MIN_FLOW_LPM))
        };
        let mut remeasures = 0;
        while let Some(Point {
            mean_lpm: to_lpm, ..
        }) = outlier(point)
        {
            if remeasures == REMEASURES {
                return Err(Stop::FlowDrop {
                    percent,
                    from_lpm,
                    to_lpm,
                }
                .into());
            }
            remeasures += 1;
            self.record_event(
                Some((direction, percent)),
                "remeasure",
                &format!(
                    "{to_lpm:.2} L/min after {from_lpm:.2} L/min; attempt {remeasures} of {REMEASURES}"
                ),
            )?;
            progress(
                self.out,
                format_args!(
                    "  Outlier at {percent}%: {to_lpm:.2} L/min after {from_lpm:.2} L/min. Measuring again ({remeasures} of {REMEASURES})."
                ),
            );
            self.last_lpm = Some(from_lpm);
            point = self
                .measure(percent, direction, window, reason, required)
                .await?;
        }
        Ok(point)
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
            Ok((point, _)) => Ok(Some(point)),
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
                progress(
                    self.out,
                    format_args!(
                        "Skipped {percent}% while {}: flow did not settle before the step deadline.",
                        direction.label()
                    ),
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn send_target(&mut self, percent: u8, direction: Direction, target: u16) -> Result<()> {
        let step = Some((direction, percent));
        self.record_event(step, "write_target", &target.to_string())?;
        let result = self.valve.set_target(self.installation, target).await;
        if target == 0
            && let Err(error) = &result
            && ambiguous_write(error)
        {
            self.record_event(step, "close_retry", &format!("{error:#}"))?;
            tracing::warn!(
                error = format_args!("{error:#}"),
                "zero write acknowledgement failed; retrying on a new connection"
            );
            if let Err(error) = self.valve.set_target(self.installation, 0).await {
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
    ) -> Result<(Point, FlowEvidence)> {
        let target = u16::from(percent) * (a20::FULL_SCALE / 100);
        let mut deadline = Instant::now() + MOTION.timeout;
        if self.armed {
            self.send_target(percent, direction, target).await?;
        }
        let mut ticks = ticker(MOTION.interval);
        let mut settlement = Settlement::default();
        let mut resends = Resends::default();
        let mut unanswered = Unanswered::default();
        let mut meter_unanswered = Unanswered::default();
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
            let read = self.valve.read_valve(self.installation).await;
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
            let meter = self.meter.read_meter(self.installation).await;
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
            } else if meter.as_ref().is_err_and(|error| error.is::<NoReply>()) {
                "meter_unanswered"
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
                    Ok((m, received_at)) => (
                        (*received_at - self.started).as_secs_f64().to_string(),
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
                writeln!(
                    self.csv,
                    "{},{},{},{valve_s},{flow_s},{label},{phase},{percent},{status},{values},sample,\"{detail}\"",
                    self.settings.simulated, self.settings.valve, self.settings.flowmeter
                )?;
                self.csv.flush()?;
            }
            // Before arming nothing was sent, so the meter must answer every read.
            let meter = if self.armed {
                meter_unanswered.tolerate(meter)
            } else {
                meter.map(Some)
            }
            .context(MeterRead(self.meter.unit()))?;
            let Some((meter, received_at)) = meter else {
                window.clear();
                continue;
            };
            self.check(valve, meter, target)?;
            ensure!(
                meter.flow_lpm < self.settings.max_flow_lpm,
                Stop::FlowLimit(meter.flow_lpm)
            );
            if restarted {
                settlement = Settlement::default();
                deadline = Instant::now() + MOTION.timeout;
                self.record_event(Some((direction, percent)), "resend", &target.to_string())?;
                self.valve
                    .resend(self.installation, target, &mut resends)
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
                at: (received_at - self.started).as_secs_f64(),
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
            ensure!(
                flow.volume_lpm < self.settings.max_flow_lpm,
                Stop::FlowLimit(flow.volume_lpm)
            );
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
            if percent == 0
                && (flow.volume_lpm != 0.0 || first.meter.total_liters != last.meter.total_liters)
            {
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
            if percent != 0 {
                let pass = if direction == Direction::Closing {
                    "Closing"
                } else {
                    "Opening"
                };
                progress(
                    self.out,
                    format_args!(
                        "  {pass} | target {percent:>3}% | measured {:>6.2}% | {:.2} L/min",
                        point.feedback_percent, point.mean_lpm
                    ),
                );
            }
            let evidence = if flow.volume_lpm > 0.0 {
                FlowEvidence::Growth
            } else if first.meter.total_liters == last.meter.total_liters
                && window.iter().all(|sample| sample.meter.flow_lpm == 0.0)
            {
                FlowEvidence::NoGrowth
            } else {
                FlowEvidence::Inconclusive
            };
            return Ok((point, evidence));
        }
    }

    /// Checks a pair of readings; `valve` is `None` when the valve left its read unanswered.
    fn check(
        &mut self,
        valve: Option<a20::Status>,
        meter: k24::Snapshot,
        target: u16,
    ) -> Result<()> {
        if meter.address != u16::from(self.meter.unit()) || meter.unit != k24::UNIT_LITERS {
            self.meter_progress.invalidate();
            anyhow::bail!(
                "expected K24 unit {} reporting litres, got address {} and volume unit {}",
                self.meter.unit(),
                meter.address,
                meter.unit
            );
        }
        if let Some(valve) = valve {
            ensure!(
                valve.address == u16::from(self.valve.unit()),
                "valve replied with unexpected address {}",
                valve.address
            );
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
        if let Some(previous) = self.meter_progress.previous() {
            ensure!(
                self.armed
                    || (meter.total_liters == previous.total_liters
                        && meter.measured_liters == previous.measured_liters),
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
        self.meter_progress
            .observe(meter, self.armed && target != 0)
            .map_err(|()| Stop::Meter)?;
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
    error.is::<NoReply>() || error.is::<tokio_modbus::Error>()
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
