use std::time::Duration;

use anyhow::{Context, Result};
use plestev_devices::{a20, k24, sbwr};
use tokio::{
    sync::mpsc::Sender,
    time::{Instant, sleep},
};

use crate::{
    installation::Installation,
    modbus::{
        BranchSample, Bus, Resends, SampleUpdate, TargetOutcome, TimedMeterReading, Unanswered,
        ValveFeedback,
    },
    net::Endpoint,
};

pub(crate) const PREFLIGHT_IDLE_WAIT: Duration = Duration::from_millis(1100);
pub(crate) const CLOSED_FEEDBACK_TOLERANCE: i16 = 150;
pub(crate) const CLOSED_FLOW_LPM: f64 = 0.1;

mod closure;
pub(crate) use closure::{
    CloseBranch, CloseError, Confirmation, close_and_verify, valve_at_rest, valve_reports_closed,
};

#[derive(Clone, Copy)]
pub(crate) struct DeviceHandle {
    bus: usize,
    unit: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct BranchHandle {
    valve: DeviceHandle,
    meter: Option<DeviceHandle>,
}

#[derive(Clone, Copy)]
pub(crate) struct ProbeHandle(DeviceHandle);

impl DeviceHandle {
    pub(crate) fn new(installation: &Installation, endpoint: &Endpoint, unit: u8) -> Result<Self> {
        Ok(Self {
            bus: installation.bus_index(endpoint)?,
            unit,
        })
    }

    pub(crate) fn unit(self) -> u8 {
        self.unit
    }

    pub(crate) async fn read_valve(self, installation: &Installation) -> Result<a20::Status> {
        installation
            .bus(self.bus)
            .await?
            .read_valve(self.unit)
            .await
    }

    pub(crate) async fn resend(
        self,
        installation: &Installation,
        target: u16,
        resends: &mut Resends,
    ) -> Result<()> {
        let mut bus = installation.bus(self.bus).await?;
        resends.resend(&mut bus, self.unit, target).await
    }

    pub(crate) async fn read_flow(self, installation: &Installation) -> Result<f64> {
        installation
            .bus(self.bus)
            .await?
            .read_flow_lpm(self.unit)
            .await
    }

    pub(crate) async fn read_meter(
        self,
        installation: &Installation,
    ) -> Result<(k24::Snapshot, Instant)> {
        installation
            .bus(self.bus)
            .await?
            .read_flowmeter_timed(self.unit)
            .await
    }

    pub(crate) async fn set_target(self, installation: &Installation, target: u16) -> Result<()> {
        installation
            .bus(self.bus)
            .await?
            .set_valve_target(self.unit, target)
            .await
    }

    pub(crate) async fn reconcile_target(
        self,
        installation: &Installation,
        status: a20::Status,
        target: u16,
        resends: &mut Resends,
    ) -> Result<TargetOutcome> {
        let mut bus = installation.bus(self.bus).await?;
        resends.reconcile(&mut bus, self.unit, status, target).await
    }

    async fn read<T>(
        self,
        installation: &Installation,
        retry: bool,
        read: impl AsyncFn(&mut Bus, u8) -> Result<T>,
    ) -> Result<T> {
        let mut unanswered = Unanswered::default();
        loop {
            let result = read(&mut *installation.bus(self.bus).await?, self.unit).await;
            if !retry {
                return result;
            }
            if let Some(reply) = unanswered.tolerate(result)? {
                return Ok(reply);
            }
        }
    }
}

impl BranchHandle {
    pub(crate) fn new(installation: &Installation, branch: &str) -> Result<Self> {
        let branch = installation.config().locate_branch(branch)?;
        Ok(Self {
            valve: DeviceHandle::new(installation, &branch.valve.endpoint, branch.valve.unit)?,
            meter: branch
                .flowmeter
                .map(|meter| DeviceHandle::new(installation, &meter.endpoint, meter.unit))
                .transpose()?,
        })
    }

    pub(crate) fn valve(&self) -> DeviceHandle {
        self.valve
    }

    pub(crate) fn meter(&self) -> Option<DeviceHandle> {
        self.meter
    }

    pub(crate) async fn preflight(
        &self,
        installation: &Installation,
        idle_wait: Duration,
    ) -> Result<BranchPreflight> {
        let meter = self
            .meter
            .context("branch preflight requires a configured flowmeter")?;
        let first_valve = self.valve.read_valve(installation).await?;
        let first_meter = meter.read_meter(installation).await?.0;
        validate_branch_preflight_sample(first_valve, first_meter, self.valve.unit, meter.unit)?;
        sleep(idle_wait).await;
        let second_valve = self.valve.read_valve(installation).await?;
        let second_meter = meter.read_meter(installation).await?.0;
        validate_branch_preflight_sample(second_valve, second_meter, self.valve.unit, meter.unit)?;
        validate_meter_idle(first_meter, second_meter, second_meter.address)?;
        Ok(BranchPreflight {
            valve: second_valve,
            meter: second_meter,
        })
    }
}

fn validate_meter_idle(before: k24::Snapshot, after: k24::Snapshot, unit: u16) -> Result<()> {
    anyhow::ensure!(
        after.timestamp > before.timestamp,
        "K24 unit {unit} clock did not advance during preflight"
    );
    anyhow::ensure!(
        after.total_liters == before.total_liters
            && after.measured_liters == before.measured_liters,
        "K24 unit {unit} volume changed while the valve should be closed"
    );
    Ok(())
}

/// An idle preflight only proves that the meter is stationary and its clock advances. It does
/// not prove that the meter will detect flow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BranchPreflight {
    pub valve: a20::Status,
    pub meter: k24::Snapshot,
}

fn validate_branch_preflight_sample(
    valve: a20::Status,
    meter: k24::Snapshot,
    valve_unit: u8,
    meter_unit: u8,
) -> Result<()> {
    anyhow::ensure!(
        valve.address == u16::from(valve_unit),
        "configured valve unit {valve_unit} replied as unit {}",
        valve.address
    );
    anyhow::ensure!(
        meter.address == u16::from(meter_unit),
        "configured K24 unit {meter_unit} replied as unit {}",
        meter.address
    );
    anyhow::ensure!(
        meter.unit == k24::UNIT_LITERS,
        "K24 unit {meter_unit} must report litres"
    );
    anyhow::ensure!(
        valve.error == 0,
        "valve {valve_unit} reports error status {}",
        valve.error
    );
    anyhow::ensure!(
        valve.target == a20::UNSET_TARGET || valve.target == 0,
        "valve {valve_unit} target is not unset or zero"
    );
    anyhow::ensure!(
        i32::from(valve.feedback).unsigned_abs() <= CLOSED_FEEDBACK_TOLERANCE as u32,
        "valve {valve_unit} feedback is not within 1.5% of closed"
    );
    anyhow::ensure!(
        meter.flow_lpm <= CLOSED_FLOW_LPM,
        "K24 unit {meter_unit} reports flow while the valve should be closed"
    );
    Ok(())
}

impl ProbeHandle {
    pub(crate) fn new(installation: &Installation, id: &str) -> Result<Self> {
        let probe = installation.config().locate_probe(id)?;
        Ok(Self(DeviceHandle::new(
            installation,
            &probe.endpoint,
            probe.unit,
        )?))
    }

    pub(crate) fn unit(self) -> u8 {
        self.0.unit()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MixingHandle {
    pub hot: BranchHandle,
    pub cold: BranchHandle,
    pub probe: ProbeHandle,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MixingSample {
    pub hot: BranchSample,
    pub cold: BranchSample,
    pub probe: Option<(sbwr::Snapshot, Instant)>,
}

#[derive(Debug, thiserror::Error)]
#[error("read K24 unit {0}")]
pub(crate) struct MeterRead(pub u8);

impl MixingHandle {
    pub(crate) fn new(
        installation: &Installation,
        hot: &str,
        cold: &str,
        probe: &str,
    ) -> Result<Self> {
        Ok(Self {
            hot: BranchHandle::new(installation, hot)?,
            cold: BranchHandle::new(installation, cold)?,
            probe: ProbeHandle::new(installation, probe)?,
        })
    }

    pub(crate) async fn sample(
        self,
        installation: &Installation,
        retry: bool,
        read_probe: bool,
        updates: Option<(usize, Sender<SampleUpdate>)>,
    ) -> Result<MixingSample> {
        let hot_meter = self.hot.meter.context("hot branch needs a flowmeter")?;
        let cold_meter = self.cold.meter.context("cold branch needs a flowmeter")?;
        let valves = async {
            let hot = self
                .hot
                .valve
                .read(installation, retry, Bus::read_valve)
                .await?;
            let hot_at = Instant::now();
            let cold = self
                .cold
                .valve
                .read(installation, retry, Bus::read_valve)
                .await?;
            let cold_at = Instant::now();
            if let Some((index, sender)) = updates {
                sender
                    .send(SampleUpdate::ValveFeedback {
                        index,
                        feedback: ValveFeedback::Mixing {
                            hot,
                            cold,
                            received_at: [hot_at, cold_at],
                        },
                    })
                    .await
                    .context("publish early valve feedback")?;
            }
            anyhow::Ok(((hot, hot_at), (cold, cold_at)))
        };
        let sensors = async {
            let (hot, hot_at) = hot_meter
                .read(installation, retry, Bus::read_flowmeter_timed)
                .await
                .context(MeterRead(hot_meter.unit))?;
            let (cold, cold_at) = cold_meter
                .read(installation, retry, Bus::read_flowmeter_timed)
                .await
                .context(MeterRead(cold_meter.unit))?;
            let probe = if read_probe {
                let probe = self
                    .probe
                    .0
                    .read(installation, retry, Bus::read_probe_snapshot)
                    .await?;
                Some((probe, Instant::now()))
            } else {
                None
            };
            anyhow::Ok(((hot, hot_at), (cold, cold_at), probe))
        };
        let (valves, sensors) = tokio::join!(valves, sensors);
        let (hot_valve, cold_valve) = valves?;
        let (hot_meter, cold_meter, probe) = sensors?;
        let branch = |(valve, valve_at), (snapshot, received_at)| BranchSample {
            valve,
            valve_at,
            meter: TimedMeterReading {
                snapshot,
                received_at,
            },
        };
        Ok(MixingSample {
            hot: branch(hot_valve, hot_meter),
            cold: branch(cold_valve, cold_meter),
            probe,
        })
    }

    pub(crate) async fn preflight(self, installation: &Installation) -> Result<()> {
        let first = self.sample(installation, false, true, None).await?;
        self.validate_preflight(first)?;
        sleep(PREFLIGHT_IDLE_WAIT).await;
        let second = self.sample(installation, false, true, None).await?;
        self.validate_preflight(second)?;
        for (before, after) in [
            (first.hot.meter.snapshot, second.hot.meter.snapshot),
            (first.cold.meter.snapshot, second.cold.meter.snapshot),
        ] {
            validate_meter_idle(before, after, after.address)?;
        }
        Ok(())
    }

    fn validate_preflight(self, sample: MixingSample) -> Result<()> {
        let (probe, _) = sample
            .probe
            .context("probe read was missing during preflight")?;
        anyhow::ensure!(
            probe.address == u16::from(self.probe.unit()),
            "probe {} replied as unit {}",
            self.probe.unit(),
            probe.address
        );
        for (branch, reading) in [(self.hot, sample.hot), (self.cold, sample.cold)] {
            let meter_unit = branch.meter.context("branch needs a flowmeter")?.unit();
            validate_branch_preflight_sample(
                reading.valve,
                reading.meter.snapshot,
                branch.valve.unit(),
                meter_unit,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use plestev_sim::Simulator;

    use super::*;
    use crate::{config::ServiceConfig, installation::Installation};

    #[tokio::test]
    async fn branch_handle_reads_valve_and_meter_from_the_shared_installation() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let branch_id = config.branches[0].id.clone();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let installation =
            Installation::with_simulator(config, simulator, crate::modbus::IO_TIMEOUT)
                .await
                .unwrap();
        let branch = BranchHandle::new(&installation, &branch_id).unwrap();

        let meter = branch
            .meter()
            .unwrap()
            .read_meter(&installation)
            .await
            .unwrap();
        branch.valve().set_target(&installation, 0).await.unwrap();
        let valve = branch.valve().read_valve(&installation).await.unwrap();
        assert_eq!(valve.address, u16::from(branch.valve().unit));
        assert!(meter.0.flow_lpm.is_finite());
    }

    #[tokio::test]
    async fn branch_preflight_confirms_idle_feedback_but_keeps_meter_reliability_unknown() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let branch_id = config.branches[0].id.clone();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let installation =
            Installation::with_simulator(config, simulator, crate::modbus::IO_TIMEOUT)
                .await
                .unwrap();
        let branch = BranchHandle::new(&installation, &branch_id).unwrap();

        let preflight = branch
            .preflight(&installation, PREFLIGHT_IDLE_WAIT)
            .await
            .unwrap();

        assert_eq!(preflight.valve.target, a20::UNSET_TARGET);
        assert_eq!(preflight.valve.feedback, 0);
        assert!(preflight.meter.flow_lpm <= 0.1);
        assert!(preflight.meter.timestamp > 0);
    }
}
