use anyhow::Result;
use plestev_devices::{a20, k24, sbwr};
use tokio::time::Instant;

use crate::{
    installation::Installation,
    modbus::{Resends, TargetOutcome},
    net::Endpoint,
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
}
