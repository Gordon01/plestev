mod closing;
mod park_watch;

use std::{
    collections::HashMap,
    io::Write,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use futures_util::future::join_all;
use plestev_devices::a20;
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant as TokioInstant, sleep},
};
use tracing::{error, info, warn};

use self::{
    closing::{ClosingEdges, StopEvidence, StopTracker},
    park_watch::{ParkWatch, Verdict},
};
use crate::{
    config::ServiceConfig,
    controller::{
        CommandError, OutletController, OutletReading, OutletState, SupplyReading, ValveDemand,
    },
    device_io::{CloseError, valve_at_rest},
    meter_progress::MeterProgress,
    modbus::{
        MeterFeedback, ModbusAdapter, ModbusReader, OutletSample, ReadError, SampleUpdate,
        TimedMeterReading, ValveFeedback,
    },
    parking::{ParkingStore, TRUSTED_FLAT},
    trace::{Event, Trace},
};

const STOPPED_FLOW_LPM: f64 = 0.1;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const READ_BACKOFF: Duration = Duration::from_millis(250);
const MAX_READ_BACKOFF: Duration = Duration::from_secs(1);
const SAMPLE_PERIOD: Duration = Duration::from_millis(100);
pub type OutletSamples = Vec<Result<OutletSample, ReadError>>;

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
    closing_edges: Vec<ClosingEdges>,
    stops: Vec<StopTracker>,
    parking: ParkingStore,
    park_watches: Vec<[ParkWatch; 2]>,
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
            stops: (0..config.outlets.len())
                .map(|_| StopTracker::default())
                .collect(),
            parking: ParkingStore::default(),
            park_watches: (0..config.outlets.len())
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

    /// Parks valves at learned positions after normal Stops and learns from what follows.
    pub fn use_parking(&mut self, parking: ParkingStore) {
        self.parking = parking;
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
        self.closing_edges[index] = Default::default();
        self.stops[index] = StopTracker::default();
        Ok(())
    }

    pub fn reset_outlet(&mut self, index: usize) -> Result<()> {
        let reading = self.closed_valve_reading(index)?;
        let supply = self.supply.unwrap_or_default();
        self.controller(index)?.reset_fault(supply, reading)?;
        self.closing_edges[index] = Default::default();
        self.stops[index] = StopTracker::default();
        Ok(())
    }

    pub fn samples(&self) -> &[Result<OutletSample, ReadError>] {
        &self.samples
    }

    pub(crate) fn stop_diagnostic(&self, index: usize) -> &'static str {
        match self.controllers[index].state() {
            OutletState::ProvingColdFlow | OutletState::Regulating => "open",
            _ => self.stops[index].current(TokioInstant::now()).label(),
        }
    }

    pub fn reading(&self, index: usize) -> Result<OutletReading> {
        let sample = self.sample(index)?;
        let mut reading = sample.reading;
        reading.valves_at_rest = rest_reached(
            sample,
            self.controllers[index].rest_targets(),
            self.last_write_at[index],
        );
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
        if let Some((valve, _)) = sample
            .valves
            .statuses()
            .zip(self.controllers[index].rest_targets())
            .find(|&(status, rest)| !valve_at_rest(status, rest))
        {
            return Err(CommandError::ValveNotAtRest(valve.address).into());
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
            if let Ok(sample) = sample {
                sample.reading.valves_at_rest = rest_reached(
                    sample,
                    self.controllers[index].rest_targets(),
                    self.last_write_at[index],
                );
            }
        }
        let tokio_now = TokioInstant::now();
        let now = tokio_now.into_std();
        let wall_clock = SystemTime::now();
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
            let was_stopping = matches!(controller.state(), OutletState::Stopping);
            let progress = &mut self.progress[index];
            let stop = &mut self.stops[index];
            let previous_stop_evidence = stop.evidence;
            stop.sync_request(controller.stop_request(), progress);
            if let Err(error) = sample {
                warn!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "outlet sensor read failed; holding valve targets"
                );
            } else if let Ok(sample) = sample {
                let feedback_fresh = sample.valve_feedback_fresh(self.last_write_at[index]);
                observe_meters(progress, sample, feedback_fresh);
                trip_on_valve_error(controller, sample.valves, feedback_fresh, now);
            }
            controller.set_park([0, 1].map(|channel| {
                if progress[channel].can_verify_stopped_flow() {
                    self.parking.position(index, channel, wall_clock)
                } else {
                    0
                }
            }));
            let reading = sample.as_ref().ok().map(|sample| sample.reading);
            controller.step(now, self.supply, reading);
            stop.sync_request(controller.stop_request(), progress);
            let outlet = controller.config().id.clone();
            let evidence = self.closing_edges[index].observe(
                was_stopping,
                controller.state(),
                sample.as_ref().ok(),
                self.last_write_at[index],
                progress,
                controller.rest_targets(),
            );
            for (channel, evidence) in evidence.iter().enumerate() {
                let Some(evidence) = evidence else { continue };
                match self.parking.record_stop(
                    index,
                    channel,
                    evidence.candidate_per_mille,
                    wall_clock,
                ) {
                    Ok(true) => info!(
                        outlet,
                        valve = evidence.valve,
                        candidate_per_mille = evidence.candidate_per_mille,
                        "learned a closing-edge candidate for parking"
                    ),
                    Ok(false) => {}
                    Err(error) => warn!(
                        error = format_args!("{error:#}"),
                        "could not save a learned parking candidate; control continues"
                    ),
                }
            }
            let verdicts = self.park_watches[index]
                .iter_mut()
                .zip(parking_branches(sample.as_ref().ok()))
                .enumerate()
                .map(|(channel, (watch, branch))| {
                    watch.observe(
                        tokio_now,
                        controller.rest_targets()[channel],
                        branch,
                        branch.is_none_or(|branch| {
                            self.last_write_at[index][channel].is_none_or(|at| {
                                at <= branch.valve_at && at <= branch.meter.received_at
                            })
                        }),
                        progress[channel].can_verify_stopped_flow(),
                    )
                })
                .collect::<Vec<_>>();
            let mut park_events = Vec::new();
            for (channel, verdict) in verdicts.into_iter().enumerate() {
                let Some(verdict) = verdict else { continue };
                park_events.push(settle_parking(
                    controller,
                    &mut self.parking,
                    index,
                    channel,
                    verdict,
                    wall_clock,
                ));
            }
            stop.observe(
                sample.as_ref().ok(),
                self.last_write_at[index],
                progress,
                controller.rest_targets(),
            );
            if let Some(trace) = trace.as_deref_mut() {
                let outlet = &outlet;
                match sample {
                    Ok(sample) => trace.sample(outlet, step, sample, &[])?,
                    Err(error) => {
                        trace.event(outlet, step, Event::ReadFailed, &format!("{error:#}"))?;
                    }
                }
                if !was_faulted && let OutletState::Faulted { reason, .. } = controller.state() {
                    trace.event(outlet, step, Event::Trip, reason)?;
                }
                trace_stop_evidence(trace, outlet, step, previous_stop_evidence, stop.evidence)?;
                for (index, evidence) in evidence.into_iter().enumerate() {
                    if let Some(evidence) = evidence {
                        trace.event(
                            outlet,
                            step,
                            Event::ClosingEdgeCandidate,
                            &format!(
                                "channel={index}; valve={}; tail_feedback={}; candidate_per_mille={}; flat_s={:.3}",
                                evidence.valve,
                                evidence.tail_feedback,
                                evidence.candidate_per_mille,
                                evidence.flat_for.as_secs_f64(),
                            ),
                        )?;
                    }
                }
                for (event, detail) in &park_events {
                    trace.event(outlet, step, *event, detail)?;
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
            reading.valves_at_rest =
                rest_reached(sample, controller.rest_targets(), self.last_write_at[index]);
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
        if let Some(Ok(sample)) = self.samples.get_mut(index) {
            sample.valves = sample.valves.merge_fresh(feedback, feedback_fresh);
            sample.reading.valves_at_rest = feedback_fresh.iter().all(|fresh| *fresh)
                && sample.valves.at_rest(controller.rest_targets());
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
        mut trace: Option<&mut Trace<W>>,
        step: &str,
    ) -> Result<()> {
        let controller = &self.controllers[index];
        let outlet = controller.config().id.clone();
        let stop = &mut self.stops[index];
        let previous_stop_evidence = stop.evidence;
        stop.sync_request(controller.stop_request(), &self.progress[index]);
        let rest = controller.rest_targets();
        if feedback.is_some_and(|feedback| {
            feedback.statuses().enumerate().any(|(channel, status)| {
                feedback_fresh[channel] && !valve_at_rest(status, rest[channel])
            })
        }) {
            stop.invalidate();
        }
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
                        stop.invalidate();
                    }
                }
                if let Some(trace) = trace.as_deref_mut() {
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
                stop.sync_request(
                    self.controllers[index].stop_request(),
                    &self.progress[index],
                );
                stop.invalidate();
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
                if let Some(trace) = trace.as_deref_mut() {
                    trace.event(&outlet, step, Event::Trip, &reason)?;
                }
            }
        }
        if let Some(trace) = trace {
            trace_stop_evidence(trace, &outlet, step, previous_stop_evidence, stop.evidence)?;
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
                Ok(()) if controller.stop_request().is_some_and(|request| request.meter_fault) => (
                    Event::FlowUnverified,
                    "valves report closed and meters report stopped, but a meter fault was recorded".to_owned(),
                ),
                Ok(()) => (
                    Event::ClosedVerified,
                    "valves report closed; meter volume supports stopped flow".to_owned(),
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

fn trace_stop_evidence<W: Write>(
    trace: &mut Trace<W>,
    outlet: &str,
    step: &str,
    previous: StopEvidence,
    current: StopEvidence,
) -> Result<()> {
    if current != previous {
        trace.event(outlet, step, Event::StopEvidence, current.label())?;
    }
    Ok(())
}

fn rest_reached(
    sample: &OutletSample,
    rest: [u16; 2],
    last_write: [Option<TokioInstant>; 2],
) -> bool {
    !sample.valve_feedback_fresh(last_write).contains(&false) && sample.valves.at_rest(rest)
}

/// Each channel's branch sample, or `None` when the outlet read failed.
fn parking_branches(sample: Option<&OutletSample>) -> [Option<BranchSample>; 2] {
    let mut branches = [None, None];
    if let Some(sample) = sample {
        for (channel, branch) in branch_samples(sample).enumerate() {
            branches[channel] = Some(branch);
        }
    }
    branches
}

/// Acts on what a parked channel's meter showed and returns the trace event for it.
fn settle_parking(
    controller: &mut OutletController,
    parking: &mut ParkingStore,
    index: usize,
    channel: usize,
    verdict: Verdict,
    now: SystemTime,
) -> (Event, String) {
    let outlet = controller.config().id.clone();
    match verdict {
        Verdict::Leak {
            parked_per_mille,
            grew_liters,
            flow_lpm,
        } => {
            controller.release_park(channel);
            let lowered = parking
                .record_leak(index, channel, parked_per_mille, now)
                .unwrap_or_else(|error| {
                    warn!(
                        error = format_args!("{error:#}"),
                        "could not save a lowered parking position; control continues"
                    );
                    0
                });
            warn!(
                outlet,
                channel,
                parked_per_mille,
                lowered_per_mille = lowered,
                grew_liters,
                flow_lpm,
                "parked valve passed water; closing it and lowering its parking position"
            );
            (
                Event::ParkLeak,
                format!(
                    "channel={channel}; parked_per_mille={parked_per_mille}; lowered_per_mille={lowered}; grew_l={grew_liters:.4}; flow_lpm={flow_lpm:.2}"
                ),
            )
        }
        Verdict::Unverified => {
            controller.release_park(channel);
            warn!(
                outlet,
                channel, "meter can no longer watch the parked valve; closing it"
            );
            (Event::ParkReleased, format!("channel={channel}"))
        }
        Verdict::Held {
            parked_per_mille,
            flat_for,
        } => {
            let flat_s = parking
                .record_flat(index, channel, parked_per_mille, flat_for, now)
                .unwrap_or_else(|error| {
                    warn!(
                        error = format_args!("{error:#}"),
                        "could not save parked flat time; control continues"
                    );
                    0
                });
            let trusted = flat_s >= TRUSTED_FLAT.as_secs();
            info!(
                outlet,
                channel,
                parked_per_mille,
                credited_s = flat_for.as_secs(),
                flat_s,
                trusted,
                "parked valve held with flat meters"
            );
            (
                Event::ParkHeld,
                format!(
                    "channel={channel}; parked_per_mille={parked_per_mille}; credited_s={:.1}; flat_s={flat_s}; trusted={trusted}",
                    flat_for.as_secs_f64()
                ),
            )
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
) {
    use plestev_devices::a20::{DEAD_BAND, FULL_SCALE};

    for (index, BranchSample { valve, meter, .. }) in branch_samples(sample).enumerate() {
        if !feedback_fresh[index] {
            continue;
        }
        let commanded_open = (DEAD_BAND + 1..=FULL_SCALE).contains(&valve.target)
            && valve.feedback > DEAD_BAND as i16;
        if progress[index]
            .observe(meter.snapshot, commanded_open)
            .is_err()
        {
            warn!(
                unit = meter.snapshot.address,
                "meter clock or volume moved backwards; stopped flow cannot be verified"
            );
        }
    }
}

#[derive(Clone, Copy)]
struct BranchSample {
    valve: a20::Status,
    valve_at: TokioInstant,
    meter: TimedMeterReading,
}

fn branch_samples(sample: &OutletSample) -> impl Iterator<Item = BranchSample> {
    let branch = |valve, valve_at, meter| {
        Some(BranchSample {
            valve,
            valve_at,
            meter,
        })
    };
    match (sample.valves, sample.meters) {
        (
            ValveFeedback::Mixing {
                hot,
                cold,
                received_at,
            },
            MeterFeedback::Mixing {
                hot: hot_meter,
                cold: cold_meter,
            },
        ) => [
            branch(hot, received_at[0], hot_meter),
            branch(cold, received_at[1], cold_meter),
        ],
        (ValveFeedback::Clean { valve, received_at }, MeterFeedback::Clean { meter }) => {
            [branch(valve, received_at, meter), None]
        }
        _ => unreachable!("outlet sample valve and meter layouts match"),
    }
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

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

    fn proven_meter_progress() -> MeterProgress {
        let mut progress = MeterProgress::default();
        progress.observe(meter_snapshot(1.0, 1), true).unwrap();
        progress.observe(meter_snapshot(1.01, 2), true).unwrap();
        progress
    }

    fn closing_sample(
        mut sample: OutletSample,
        now: TokioInstant,
        clock: u32,
        positions: [i16; 2],
        volumes: [f64; 2],
    ) -> OutletSample {
        let ValveFeedback::Mixing {
            mut hot, mut cold, ..
        } = sample.valves
        else {
            panic!("expected mixing feedback");
        };
        hot.target = 0;
        cold.target = 0;
        hot.feedback = positions[0];
        cold.feedback = positions[1];
        sample.valves = ValveFeedback::Mixing {
            hot,
            cold,
            received_at: [now - Duration::from_millis(100); 2],
        };
        sample.meters = MeterFeedback::Mixing {
            hot: TimedMeterReading {
                snapshot: meter_snapshot(volumes[0], clock),
                received_at: now,
            },
            cold: TimedMeterReading {
                snapshot: meter_snapshot(volumes[1], clock),
                received_at: now,
            },
        };
        sample.reading.valves_at_rest = sample.valves.all_closed();
        sample.reading.hot_measured_liters = Some(volumes[0]);
        sample.reading.cold_measured_liters = Some(volumes[1]);
        sample
    }

    #[tokio::test(start_paused = true)]
    async fn normal_stop_learns_separate_candidates_without_changing_zero_demands() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let template = *runner.samples()[0].as_ref().unwrap();
        start(&mut runner, 0);
        runner
            .controller(0)
            .unwrap()
            .stop(TokioInstant::now().into_std());
        runner.progress[0] = [proven_meter_progress(), proven_meter_progress()];
        let mut output = Vec::new();
        let mut trace = Trace::new(&mut output).unwrap();

        for (index, positions) in [
            [2500, 1900],
            [1600, 1100],
            [1200, 600],
            [700, -8],
            [-8, -16],
        ]
        .into_iter()
        .chain(std::iter::repeat_n([-16, -8], 5))
        .enumerate()
        {
            tokio::time::advance(Duration::from_secs(1)).await;
            let liters = if index == 0 { 1.02 } else { 1.05 };
            let sample = closing_sample(
                template,
                TokioInstant::now(),
                index as u32 + 3,
                positions,
                [liters; 2],
            );
            runner
                .ingest(vec![Ok(sample)], Some(&mut trace))
                .await
                .unwrap();
            assert_eq!(runner.controllers()[0].demand(), ValveDemand::default());
        }
        assert!(matches!(runner.controllers()[0].state(), OutletState::Off));
        let csv = String::from_utf8(output).unwrap();
        let candidates = csv
            .lines()
            .filter(|row| row.contains(",closing_edge_candidate,"))
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates[0]
                .contains("valve=70; tail_feedback=1200; candidate_per_mille=90; flat_s=5.000")
        );
        assert!(
            candidates[1]
                .contains("valve=71; tail_feedback=600; candidate_per_mille=30; flat_s=5.000")
        );
    }

    #[test]
    fn closing_evidence_does_not_cross_interrupted_samples() {
        #[derive(Debug)]
        enum Interruption {
            MissingSample,
            StaleFeedback,
            WriteBetweenSamples,
        }

        let baseline = TokioInstant::now();
        let template = OutletSample {
            valves: ValveFeedback::Mixing {
                hot: a20::Status {
                    address: 70,
                    target: 0,
                    error: 0,
                    feedback: 0,
                },
                cold: a20::Status {
                    address: 71,
                    target: 0,
                    error: 0,
                    feedback: 0,
                },
                received_at: [baseline; 2],
            },
            meters: MeterFeedback::Mixing {
                hot: TimedMeterReading {
                    snapshot: meter_snapshot(1.0, 1),
                    received_at: baseline,
                },
                cold: TimedMeterReading {
                    snapshot: meter_snapshot(1.0, 1),
                    received_at: baseline,
                },
            },
            reading: OutletReading::default(),
            probe: None,
        };
        let progress = [proven_meter_progress(), proven_meter_progress()];
        for interruption in [
            Interruption::MissingSample,
            Interruption::StaleFeedback,
            Interruption::WriteBetweenSamples,
        ] {
            let mut edges = ClosingEdges::default();
            let mut last_write = [None; 2];
            for second in 0..=9 {
                let now = baseline + Duration::from_secs(second);
                let position = match second {
                    0 => 2000,
                    1 => 1400,
                    2 => 1000,
                    3 => 600,
                    _ => -8,
                };
                let sample = closing_sample(
                    template,
                    now,
                    second as u32,
                    [position; 2],
                    [if second == 0 { 1.0 } else { 1.01 }; 2],
                );
                let mut sample = Some(&sample);
                if second == 2 {
                    match interruption {
                        Interruption::MissingSample => sample = None,
                        Interruption::StaleFeedback => last_write = [Some(now); 2],
                        Interruption::WriteBetweenSamples => {
                            last_write = [Some(now - Duration::from_millis(500)); 2];
                        }
                    }
                }
                let result = edges.observe(
                    second <= 4,
                    if second < 4 {
                        &OutletState::Stopping
                    } else {
                        &OutletState::Off
                    },
                    sample,
                    last_write,
                    &progress,
                    [0; 2],
                );
                assert!(
                    result.iter().all(Option::is_none),
                    "{interruption:?} at sample {second}"
                );
            }
        }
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
        assert!(!runner.samples()[0].as_ref().unwrap().reading.valves_at_rest);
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

        assert!(!runner.reading(0).unwrap().valves_at_rest);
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
        assert!(!runner.samples()[0].as_ref().unwrap().reading.valves_at_rest);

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

    async fn run_for(runner: &mut OutletRunner, duration: Duration) {
        let step = Duration::from_millis(250);
        let mut elapsed = Duration::ZERO;
        while elapsed < duration {
            crate::advance_test_time(step).await;
            runner.cycle::<Vec<u8>>(None).await.unwrap();
            elapsed += step;
        }
    }

    #[tokio::test]
    async fn stop_resends_an_unset_target_after_a_seeded_wet_restart() {
        let config = config();
        let cold = config.valves.iter().find(|valve| valve.unit == 71).unwrap();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        start(&mut runner, 0);
        run_for(&mut runner, Duration::from_secs(15)).await;
        assert_eq!(runner.controllers()[0].state_name(), "regulating");
        runner
            .simulator()
            .unwrap()
            .use_wet_valve_restarts(&cold.gateway, cold.unit, 2)
            .unwrap();
        let mut bytes = Vec::new();
        let mut trace = Trace::new(&mut bytes).unwrap();

        runner
            .controller(0)
            .unwrap()
            .stop(TokioInstant::now().into_std());
        runner.react(0, Some(&mut trace)).await.unwrap();
        for _ in 0..80 {
            crate::advance_test_time(Duration::from_millis(250)).await;
            runner.cycle(Some(&mut trace)).await.unwrap();
        }

        let trace = String::from_utf8(bytes).unwrap();
        let resend = trace
            .lines()
            .position(|line| line.contains(",target_resent,") && line.contains("channel=1"))
            .unwrap();
        let supported = trace
            .lines()
            .position(|line| {
                line.contains(",stop_evidence,")
                    && line.contains("meter volume supports stopped flow")
            })
            .unwrap();
        assert!(resend < supported);
        assert_eq!(runner.controllers()[0].state_name(), "off");
        assert_eq!(
            runner.stop_diagnostic(0),
            StopEvidence::VolumeSupported.label()
        );
        assert_eq!(valve_targets(&runner.io.read_all().await), (0, 0));
    }

    #[tokio::test]
    async fn faulted_stop_distinguishes_healthy_counters_from_a_detected_dropout() {
        for jammed in [false, true] {
            let config = config();
            let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
                .await
                .unwrap();
            let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
            start(&mut runner, 0);
            run_for(&mut runner, Duration::from_secs(15)).await;
            assert!(
                runner.progress[0]
                    .iter()
                    .all(MeterProgress::can_verify_stopped_flow)
            );
            if jammed {
                let meter = config
                    .flowmeters
                    .iter()
                    .find(|meter| meter.unit == 51)
                    .unwrap();
                runner
                    .simulator()
                    .unwrap()
                    .drop_out_flowmeter(&meter.gateway, meter.unit, 30.0)
                    .unwrap();
            } else {
                runner
                    .controller(0)
                    .unwrap()
                    .trip(TokioInstant::now().into_std(), "test fault");
                runner.react::<Vec<u8>>(0, None).await.unwrap();
            }
            run_for(&mut runner, Duration::from_secs(18)).await;
            assert!(runner.controllers()[0].has_fault());
            assert_eq!(valve_targets(&runner.io.read_all().await), (0, 0));
            let expected = if jammed {
                StopEvidence::MeterReportsStopped
            } else {
                StopEvidence::VolumeSupported
            };
            assert_eq!(runner.stop_diagnostic(0), expected.label());
        }
    }

    #[tokio::test]
    async fn stop_evidence_needs_fresh_flat_samples_and_drops_on_gaps_or_counter_reset() {
        let config = config();
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let sample = adapter.read_all().await.remove(0).unwrap();
        let started = TokioInstant::now();
        let mut stop = StopTracker::default();
        let mut progress = [proven_meter_progress(), proven_meter_progress()];
        stop.sync_request(
            Some(crate::controller::StopRequest {
                at: started.into_std(),
                meter_fault: false,
            }),
            &progress,
        );
        let before_write = closing_sample(
            sample,
            started + Duration::from_millis(100),
            3,
            [0; 2],
            [2.0; 2],
        );
        let written = [Some(started + Duration::from_millis(200)); 2];
        stop.observe(Some(&before_write), written, &progress, [0; 2]);
        assert_eq!(stop.evidence, StopEvidence::Unverified);

        for tick in 1..=4 {
            let closed = closing_sample(
                sample,
                started + Duration::from_millis(500) * tick,
                tick + 3,
                [0; 2],
                [2.0; 2],
            );
            observe_meters(&mut progress, &closed, [true; 2]);
            stop.observe(Some(&closed), written, &progress, [0; 2]);
            assert_eq!(
                stop.evidence,
                if tick < 4 {
                    StopEvidence::MeterReportsStopped
                } else {
                    StopEvidence::VolumeSupported
                }
            );
        }
        let after_gap = closing_sample(
            sample,
            started + Duration::from_secs(5),
            10,
            [0; 2],
            [2.0; 2],
        );
        stop.observe(Some(&after_gap), written, &progress, [0; 2]);
        assert_eq!(stop.evidence, StopEvidence::MeterReportsStopped);

        for tick in 11..=14 {
            let reset = closing_sample(
                sample,
                started + Duration::from_millis(500) * tick,
                tick,
                [0; 2],
                [0.0, 2.0],
            );
            observe_meters(&mut progress, &reset, [true; 2]);
            stop.observe(Some(&reset), written, &progress, [0; 2]);
        }
        assert_eq!(stop.evidence, StopEvidence::MeterReportsStopped);
        stop.observe(None, written, &progress, [0; 2]);
        assert_eq!(stop.evidence, StopEvidence::Unverified);
    }

    /// A shower whose cold valve has learned `candidates` from earlier Stops.
    async fn parking_shower(candidates: [u16; 2]) -> OutletRunner {
        let mut config = config();
        for valve in &mut config.valves {
            valve.parking = valve.id == "valve-71";
        }
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let mut runner = OutletRunner::start(&config, adapter, &HashMap::new()).await;
        let mut parking = ParkingStore::for_test(&config);
        for candidate in candidates {
            parking
                .record_stop(0, 1, candidate, SystemTime::now())
                .unwrap();
        }
        runner.use_parking(parking);
        start(&mut runner, 0);
        run_for(&mut runner, Duration::from_secs(15)).await;
        assert_eq!(runner.controllers()[0].state_name(), "regulating");
        runner
            .controller(0)
            .unwrap()
            .stop(TokioInstant::now().into_std());
        runner.react::<Vec<u8>>(0, None).await.unwrap();
        runner
    }

    fn valve_targets(sample: &OutletSamples) -> (u16, u16) {
        let ValveFeedback::Mixing { hot, cold, .. } = sample[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        (hot.target, cold.target)
    }

    #[tokio::test]
    async fn a_normal_stop_parks_a_learned_valve_and_start_accepts_it_there() {
        let mut runner = parking_shower([50, 60]).await;
        run_for(&mut runner, Duration::from_secs(45)).await;

        let controller = &runner.controllers()[0];
        assert_eq!(controller.state_name(), "off");
        assert!(controller.flowmeter_reports_stopped());
        assert_eq!(controller.rest_targets(), [0, 50]);
        assert!(runner.reading(0).unwrap().valves_at_rest);
        assert_eq!(valve_targets(&runner.io.read_all().await), (0, 500));

        start(&mut runner, 0);
        assert_eq!(runner.controllers()[0].state_name(), "proving_cold_flow");
        runner.finish::<Vec<u8>>(None, Ok(())).await.unwrap();
        assert_eq!(valve_targets(&runner.io.read_all().await), (0, 0));
    }

    #[tokio::test]
    async fn a_parked_valve_that_passes_water_closes_and_lowers_its_position() {
        let mut runner = parking_shower([150, 160]).await;
        run_for(&mut runner, Duration::from_secs(15)).await;

        let controller = &runner.controllers()[0];
        assert_eq!(controller.state_name(), "off");
        assert_eq!(controller.rest_targets(), [0, 0]);
        assert_eq!(valve_targets(&runner.io.read_all().await), (0, 0));
        // Lowered to 120 by the leak, then to 87 by the edge seen while closing to zero.
        assert_eq!(runner.parking.position(0, 1, SystemTime::now()), 87);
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
