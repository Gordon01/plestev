use std::time::Duration;

use anyhow::{Context, Result};
use plestev_devices::{a20, k24, sbwr};
use tokio::time::{Instant, sleep};

use crate::{
    installation::Installation,
    modbus::{Resends, TargetOutcome},
    net::Endpoint,
};

pub(crate) const PREFLIGHT_IDLE_WAIT: Duration = Duration::from_millis(1100);
pub(crate) const CLOSED_FEEDBACK_TOLERANCE: i16 = 150;
pub(crate) const CLOSED_FLOW_LPM: f64 = 0.1;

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

    pub(crate) async fn read_valve(self, installation: &mut Installation) -> Result<a20::Status> {
        installation.bus_mut(self.bus)?.read_valve(self.unit).await
    }

    pub(crate) async fn read_meter(
        self,
        installation: &mut Installation,
    ) -> Result<(k24::Snapshot, Instant)> {
        installation
            .bus_mut(self.bus)?
            .read_flowmeter_timed(self.unit)
            .await
    }

    pub(crate) async fn read_probe(
        self,
        installation: &mut Installation,
    ) -> Result<sbwr::Snapshot> {
        installation
            .bus_mut(self.bus)?
            .read_probe_snapshot(self.unit)
            .await
    }

    pub(crate) async fn set_target(
        self,
        installation: &mut Installation,
        target: u16,
    ) -> Result<()> {
        installation
            .bus_mut(self.bus)?
            .set_valve_target(self.unit, target)
            .await
    }

    pub(crate) async fn reconcile_target(
        self,
        installation: &mut Installation,
        status: a20::Status,
        target: u16,
        resends: &mut Resends,
    ) -> Result<TargetOutcome> {
        resends
            .reconcile(installation.bus_mut(self.bus)?, self.unit, status, target)
            .await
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
        installation: &mut Installation,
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
        anyhow::ensure!(
            second_meter.timestamp > first_meter.timestamp,
            "K24 unit {} clock did not advance during preflight",
            meter.unit
        );
        anyhow::ensure!(
            second_meter.total_liters == first_meter.total_liters
                && second_meter.measured_liters == first_meter.measured_liters,
            "K24 unit {} volume changed while the valve should be closed",
            meter.unit
        );
        Ok(BranchPreflight {
            valve: second_valve,
            meter: second_meter,
        })
    }
}

/// An idle preflight only proves that the meter is stationary and its clock advances. It does
/// not prove that the meter will detect flow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BranchPreflight {
    pub valve: a20::Status,
    pub meter: k24::Snapshot,
}

pub(crate) fn validate_branch_preflight_sample(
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

    pub(crate) async fn read(self, installation: &mut Installation) -> Result<sbwr::Snapshot> {
        self.0.read_probe(installation).await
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
        let mut installation =
            Installation::with_simulator(config, simulator, crate::modbus::IO_TIMEOUT)
                .await
                .unwrap();
        let branch = BranchHandle::new(&installation, &branch_id).unwrap();

        let meter = branch
            .meter()
            .unwrap()
            .read_meter(&mut installation)
            .await
            .unwrap();
        branch
            .valve()
            .set_target(&mut installation, 0)
            .await
            .unwrap();
        let valve = installation
            .bus_mut(branch.valve().bus)
            .unwrap()
            .read_valve(branch.valve().unit)
            .await
            .unwrap();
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
        let mut installation =
            Installation::with_simulator(config, simulator, crate::modbus::IO_TIMEOUT)
                .await
                .unwrap();
        let branch = BranchHandle::new(&installation, &branch_id).unwrap();

        let preflight = branch
            .preflight(&mut installation, PREFLIGHT_IDLE_WAIT)
            .await
            .unwrap();

        assert_eq!(preflight.valve.target, a20::UNSET_TARGET);
        assert_eq!(preflight.valve.feedback, 0);
        assert!(preflight.meter.flow_lpm <= 0.1);
        assert!(preflight.meter.timestamp > 0);
    }
}
