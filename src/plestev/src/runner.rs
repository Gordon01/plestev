use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tracing::{error, warn};

use crate::{
    config::ServiceConfig,
    controller::{OutletController, OutletReading, OutletState, SupplyReading, ValveDemand},
    modbus::{ModbusAdapter, OutletSample, ReadError},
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
            supply: config.supply.map(|supply| SupplyReading {
                hot_temperature_c: supply.hot_temperature_c,
                cold_temperature_c: supply.cold_temperature_c,
                hot_pressure_kpa: supply.pressure_kpa,
                cold_pressure_kpa: supply.pressure_kpa,
            }),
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

    pub async fn cycle(&mut self) {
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
        }
        self.apply_demands().await;
    }

    async fn apply_demands(&mut self) {
        for (index, controller) in self.controllers.iter_mut().enumerate() {
            let sample = self
                .samples
                .get(index)
                .and_then(|sample| sample.as_ref().ok());
            if let Err(error) = self
                .io
                .apply_valves(index, controller.demand(), sample)
                .await
            {
                controller.trip(
                    Instant::now(),
                    format!("outlet valve write failed: {error:#}"),
                );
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
            }
        }
    }

    pub async fn shutdown(&mut self) {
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
            self.apply_demands().await;
            if stopped {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let now = Instant::now();
        for controller in &mut self.controllers {
            if !controller.has_fault() {
                controller.trip(now, "shutdown ended before zero flow was verified");
            }
        }
        warn!("shutdown completed without confirmed zero flow");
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
        runner.cycle().await;
        assert!(runner.controllers()[0].demand().cold_per_mille > 0);
        let meter = &config.flowmeters[0];
        runner
            .io
            .simulator()
            .unwrap()
            .leave_flowmeter_reads_unanswered(&meter.gateway, meter.unit, 1)
            .unwrap();

        runner.cycle().await;
        assert!(runner.samples()[0].is_err());
        assert!(runner.controllers()[0].has_fault());
        assert_eq!(runner.controllers()[0].demand(), ValveDemand::default());
        assert!(matches!(
            runner.controllers()[index].state(),
            OutletState::Regulating
        ));
        let samples = runner.io.read_all().await;
        let ValveFeedback::Mixing { hot, cold } = samples[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!((hot.target, cold.target), (0, 0));
    }
}
