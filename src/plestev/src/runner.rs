use std::{
    collections::HashMap,
    io::Write,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use futures_util::future::join_all;
use tokio::time::Instant as TokioInstant;
use tracing::{error, warn};

use crate::{
    config::ServiceConfig,
    controller::{
        CommandError, OutletController, OutletReading, OutletState, SupplyReading, ValveDemand,
    },
    device_io::{CloseError, valve_reports_closed},
    meter_progress::MeterProgress,
    modbus::{MeterFeedback, ModbusAdapter, OutletSample, ReadError, ValveFeedback},
    trace::{Event, Trace},
};

const STOPPED_FLOW_LPM: f64 = 0.1;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const READ_BACKOFF: Duration = Duration::from_millis(250);
const MAX_READ_BACKOFF: Duration = Duration::from_secs(1);

pub struct OutletRunner {
    io: ModbusAdapter,
    controllers: Vec<OutletController>,
    supply: Option<SupplyReading>,
    samples: Vec<Result<OutletSample, ReadError>>,
    progress: Vec<[MeterProgress; 2]>,
    missed_reads: u32,
    next_read: Option<TokioInstant>,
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
            missed_reads: 0,
            next_read: None,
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
                trip_on_valve_error(controller, sample.valves, now);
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
        Ok(self.sample(index)?.reading)
    }

    fn closed_valve_reading(&self, index: usize) -> Result<OutletReading> {
        let sample = self.sample(index)?;
        if let Some(valve) = sample
            .valves
            .statuses()
            .find(|&status| !valve_reports_closed(status))
        {
            return Err(CommandError::ValveNotClosed(valve.address).into());
        }
        Ok(sample.reading)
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
        mut trace: Option<&mut Trace<W>>,
        step: &str,
        mut check: impl FnMut(&OutletController, &Result<OutletSample, ReadError>) -> Result<()>,
    ) -> Result<()> {
        if self
            .next_read
            .is_some_and(|next_read| TokioInstant::now() < next_read)
        {
            return Ok(());
        }
        self.samples = self.io.read_all().await;
        if self.samples.iter().any(Result::is_err) {
            self.missed_reads += 1;
            let backoff = READ_BACKOFF
                .saturating_mul(1 << (self.missed_reads - 1).min(8))
                .min(MAX_READ_BACKOFF);
            self.next_read = Some(TokioInstant::now() + backoff);
        } else {
            self.missed_reads = 0;
            self.next_read = None;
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
                observe_meters(progress, sample);
                trip_on_valve_error(controller, sample.valves, now);
            }
            controller.step(
                now,
                self.supply,
                sample.as_ref().ok().map(|sample| sample.reading),
            );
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
            self.apply_demand(index, trace.as_deref_mut(), step).await?;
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
            controller.step(
                TokioInstant::now().into_std(),
                self.supply,
                Some(sample.reading),
            );
            if let Some(trace) = trace.as_deref_mut()
                && !was_faulted
                && let OutletState::Faulted { reason, .. } = controller.state()
            {
                trace.event(&controller.config().id, "", Event::Trip, reason)?;
            }
        }
        self.apply_demand(index, trace, "").await
    }

    async fn apply_demand<W: Write>(
        &mut self,
        index: usize,
        trace: Option<&mut Trace<W>>,
        step: &str,
    ) -> Result<()> {
        let controller = &mut self.controllers[index];
        let sample = self
            .samples
            .get(index)
            .and_then(|sample| sample.as_ref().ok());
        match self
            .io
            .apply_valves(index, controller.demand(), sample)
            .await
        {
            Ok(outcomes) => {
                if let Some(trace) = trace {
                    for (channel, outcome) in outcomes.into_iter().enumerate() {
                        if let Some(event) = Event::for_target(outcome) {
                            let demand = controller.demand();
                            trace.event(
                                &controller.config().id,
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
                controller.trip(TokioInstant::now().into_std(), reason.clone());
                error!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "valve write failed; retrying closure"
                );
                if let Err(close_error) = self.io.write_valves(index, ValveDemand::default()).await
                {
                    error!(
                        channel = index,
                        error = format_args!("{close_error:#}"),
                        "valve close write failed"
                    );
                }
                if let Some(trace) = trace {
                    trace.event(&controller.config().id, step, Event::Trip, &reason)?;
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

fn trip_on_valve_error(controller: &mut OutletController, valves: ValveFeedback, now: Instant) {
    if !controller.has_fault()
        && let Some(status) = valves.statuses().find(|status| status.error != 0)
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

fn observe_meters(progress: &mut [MeterProgress; 2], sample: &OutletSample) {
    use plestev_devices::a20::{DEAD_BAND, FULL_SCALE};

    let mut observe = |index: usize,
                       valve: plestev_devices::a20::Status,
                       meter: crate::modbus::TimedMeterReading| {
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
        (ValveFeedback::Clean { valve }, MeterFeedback::Clean { meter }) => {
            observe(0, valve, meter)
        }
        _ => unreachable!("outlet sample valve and meter layouts match"),
    }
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
            Some(&CommandError::ValveNotClosed(u16::from(valve.unit)))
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
