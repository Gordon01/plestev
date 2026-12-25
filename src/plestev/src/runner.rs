use std::{
    collections::HashMap,
    io::Write,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use futures_util::future::join_all;
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant as TokioInstant, sleep},
};
use tracing::{error, warn};

use crate::{
    config::ServiceConfig,
    controller::{
        CommandError, OutletController, OutletReading, OutletState, SupplyReading, ValveDemand,
    },
    device_io::{CloseError, valve_reports_closed},
    meter_progress::MeterProgress,
    modbus::{
        MeterFeedback, ModbusAdapter, ModbusReader, OutletSample, ReadError, SampleUpdate,
        TimedMeterReading, ValveFeedback,
    },
    trace::{Event, Trace},
};

const STOPPED_FLOW_LPM: f64 = 0.1;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const READ_BACKOFF: Duration = Duration::from_millis(250);
const MAX_READ_BACKOFF: Duration = Duration::from_secs(1);
const SAMPLE_PERIOD: Duration = Duration::from_millis(100);
const EDGE_NO_GROWTH_WINDOW: Duration = Duration::from_secs(5);

pub type OutletSamples = Vec<Result<OutletSample, ReadError>>;

#[derive(Default)]
struct ClosingEdge {
    last_position: Option<i16>,
    closing: bool,
    lowest_flowing: Option<i16>,
    highest_no_growth: Option<i16>,
    no_growth_since: Option<TokioInstant>,
}

pub struct SamplePoller {
    samples: mpsc::Receiver<SampleUpdate>,
    task: JoinHandle<()>,
}

impl SamplePoller {
    pub fn spawn(reader: ModbusReader) -> Self {
        let (sender, samples) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let mut missed_reads = 0u32;
            let mut poll_timer = tokio::time::interval(SAMPLE_PERIOD);
            poll_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = sender.closed() => break,
                    _ = poll_timer.tick() => {}
                }
                let samples = reader.read_all_with_updates(sender.clone()).await;
                let failed = samples.iter().any(Result::is_err);
                if sender.send(SampleUpdate::Samples(samples)).await.is_err() {
                    break;
                }
                if failed {
                    missed_reads = missed_reads.saturating_add(1);
                    let backoff = READ_BACKOFF
                        .saturating_mul(1 << (missed_reads - 1).min(8))
                        .min(MAX_READ_BACKOFF);
                    tokio::select! {
                        _ = sender.closed() => break,
                        _ = sleep(backoff) => {}
                    }
                } else {
                    missed_reads = 0;
                }
            }
        });
        Self { samples, task }
    }

    pub async fn recv(&mut self) -> Option<SampleUpdate> {
        self.samples.recv().await
    }

    pub async fn stop(self) -> Result<()> {
        drop(self.samples);
        self.task.await.context("join Modbus sample poller")?;
        Ok(())
    }
}

pub struct OutletRunner {
    io: ModbusAdapter,
    controllers: Vec<OutletController>,
    supply: Option<SupplyReading>,
    samples: Vec<Result<OutletSample, ReadError>>,
    progress: Vec<[MeterProgress; 2]>,
    closing_edges: Vec<[ClosingEdge; 2]>,
    missed_reads: u32,
    next_read: Option<TokioInstant>,
    last_write_at: Vec<[Option<TokioInstant>; 2]>,
}

impl OutletRunner {
    pub async fn start(
        config: &ServiceConfig,
        io: ModbusAdapter,
        persisted_faults: &HashMap<String, String>,
    ) -> Self {
        let now = TokioInstant::now().into_std();
        let mut runner = Self {
            io,
            controllers: config
                .outlets
                .iter()
                .map(|outlet| {
                    OutletController::new(
                        outlet.clone(),
                        now,
                        persisted_faults.get(&outlet.id).cloned(),
                    )
                })
                .collect(),
            supply: config.supply.map(SupplyReading::from),
            samples: Vec::new(),
            progress: (0..config.outlets.len())
                .map(|_| Default::default())
                .collect(),
            closing_edges: (0..config.outlets.len())
                .map(|_| Default::default())
                .collect(),
            missed_reads: 0,
            next_read: None,
            last_write_at: vec![[None; 2]; config.outlets.len()],
        };
        for (index, controller) in runner.controllers.iter_mut().enumerate() {
            if let Err(error) = runner.io.write_valves(index, ValveDemand::default()).await {
                controller.trip(now, format!("startup valve close failed: {error:#}"));
                error!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "startup valve close failed; other outlets will continue"
                );
            }
        }
        runner.samples = runner.io.read_all().await;
        for (index, (controller, sample)) in runner
            .controllers
            .iter_mut()
            .zip(&runner.samples)
            .enumerate()
        {
            if let Err(error) = sample {
                warn!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "startup sensor read unavailable"
                );
            }
            if let Ok(sample) = sample {
                trip_on_valve_error(
                    controller,
                    sample.valves,
                    sample.valve_feedback_fresh([None; 2]),
                    now,
                );
            }
            controller.step(
                now,
                runner.supply,
                sample.as_ref().ok().map(|sample| sample.reading),
            );
            if sample
                .as_ref()
                .is_ok_and(|sample| sample.reading.total_flow_lpm() > STOPPED_FLOW_LPM)
            {
                controller.trip(now, "startup flow was not verified stopped");
            }
        }
        runner
    }

    pub fn controllers(&self) -> &[OutletController] {
        &self.controllers
    }

    pub fn controller(&mut self, index: usize) -> Result<&mut OutletController> {
        self.controllers
            .get_mut(index)
            .with_context(|| format!("unknown outlet index {index}"))
    }

    pub fn start_outlet(&mut self, index: usize, now: Instant, online: bool) -> Result<()> {
        let resuming_stop = matches!(self.controller(index)?.state(), OutletState::Stopping);
        let reading = if resuming_stop {
            self.reading(index)?
        } else {
            self.closed_valve_reading(index)?
        };
        let supply = self.supply.unwrap_or_default();
        self.controller(index)?
            .start(now, online, supply, reading)?;
        self.progress[index] = Default::default();
        Ok(())
    }

    pub fn reset_outlet(&mut self, index: usize) -> Result<()> {
        let reading = self.closed_valve_reading(index)?;
        let supply = self.supply.unwrap_or_default();
        self.controller(index)?.reset_fault(supply, reading)?;
        Ok(())
    }

    pub fn samples(&self) -> &[Result<OutletSample, ReadError>] {
        &self.samples
    }

    pub fn reading(&self, index: usize) -> Result<OutletReading> {
        let sample = self.sample(index)?;
        let mut reading = sample.reading;
        if sample
            .valve_feedback_fresh(self.last_write_at[index])
            .contains(&false)
        {
            reading.valves_closed = false;
        }
        Ok(reading)
    }

    fn closed_valve_reading(&self, index: usize) -> Result<OutletReading> {
        let sample = self.sample(index)?;
        let feedback_fresh = sample.valve_feedback_fresh(self.last_write_at[index]);
        if let Some((_, valve)) = sample
            .valves
            .statuses()
            .enumerate()
            .find(|(index, _)| !feedback_fresh[*index])
        {
            return Err(CommandError::ValveFeedbackStale(valve.address).into());
        }
        if let Some(valve) = sample
            .valves
            .statuses()
            .find(|&status| !valve_reports_closed(status))
        {
            return Err(CommandError::ValveNotClosed(valve.address).into());
        }
        self.reading(index)
    }

    fn sample(&self, index: usize) -> Result<&OutletSample> {
        self.samples
            .get(index)
            .with_context(|| format!("missing Modbus readings for outlet {index}"))?
            .as_ref()
            .map_err(|error| {
                anyhow::anyhow!("outlet {index} has no fresh valid sensor sample: {error:#}")
            })
    }

    pub fn supply(&self) -> Option<SupplyReading> {
        self.supply
    }

    #[cfg(test)]
    pub(crate) fn simulator(&self) -> Option<&plestev_sim::Simulator> {
        self.io.simulator()
    }

    pub async fn cycle<W: Write>(&mut self, trace: Option<&mut Trace<W>>) -> Result<()> {
        self.cycle_step(trace, "", |_, _| Ok(())).await
    }

    pub(crate) async fn cycle_step<W: Write>(
        &mut self,
        trace: Option<&mut Trace<W>>,
        step: &str,
        check: impl FnMut(&OutletController, &Result<OutletSample, ReadError>) -> Result<()>,
    ) -> Result<()> {
        if self
            .next_read
            .is_some_and(|next_read| TokioInstant::now() < next_read)
        {
            return Ok(());
        }
        let samples = self.io.read_all().await;
        if samples.iter().any(Result::is_err) {
            self.missed_reads = self.missed_reads.saturating_add(1);
            let backoff = READ_BACKOFF
                .saturating_mul(1 << (self.missed_reads - 1).min(8))
                .min(MAX_READ_BACKOFF);
            self.next_read = Some(TokioInstant::now() + backoff);
        } else {
            self.missed_reads = 0;
            self.next_read = None;
        }
        self.ingest_samples(samples, trace, step, check).await
    }

    pub async fn ingest<W: Write>(
        &mut self,
        samples: OutletSamples,
        trace: Option<&mut Trace<W>>,
    ) -> Result<()> {
        self.ingest_samples(samples, trace, "", |_, _| Ok(())).await
    }

    async fn ingest_samples<W: Write>(
        &mut self,
        samples: OutletSamples,
        mut trace: Option<&mut Trace<W>>,
        step: &str,
        mut check: impl FnMut(&OutletController, &Result<OutletSample, ReadError>) -> Result<()>,
    ) -> Result<()> {
        self.samples = samples;
        for (index, sample) in self.samples.iter_mut().enumerate() {
            if let Ok(sample) = sample
                && sample
                    .valve_feedback_fresh(self.last_write_at[index])
                    .contains(&false)
            {
                sample.reading.valves_closed = false;
            }
        }
        let now = TokioInstant::now().into_std();
        if let Some(supply) = self.supply.filter(|supply| !supply.is_healthy()) {
            warn!(
                hot_pressure_kpa = supply.hot_pressure_kpa,
                cold_pressure_kpa = supply.cold_pressure_kpa,
                "shared water supply is outside configured operating bounds"
            );
        }
        for (index, (controller, sample)) in
            self.controllers.iter_mut().zip(&self.samples).enumerate()
        {
            let was_faulted = controller.has_fault();
            let progress = &mut self.progress[index];
            if let Err(error) = sample {
                warn!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "outlet sensor read failed; holding valve targets"
                );
            } else if let Ok(sample) = sample {
                let feedback_fresh = sample.valve_feedback_fresh(self.last_write_at[index]);
                update_closing_positions(
                    &mut self.closing_edges[index],
                    sample.valves,
                    feedback_fresh,
                );
                let meter_growth = observe_meters(progress, sample, feedback_fresh);
                record_closing_edges(
                    &mut self.closing_edges[index],
                    progress,
                    sample,
                    meter_growth,
                    feedback_fresh,
                    &controller.config().id,
                    step,
                    trace.as_deref_mut(),
                )?;
                trip_on_valve_error(controller, sample.valves, feedback_fresh, now);
            }
            let reading = sample.as_ref().ok().map(|sample| sample.reading);
            controller.step(now, self.supply, reading);
            if let Some(trace) = trace.as_deref_mut() {
                let outlet = &controller.config().id;
                match sample {
                    Ok(sample) => trace.sample(outlet, step, sample, &[])?,
                    Err(error) => {
                        trace.event(outlet, step, Event::ReadFailed, &format!("{error:#}"))?;
                    }
                }
                if !was_faulted && let OutletState::Faulted { reason, .. } = controller.state() {
                    trace.event(outlet, step, Event::Trip, reason)?;
                }
                check(controller, sample)?;
            }
        }
        for index in 0..self.controllers.len() {
            self.apply_demand(index, trace.as_deref_mut(), step, false)
                .await?;
        }
        Ok(())
    }

    /// Acts on a command at once from the latest sample, without waiting for the next read,
    /// which takes most of a bench cycle.
    pub async fn react<W: Write>(
        &mut self,
        index: usize,
        mut trace: Option<&mut Trace<W>>,
    ) -> Result<()> {
        let controller = self
            .controllers
            .get_mut(index)
            .with_context(|| format!("unknown outlet index {index}"))?;
        if let Some(Ok(sample)) = self.samples.get(index) {
            let was_faulted = controller.has_fault();
            let mut reading = sample.reading;
            if sample
                .valve_feedback_fresh(self.last_write_at[index])
                .contains(&false)
            {
                reading.valves_closed = false;
            }
            controller.step(TokioInstant::now().into_std(), self.supply, Some(reading));
            if let Some(trace) = trace.as_deref_mut()
                && !was_faulted
                && let OutletState::Faulted { reason, .. } = controller.state()
            {
                trace.event(&controller.config().id, "", Event::Trip, reason)?;
            }
        }
        self.apply_demand(index, trace, "", true).await
    }

    async fn apply_demand<W: Write>(
        &mut self,
        index: usize,
        trace: Option<&mut Trace<W>>,
        step: &str,
        force_stale_feedback: bool,
    ) -> Result<()> {
        let sample = self
            .samples
            .get(index)
            .and_then(|sample| sample.as_ref().ok());
        let mut feedback_fresh = sample
            .map(|sample| sample.valve_feedback_fresh(self.last_write_at[index]))
            .unwrap_or([true; 2]);
        let feedback = if force_stale_feedback && feedback_fresh.contains(&false) {
            feedback_fresh = [true; 2];
            None
        } else {
            sample.map(|sample| sample.valves)
        };
        let demand = self.controllers[index].demand();
        self.write_demand(index, demand, feedback, feedback_fresh, trace, step)
            .await
    }

    pub async fn reconcile_feedback<W: Write>(
        &mut self,
        index: usize,
        feedback: ValveFeedback,
        mut trace: Option<&mut Trace<W>>,
    ) -> Result<()> {
        let controller = self
            .controllers
            .get_mut(index)
            .with_context(|| format!("unknown outlet index {index}"))?;
        let was_faulted = controller.has_fault();
        let feedback_fresh = feedback.feedback_fresh(self.last_write_at[index]);
        update_closing_positions(&mut self.closing_edges[index], feedback, feedback_fresh);
        if let Some(Ok(sample)) = self.samples.get_mut(index) {
            sample.valves = sample.valves.merge_fresh(feedback, feedback_fresh);
            sample.reading.valves_closed =
                feedback_fresh.iter().all(|fresh| *fresh) && sample.valves.all_closed();
        }
        trip_on_valve_error(
            controller,
            feedback,
            feedback_fresh,
            TokioInstant::now().into_std(),
        );
        if let Some(trace) = trace.as_deref_mut()
            && !was_faulted
            && let OutletState::Faulted { reason, .. } = controller.state()
        {
            trace.event(&controller.config().id, "", Event::Trip, reason)?;
        }
        let demand = controller.demand();
        self.write_demand(index, demand, Some(feedback), feedback_fresh, trace, "")
            .await
    }

    async fn write_demand<W: Write>(
        &mut self,
        index: usize,
        demand: ValveDemand,
        feedback: Option<ValveFeedback>,
        feedback_fresh: [bool; 2],
        trace: Option<&mut Trace<W>>,
        step: &str,
    ) -> Result<()> {
        let outlet = self.controllers[index].config().id.clone();
        let application = match feedback {
            Some(feedback) => {
                self.io
                    .apply_valve_feedback(index, demand, feedback, feedback_fresh)
                    .await
            }
            None => {
                self.io
                    .apply_valves_with_freshness(index, demand, None, feedback_fresh)
                    .await
            }
        };
        match application {
            Ok(outcomes) => {
                let written_at = TokioInstant::now();
                for (channel, outcome) in outcomes.iter().enumerate() {
                    if *outcome != crate::modbus::TargetOutcome::Unchanged {
                        self.last_write_at[index][channel] = Some(written_at);
                    }
                }
                if let Some(trace) = trace {
                    for (channel, outcome) in outcomes.into_iter().enumerate() {
                        if let Some(event) = Event::for_target(outcome) {
                            trace.event(
                                &outlet,
                                step,
                                event,
                                &format!("channel={channel}; demand={demand:?}"),
                            )?;
                        }
                    }
                }
            }
            Err(error) => {
                let reason = format!("outlet valve write failed: {error:#}");
                self.controllers[index].trip(TokioInstant::now().into_std(), reason.clone());
                error!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "valve write failed; retrying closure"
                );
                let close_result = self.io.write_valves(index, ValveDemand::default()).await;
                self.last_write_at[index] = [Some(TokioInstant::now()); 2];
                if let Err(close_error) = close_result {
                    error!(
                        channel = index,
                        error = format_args!("{close_error:#}"),
                        "valve close write failed"
                    );
                }
                if let Some(trace) = trace {
                    trace.event(&outlet, step, Event::Trip, &reason)?;
                }
            }
        }
        Ok(())
    }

    pub async fn finish<W: Write>(
        &mut self,
        mut trace: Option<&mut Trace<W>>,
        result: Result<()>,
    ) -> Result<()> {
        let result = result.and_then(|()| match trace.as_deref_mut() {
            Some(trace) => trace.event("", "", Event::Closing, "service shutting down"),
            None => Ok(()),
        });
        let closures = join_all(
            self.progress
                .iter()
                .enumerate()
                .map(|(index, progress)| self.io.close_outlet(index, progress, SHUTDOWN_TIMEOUT)),
        )
        .await;
        let mut trace_result = Ok(());
        let mut failures = Vec::new();
        for (controller, closure) in self.controllers.iter_mut().zip(closures) {
            let (event, detail) = match closure {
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
                    warn!(outlet = %controller.config().id, error = format_args!("{error:#}"), "shutdown flow is unverified");
                    (Event::FlowUnverified, format!("{error:#}"))
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    failures.push(format!("{}: {detail}", controller.config().id));
                    controller.trip(
                        TokioInstant::now().into_std(),
                        format!("shutdown closure failed: {detail}"),
                    );
                    (Event::ClosureUnverified, detail)
                }
            };
            if let Some(trace) = trace.as_deref_mut() {
                trace_result =
                    trace_result.and(trace.event(&controller.config().id, "", event, &detail));
            }
        }
        let result = if failures.is_empty() {
            result
        } else {
            let detail = format!("shutdown closure unverified: {}", failures.join("; "));
            match result {
                Ok(()) => Err(anyhow::anyhow!(detail)),
                Err(error) => Err(error.context(detail)),
            }
        };
        match (result, trace_result) {
            (Err(error), Err(trace)) => {
                Err(error.context(format!("shutdown trace also failed: {trace:#}")))
            }
            (result, trace) => result.and(trace),
        }
    }
}

fn trip_on_valve_error(
    controller: &mut OutletController,
    valves: ValveFeedback,
    feedback_fresh: [bool; 2],
    now: Instant,
) {
    if !controller.has_fault()
        && let Some(status) = valves.statuses().enumerate().find_map(|(index, status)| {
            (feedback_fresh[index] && status.error != 0).then_some(status)
        })
    {
        warn!(
            outlet = %controller.config().id,
            unit = status.address,
            status = status.error,
            "outlet tripped on a valve error"
        );
        controller.trip(
            now,
            format!(
                "valve {} reports error status {}",
                status.address, status.error
            ),
        );
    }
}

fn observe_meters(
    progress: &mut [MeterProgress; 2],
    sample: &OutletSample,
    feedback_fresh: [bool; 2],
) -> [Option<bool>; 2] {
    use plestev_devices::a20::{DEAD_BAND, FULL_SCALE};

    let mut growth = [None; 2];
    let mut observe = |index: usize,
                       valve: plestev_devices::a20::Status,
                       meter: crate::modbus::TimedMeterReading| {
        if !feedback_fresh[index] {
            return;
        }
        let commanded_open = (DEAD_BAND + 1..=FULL_SCALE).contains(&valve.target)
            && valve.feedback > DEAD_BAND as i16;
        match progress[index].observe(meter.snapshot, commanded_open) {
            Ok(grew) => growth[index] = Some(grew),
            Err(()) => {
                warn!(
                    unit = meter.snapshot.address,
                    "meter clock or volume moved backwards; stopped flow cannot be verified"
                );
            }
        }
    };
    match (sample.valves, sample.meters) {
        (
            ValveFeedback::Mixing { hot, cold, .. },
            MeterFeedback::Mixing {
                hot: hot_meter,
                cold: cold_meter,
            },
        ) => {
            observe(0, hot, hot_meter);
            observe(1, cold, cold_meter);
        }
        (ValveFeedback::Clean { valve, .. }, MeterFeedback::Clean { meter }) => {
            observe(0, valve, meter)
        }
        _ => unreachable!("outlet sample valve and meter layouts match"),
    }
    growth
}

fn update_closing_positions(
    edges: &mut [ClosingEdge; 2],
    feedback: ValveFeedback,
    feedback_fresh: [bool; 2],
) {
    for (index, status) in feedback.statuses().enumerate() {
        if !feedback_fresh[index] {
            continue;
        }
        let edge = &mut edges[index];
        if !valid_valve_position(status) {
            edge.last_position = None;
            edge.closing = false;
            edge.no_growth_since = None;
            continue;
        }
        if status.target == 0 {
            if edge
                .last_position
                .is_some_and(|previous| status.feedback < previous)
            {
                edge.closing = true;
                edge.no_growth_since = None;
            }
        } else {
            edge.closing = false;
            edge.no_growth_since = None;
        }
        edge.last_position = Some(status.feedback);
    }
}

#[allow(clippy::too_many_arguments)]
fn record_closing_edges<W: Write>(
    edges: &mut [ClosingEdge; 2],
    progress: &[MeterProgress; 2],
    sample: &OutletSample,
    growth: [Option<bool>; 2],
    feedback_fresh: [bool; 2],
    outlet: &str,
    step: &str,
    mut trace: Option<&mut Trace<W>>,
) -> Result<()> {
    let mut record = |index: usize,
                      valve: plestev_devices::a20::Status,
                      meter: TimedMeterReading|
     -> Result<()> {
        let edge = &mut edges[index];
        if !edge.closing || !feedback_fresh[index] || !valid_valve_position(valve) {
            return Ok(());
        }
        match growth[index] {
            Some(true) => {
                edge.no_growth_since = None;
                if edge
                    .lowest_flowing
                    .is_none_or(|previous| valve.feedback < previous)
                {
                    edge.lowest_flowing = Some(valve.feedback);
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.event(
                            outlet,
                            step,
                            Event::ClosingEdgeFlowing,
                            &format!(
                                "channel={index}; feedback={}; lowest_flowing={:?}; highest_no_growth={:?}; measured_liters={}",
                                valve.feedback,
                                edge.lowest_flowing,
                                edge.highest_no_growth,
                                meter.snapshot.measured_liters
                            ),
                        )?;
                    }
                }
            }
            Some(false) if progress[index].can_verify_stopped_flow() => {
                let since = *edge.no_growth_since.get_or_insert(meter.received_at);
                if meter.received_at.saturating_duration_since(since) >= EDGE_NO_GROWTH_WINDOW
                    && edge
                        .highest_no_growth
                        .is_none_or(|previous| valve.feedback > previous)
                {
                    edge.highest_no_growth = Some(valve.feedback);
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.event(
                            outlet,
                            step,
                            Event::ClosingEdgeNoGrowth,
                            &format!(
                                "channel={index}; feedback={}; lowest_flowing={:?}; highest_no_growth={:?}; measured_liters={}",
                                valve.feedback,
                                edge.lowest_flowing,
                                edge.highest_no_growth,
                                meter.snapshot.measured_liters
                            ),
                        )?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    };
    match (sample.valves, sample.meters) {
        (
            ValveFeedback::Mixing { hot, cold, .. },
            MeterFeedback::Mixing {
                hot: hot_meter,
                cold: cold_meter,
            },
        ) => {
            record(0, hot, hot_meter)?;
            record(1, cold, cold_meter)?;
        }
        (ValveFeedback::Clean { valve, .. }, MeterFeedback::Clean { meter }) => {
            record(0, valve, meter)?;
        }
        _ => unreachable!("outlet sample valve and meter layouts match"),
    }
    Ok(())
}

fn valid_valve_position(status: plestev_devices::a20::Status) -> bool {
    status.error == 0
        && (0..=i32::from(plestev_devices::a20::FULL_SCALE)).contains(&i32::from(status.feedback))
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::{Arc, Mutex},
    };

    use plestev_devices::a20;

    use super::*;
    use crate::{
        config::{OutletKind, PhysicalBranch},
        installation::Mode,
        modbus::{Bus, IO_TIMEOUT},
    };

    fn config() -> ServiceConfig {
        ServiceConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml"))
            .unwrap()
    }

    fn start(runner: &mut OutletRunner, index: usize) {
        runner
            .start_outlet(index, TokioInstant::now().into_std(), true)
            .unwrap();
    }

    #[derive(Clone)]
    struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for TraceBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn meter_snapshot(measured_liters: f64, timestamp: u32) -> plestev_devices::k24::Snapshot {
        plestev_devices::k24::Snapshot {
            address: 50,
            baud_rate: 9_600,
            product_info: 0,
            hardware_info: 0,
            software_info: 0,
            measured_liters,
            shift_total: 0,
            total_liters: measured_liters,
            average_flow: 0,
            unit: 3,
            coefficient: 0,
            correction_pulse: 0,
            timestamp,
            flow_lpm: 0.0,
        }
    }

    fn clean_sample(
        position: i16,
        measured_liters: f64,
        received_at: TokioInstant,
    ) -> OutletSample {
        OutletSample {
            reading: OutletReading::default(),
            valves: ValveFeedback::Clean {
                valve: a20::Status {
                    address: 70,
                    target: 0,
                    error: 0,
                    feedback: position,
                },
                received_at,
            },
            meters: MeterFeedback::Clean {
                meter: TimedMeterReading {
                    snapshot: meter_snapshot(measured_liters, 1),
                    received_at,
                },
            },
            probe: None,
        }
    }

    fn proven_meter_progress() -> MeterProgress {
        let mut progress = MeterProgress::default();
        progress.observe(meter_snapshot(1.0, 1), true).unwrap();
        progress.observe(meter_snapshot(1.01, 2), true).unwrap();
        progress
    }

    #[tokio::test]
    async fn sample_poller_delivers_samples_and_joins_on_shutdown() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut poller = SamplePoller::spawn(adapter.reader());

        let samples = loop {
            match poller.recv().await.unwrap() {
                SampleUpdate::ValveFeedback { .. } => {}
                SampleUpdate::Samples(samples) => break samples,
            }
        };
        assert_eq!(samples.len(), config.outlets.len());
        assert!(samples.iter().all(Result::is_ok));
        poller.stop().await.unwrap();
    }

    #[test]
    fn closing_edge_requires_sustained_no_growth_from_a_reliable_meter() {
        let now = TokioInstant::now();
        let mut edges: [ClosingEdge; 2] = Default::default();
        let mut progress = [proven_meter_progress(), MeterProgress::default()];
        update_closing_positions(&mut edges, clean_sample(300, 1.01, now).valves, [true; 2]);
        update_closing_positions(&mut edges, clean_sample(290, 1.01, now).valves, [true; 2]);
        assert!(edges[0].closing);

        record_closing_edges(
            &mut edges,
            &progress,
            &clean_sample(280, 1.01, now),
            [Some(false), None],
            [true; 2],
            "clean",
            "",
            None::<&mut Trace<Vec<u8>>>,
        )
        .unwrap();
        assert_eq!(edges[0].highest_no_growth, None);

        let output = Arc::new(Mutex::new(Vec::new()));
        let mut trace = Trace::new(TraceBuffer(output.clone())).unwrap();
        record_closing_edges(
            &mut edges,
            &progress,
            &clean_sample(
                270,
                1.01,
                now + EDGE_NO_GROWTH_WINDOW - Duration::from_millis(1),
            ),
            [Some(false), None],
            [true; 2],
            "clean",
            "",
            None::<&mut Trace<Vec<u8>>>,
        )
        .unwrap();
        assert_eq!(edges[0].highest_no_growth, None);

        record_closing_edges(
            &mut edges,
            &progress,
            &clean_sample(260, 1.01, now + EDGE_NO_GROWTH_WINDOW),
            [Some(false), None],
            [true; 2],
            "clean",
            "",
            Some(&mut trace),
        )
        .unwrap();
        assert_eq!(edges[0].highest_no_growth, Some(260));
        assert!(
            String::from_utf8(output.lock().unwrap().clone())
                .unwrap()
                .contains("closing_edge_no_growth")
        );

        progress[0] = MeterProgress::default();
        edges[0].highest_no_growth = None;
        edges[0].no_growth_since = None;
        record_closing_edges(
            &mut edges,
            &progress,
            &clean_sample(250, 1.01, now),
            [Some(false), None],
            [true; 2],
            "clean",
            "",
            None::<&mut Trace<Vec<u8>>>,
        )
        .unwrap();
        assert_eq!(edges[0].highest_no_growth, None);
    }

    #[test]
    fn closing_edge_records_flowing_bound_without_changing_valve_feedback() {
        let now = TokioInstant::now();
        let mut edges: [ClosingEdge; 2] = Default::default();
        update_closing_positions(&mut edges, clean_sample(300, 1.0, now).valves, [true; 2]);
        update_closing_positions(&mut edges, clean_sample(290, 1.0, now).valves, [true; 2]);

        let sample = clean_sample(280, 1.01, now);
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut trace = Trace::new(TraceBuffer(output.clone())).unwrap();
        record_closing_edges(
            &mut edges,
            &[MeterProgress::default(), MeterProgress::default()],
            &sample,
            [Some(true), None],
            [true; 2],
            "clean",
            "",
            Some(&mut trace),
        )
        .unwrap();

        assert_eq!(edges[0].lowest_flowing, Some(280));
        assert!(
            String::from_utf8(output.lock().unwrap().clone())
                .unwrap()
                .contains("closing_edge_flowing")
        );
        let ValveFeedback::Clean { valve, .. } = sample.valves else {
            panic!("expected clean valve feedback");
        };
        assert_eq!(valve.feedback, 280);
    }

    #[tokio::test]
    async fn valve_feedback_is_reconciled_before_the_sensor_sample_arrives() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        start(&mut runner, 0);
        let demand = runner.controllers()[0].demand();
        let mut poller = SamplePoller::spawn(runner.io.reader());

        let Some(SampleUpdate::ValveFeedback { index, feedback }) = poller.recv().await else {
            panic!("poller did not publish valve feedback first");
        };
        runner
            .reconcile_feedback(index, feedback, None::<&mut Trace<Vec<u8>>>)
            .await
            .unwrap();
        let samples = loop {
            match poller.recv().await.unwrap() {
                SampleUpdate::ValveFeedback { .. } => {}
                SampleUpdate::Samples(samples) => break samples,
            }
        };
        let stale = samples[0].as_ref().unwrap();
        assert_eq!(
            stale.valve_feedback_fresh(runner.last_write_at[0]),
            [true, false]
        );
        runner
            .ingest(samples, None::<&mut Trace<Vec<u8>>>)
            .await
            .unwrap();
        assert!(!runner.samples()[0].as_ref().unwrap().reading.valves_closed);
        poller.stop().await.unwrap();

        let readback = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = readback[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!(hot.target, 0);
        assert_eq!(
            cold.target,
            a20::encode_per_mille(demand.cold_per_mille).unwrap()
        );
    }

    #[tokio::test]
    async fn stale_feedback_cannot_confirm_closed_valves_for_start() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let valve = runner.samples()[0]
            .as_ref()
            .unwrap()
            .valves
            .statuses()
            .next()
            .unwrap()
            .address;
        runner.last_write_at[0][0] = Some(TokioInstant::now() + Duration::from_secs(1));

        assert!(!runner.reading(0).unwrap().valves_closed);
        let error = runner
            .start_outlet(0, TokioInstant::now().into_std(), true)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<CommandError>(),
            Some(&CommandError::ValveFeedbackStale(valve))
        );
    }

    #[tokio::test]
    async fn repeated_read_failures_fault_only_their_outlet_and_send_zero() {
        let mut config = config();
        let mut valve = config.valves[0].clone();
        valve.id = "test-valve".into();
        valve.unit = 90;
        let mut meter = config.flowmeters[0].clone();
        meter.id = "test-meter".into();
        meter.unit = 91;
        let branch = PhysicalBranch {
            id: "test-branch".into(),
            valve: valve.id.clone(),
            flowmeter: Some(meter.id.clone()),
            calibration_limits: Default::default(),
        };
        let mut clean = config.outlets[0].clone();
        clean.id = "clean".into();
        clean.kind = OutletKind::Clean {
            branch: branch.id.clone(),
        };
        config.valves.push(valve);
        config.flowmeters.push(meter);
        config.branches.push(branch);
        config.outlets.push(clean);
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let index = runner.controllers().len() - 1;
        start(&mut runner, 0);
        start(&mut runner, index);
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        assert!(runner.controllers()[0].demand().cold_per_mille > 0);
        let meter = &config.flowmeters[0];
        runner
            .io
            .simulator()
            .unwrap()
            .leave_flowmeter_reads_unanswered(&meter.gateway, meter.unit, 3)
            .unwrap();

        let held = runner.controllers()[0].demand();
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        assert!(runner.samples()[0].is_err());
        assert!(!runner.controllers()[0].has_fault());
        assert_eq!(runner.controllers()[0].demand(), held);
        for _ in 0..2 {
            tokio::time::sleep(MAX_READ_BACKOFF).await;
            runner.cycle::<Vec<u8>>(None).await.unwrap();
        }
        assert!(runner.samples()[0].is_err());
        assert!(runner.controllers()[0].has_fault());
        assert_eq!(runner.controllers()[0].demand(), ValveDemand::default());
        assert!(matches!(
            runner.controllers()[index].state(),
            OutletState::Regulating
        ));
        let samples = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = samples[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!((hot.target, cold.target), (0, 0));
    }

    #[tokio::test]
    async fn a_command_reaches_the_valves_without_waiting_for_a_cycle() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        start(&mut runner, 0);
        runner.react::<Vec<u8>>(0, None).await.unwrap();

        let samples = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = samples[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        let demand = runner.controllers()[0].demand();
        assert!(demand.cold_per_mille > 0);
        assert_eq!(
            (hot.target, cold.target),
            (0, a20::encode_per_mille(demand.cold_per_mille).unwrap())
        );

        runner
            .controller(0)
            .unwrap()
            .stop(TokioInstant::now().into_std());
        runner.react::<Vec<u8>>(0, None).await.unwrap();
        let stopped = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = stopped[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!((hot.target, cold.target), (0, 0));
    }

    #[tokio::test]
    async fn start_during_stopping_resumes_before_closed_feedback() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        start(&mut runner, 0);
        runner.react::<Vec<u8>>(0, None).await.unwrap();
        crate::advance_test_time(Duration::from_secs(3)).await;
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        runner
            .controller(0)
            .unwrap()
            .stop(TokioInstant::now().into_std());
        runner.react::<Vec<u8>>(0, None).await.unwrap();
        crate::advance_test_time(Duration::from_millis(100)).await;
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        assert_eq!(runner.controllers()[0].state_name(), "stopping");
        assert!(!runner.samples()[0].as_ref().unwrap().reading.valves_closed);

        runner
            .start_outlet(0, TokioInstant::now().into_std(), true)
            .unwrap();
        assert_eq!(runner.controllers()[0].state_name(), "proving_cold_flow");
        assert_eq!(runner.controllers()[0].demand().hot_per_mille, 0);
        assert!(runner.controllers()[0].demand().cold_per_mille > 0);
    }

    #[tokio::test]
    async fn valve_error_latches_a_fault_and_blocks_reset_until_closed_readback() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let valve = &config
            .valves
            .iter()
            .find(|valve| valve.id == "valve-71")
            .unwrap();
        let endpoint = runner.simulator().unwrap().address(&valve.gateway).unwrap();
        let mut bus = Bus::new_simulated(endpoint, IO_TIMEOUT);
        start(&mut runner, 0);
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        bus.write_registers(valve.unit, a20::ERROR_STATUS, &[1])
            .await
            .unwrap();

        runner.cycle::<Vec<u8>>(None).await.unwrap();
        assert!(runner.controllers()[0].has_fault());
        assert_eq!(runner.controllers()[0].demand(), ValveDemand::default());
        assert_eq!(bus.read_valve(valve.unit).await.unwrap().target, 0);
        let error = runner.reset_outlet(0).unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&CommandError::ValveFeedbackStale(u16::from(valve.unit)))
        );

        bus.write_registers(valve.unit, a20::ERROR_STATUS, &[0])
            .await
            .unwrap();
        crate::advance_test_time(Duration::from_secs(2)).await;
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        assert!(runner.controllers()[0].has_fault());
        runner.reset_outlet(0).unwrap();
        assert!(matches!(runner.controllers()[0].state(), OutletState::Off));
        start(&mut runner, 0);
        assert_eq!(runner.controllers()[0].demand().hot_per_mille, 0);
    }

    #[tokio::test]
    async fn a_trace_failure_during_motion_cannot_prevent_emergency_zero_writes() {
        struct FailedFlush(bool);
        impl Write for FailedFlush {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if std::mem::replace(&mut self.0, true) {
                    Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
                } else {
                    Ok(())
                }
            }
        }
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        start(&mut runner, 0);
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        let sample = runner.io.read_all().await;
        let ValveFeedback::Mixing { cold, .. } = sample[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert!(cold.target > 0);
        let mut trace = Trace::new(FailedFlush(false)).unwrap();

        let result = runner.cycle(Some(&mut trace)).await;
        let error = runner.finish(Some(&mut trace), result).await.unwrap_err();

        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::StorageFull
        );
        let sample = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = sample[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!((hot.target, cold.target), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_from_idle_installs_zero_but_does_not_claim_flow_proof() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let mut bytes = Vec::new();
        let mut trace = Trace::new(&mut bytes).unwrap();
        runner.finish(Some(&mut trace), Ok(())).await.unwrap();
        let trace = String::from_utf8(bytes).unwrap();
        assert!(trace.contains(",flow_unverified,"));
        assert!(!trace.contains(",closed_verified,"));
    }
}
