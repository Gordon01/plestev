use std::{collections::HashMap, net::SocketAddr, time::Duration};

use anyhow::{Context, Result};
use plestev_sim::Simulator;
use tokio::sync::{Mutex, MutexGuard};

use crate::{
    config::ServiceConfig,
    modbus::{Bus, IO_TIMEOUT},
    net::Endpoint,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Simulate,
    Live,
}

pub struct Installation {
    config: ServiceConfig,
    buses: Vec<Mutex<Bus>>,
    bus_by_endpoint: HashMap<Endpoint, usize>,
    _simulator: Option<Simulator>,
}

impl Installation {
    pub async fn open(config: ServiceConfig, mode: Mode) -> Result<Self> {
        Self::open_with_timeout(config, mode, IO_TIMEOUT).await
    }

    pub(crate) async fn open_with_timeout(
        mut config: ServiceConfig,
        mode: Mode,
        timeout: Duration,
    ) -> Result<Self> {
        let simulator = if mode == Mode::Simulate {
            Some(
                Simulator::start(
                    config
                        .simulated_installation()
                        .context("build simulated installation from configuration")?,
                )
                .await
                .context("start configured loopback simulators")?,
            )
        } else {
            None
        };
        if let Some(simulator) = &simulator {
            config.use_simulated_endpoints(simulator.addresses())?;
        }
        Self::connect(config, simulator, timeout).await
    }

    pub(crate) async fn with_simulator(
        mut config: ServiceConfig,
        simulator: Simulator,
        timeout: Duration,
    ) -> Result<Self> {
        config.use_simulated_endpoints(simulator.addresses())?;
        Self::connect(config, Some(simulator), timeout).await
    }

    async fn connect(
        config: ServiceConfig,
        simulator: Option<Simulator>,
        timeout: Duration,
    ) -> Result<Self> {
        let mut bus_by_endpoint = HashMap::new();
        let mut buses = Vec::new();
        for gateway in &config.gateways {
            let endpoint = gateway.modbus_endpoint.clone();
            if bus_by_endpoint.contains_key(&endpoint) {
                continue;
            }
            let address = resolve(&endpoint, &gateway.id).await?;
            let index = buses.len();
            bus_by_endpoint.insert(endpoint, index);
            buses.push(Mutex::new(if simulator.is_some() {
                Bus::new_simulated(address, timeout)
            } else {
                Bus::new(address, timeout)
            }));
        }
        Ok(Self {
            config,
            buses,
            bus_by_endpoint,
            _simulator: simulator,
        })
    }

    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }

    pub(crate) fn bus_index(&self, endpoint: &Endpoint) -> Result<usize> {
        self.bus_by_endpoint
            .get(endpoint)
            .copied()
            .with_context(|| format!("no Modbus bus for endpoint {endpoint}"))
    }

    pub(crate) async fn bus(&self, index: usize) -> Result<MutexGuard<'_, Bus>> {
        Ok(self
            .buses
            .get(index)
            .with_context(|| format!("Modbus bus index {index} is out of range"))?
            .lock()
            .await)
    }

    pub(crate) fn gateway_endpoint(&self, id: &str) -> Result<Endpoint> {
        self.config
            .gateways
            .iter()
            .find(|gateway| gateway.id == id)
            .map(|gateway| gateway.modbus_endpoint.clone())
            .with_context(|| format!("no gateway {id} in the configured installation"))
    }

    #[cfg(test)]
    pub(crate) fn simulator(&self) -> Option<&Simulator> {
        self._simulator.as_ref()
    }
}

async fn resolve(endpoint: &Endpoint, gateway: &str) -> Result<SocketAddr> {
    endpoint
        .resolve()
        .await
        .with_context(|| format!("resolve Modbus endpoint for gateway {gateway}"))?
        .into_iter()
        .next()
        .with_context(|| format!("gateway {gateway} Modbus endpoint has no address"))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::Path};

    use super::*;
    use crate::config::ServiceConfig;

    fn config() -> ServiceConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        ServiceConfig::load(&path).unwrap()
    }

    #[tokio::test]
    async fn deduplicates_equal_gateway_endpoints() {
        let mut config = config();
        let shared_endpoint = config.gateways[0].modbus_endpoint.clone();
        config.gateways[1].modbus_endpoint = shared_endpoint.clone();
        let unique_endpoints = config
            .gateways
            .iter()
            .map(|gateway| gateway.modbus_endpoint.clone())
            .collect::<HashSet<_>>();

        let installation = Installation::connect(config.clone(), None, Duration::from_secs(1))
            .await
            .unwrap();

        assert_eq!(installation.buses.len(), unique_endpoints.len());
        assert_eq!(
            installation
                .bus_index(&config.gateways[0].modbus_endpoint)
                .unwrap(),
            installation
                .bus_index(&config.gateways[1].modbus_endpoint)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn simulated_installation_keeps_its_simulator_reachable() {
        let config = config();
        let valve = &config.valves[0];
        let gateway = valve.gateway.clone();
        let unit = valve.unit;
        let installation = Installation::open(config, Mode::Simulate).await.unwrap();

        let endpoint = installation.gateway_endpoint(&gateway).unwrap();
        let bus = installation.bus_index(&endpoint).unwrap();
        let status = installation
            .bus(bus)
            .await
            .unwrap()
            .read_valve(unit)
            .await
            .unwrap();
        assert_eq!(status.address, u16::from(unit));
    }
}
