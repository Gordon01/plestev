use std::{
    collections::HashMap,
    io::Write,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tracing::{error, warn};

use crate::{
    config::ServiceConfig,
    controller::{OutletController, OutletReading, OutletState, SupplyReading, ValveDemand},
    modbus::{ModbusAdapter, OutletSample, ReadError},
    trace::{Event, Trace},
};

const STOPPED_FLOW_LPM: f64 = 0.1;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub struct OutletRunner {
    io: ModbusAdapter,
    controllers: Vec<OutletController>,
    supply: Option<SupplyReading>,
    samples: Vec<Result<OutletSample, ReadError>>,
}

impl OutletRunner {
    pub async fn start(
        config: &ServiceConfig,
        io: ModbusAdapter,
        persisted_faults: &HashMap<String, String>,
    ) -> Self {
        let now = Instant::now();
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

    pub fn samples(&self) -> &[Result<OutletSample, ReadError>] {
        &self.samples
    }

    pub fn reading(&self, index: usize) -> Result<OutletReading> {
        self.samples
            .get(index)
            .with_context(|| format!("missing Modbus readings for outlet {index}"))?
            .as_ref()
            .map(|sample| sample.reading)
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
        self.samples = self.io.read_all().await;
        let now = Instant::now();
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
            if let Err(error) = sample {
                warn!(
                    channel = index,
                    error = format_args!("{error:#}"),
                    "outlet sensor read failed"
                );
                if matches!(
                    controller.state(),
                    OutletState::ProvingColdFlow | OutletState::Regulating | OutletState::Stopping
                ) {
                    controller.trip(now, format!("outlet sensor read failed: {error:#}"));
                }
            }
            controller.step(
                now,
                self.supply,
                sample.as_ref().ok().map(|sample| sample.reading),
            );
            if let Some(trace) = trace.as_deref_mut() {
                let outlet = &controller.config().id;
                if let Ok(sample) = sample {
                    trace.sample(outlet, step, sample, &[])?;
                }
                check(controller, sample)?;
                if !was_faulted && let OutletState::Faulted { reason, .. } = controller.state() {
                    trace.event(outlet, step, Event::Trip, reason)?;
                }
            }
        }
        self.apply_demands(trace, step).await
    }

    async fn apply_demands<W: Write>(
        &mut self,
        mut trace: Option<&mut Trace<W>>,
        step: &str,
    ) -> Result<()> {
        for (index, controller) in self.controllers.iter_mut().enumerate() {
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
                    if let Some(trace) = trace.as_deref_mut() {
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
                    controller.trip(Instant::now(), reason.clone());
                    error!(
                        channel = index,
                        error = format_args!("{error:#}"),
                        "valve write failed; retrying closure"
                    );
                    if let Err(close_error) =
                        self.io.write_valves(index, ValveDemand::default()).await
                    {
                        error!(
                            channel = index,
                            error = format_args!("{close_error:#}"),
                            "valve close write failed"
                        );
                    }
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.event(&controller.config().id, step, Event::Trip, &reason)?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        let now = Instant::now();
        for controller in &mut self.controllers {
            controller.stop(now);
        }
        for (index, controller) in self.controllers.iter_mut().enumerate() {
            if let Err(error) = self.io.write_valves(index, controller.demand()).await {
                controller.trip(
                    now,
                    format!("orderly shutdown valve write failed: {error:#}"),
                );
            }
        }
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            self.samples = self.io.read_all().await;
            let stopped = !self.samples.is_empty()
                && self.samples.iter().all(|sample| {
                    sample
                        .as_ref()
                        .is_ok_and(|sample| sample.reading.total_flow_lpm() <= STOPPED_FLOW_LPM)
                });
            for (index, (controller, sample)) in
                self.controllers.iter_mut().zip(&self.samples).enumerate()
            {
                if let Err(error) = sample {
                    warn!(
                        channel = index,
                        error = format_args!("{error:#}"),
                        "could not verify outlet flow during shutdown"
                    );
                }
                controller.step(
                    Instant::now(),
                    self.supply,
                    sample.as_ref().ok().map(|sample| sample.reading),
                );
            }
            self.apply_demands::<std::fs::File>(None, "").await?;
            if stopped {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let now = Instant::now();
        for controller in &mut self.controllers {
            if !controller.has_fault() {
                controller.trip(now, "shutdown ended before zero flow was verified");
            }
        }
        anyhow::bail!("shutdown completed without confirmed zero flow");
    }

    async fn emergency_close(&mut self) -> Result<()> {
        let now = Instant::now();
        let mut failed = Vec::new();
        for (index, controller) in self.controllers.iter_mut().enumerate() {
            controller.trip(now, "service aborted; emergency closure requested");
            if let Err(error) = self.io.write_valves(index, ValveDemand::default()).await {
                failed.push(format!("{}: {error:#}", controller.config().id));
            }
        }
        anyhow::ensure!(
            failed.is_empty(),
            "zero target writes failed: {}",
            failed.join("; ")
        );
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
        let closure = if result.is_ok() {
            self.shutdown().await
        } else {
            self.emergency_close().await
        };
        let trace_result = if let Some(trace) = trace {
            let (event, detail) = match (&result, &closure) {
                (_, Err(error)) => (Event::ClosureUnverified, format!("{error:#}")),
                (Err(error), _) => (
                    Event::ClosureUnverified,
                    format!("emergency zero targets sent; stopped flow not confirmed: {error:#}"),
                ),
                (Ok(()), Ok(())) => (
                    Event::FlowUnverified,
                    "shutdown meters report stopped; this is not proof of closure".to_owned(),
                ),
            };
            trace.event("", "", event, &detail)
        } else {
            Ok(())
        };
        let result = match (result, closure) {
            (Err(error), Err(close)) => {
                Err(error.context(format!("emergency closure also failed: {close:#}")))
            }
            (result, closure) => result.and(closure),
        };
        match (result, trace_result) {
            (Err(error), Err(trace)) => {
                Err(error.context(format!("shutdown trace also failed: {trace:#}")))
            }
            (result, trace) => result.and(trace),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{
        config::{OutletKind, PhysicalBranch},
        installation::Mode,
        modbus::ValveFeedback,
    };

    fn config() -> ServiceConfig {
        ServiceConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml"))
            .unwrap()
    }

    fn start(runner: &mut OutletRunner, index: usize) {
        let reading = runner.reading(index).unwrap();
        let supply = runner.supply().unwrap_or_default();
        runner
            .controller(index)
            .unwrap()
            .start(Instant::now(), true, supply, reading)
            .unwrap();
    }

    #[tokio::test]
    async fn read_failure_faults_only_its_outlet_and_sends_zero() {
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
            .leave_flowmeter_reads_unanswered(&meter.gateway, meter.unit, 1)
            .unwrap();

        runner.cycle::<Vec<u8>>(None).await.unwrap();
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
}
