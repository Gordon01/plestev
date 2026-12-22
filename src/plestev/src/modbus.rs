use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use tokio::time::timeout;
use tokio_modbus::{
    client::{Context as ModbusContext, tcp},
    prelude::{Reader, Slave, SlaveContext, Writer},
};

use crate::controller::{OutletReading, SupplyReading, ValveDemand};
use plestev_devices::{
    a20,
    bus::{Branch, DeviceId, FlowmeterId, default_valve_unit},
    k24::{INSTANTANEOUS_FLOW_RANGE, decode_flow_lpm},
};
use plestev_sim::{CHANNEL_BASE, CHANNEL_STRIDE, SUPPLY_BASE};

const IO_TIMEOUT: Duration = Duration::from_millis(400);

pub struct ModbusAdapter {
    address: SocketAddr,
    context: Option<ModbusContext>,
    channels: usize,
}

impl ModbusAdapter {
    pub fn new(address: SocketAddr, channels: usize) -> Self {
        Self {
            address,
            context: None,
            channels,
        }
    }

    async fn context(&mut self) -> Result<&mut ModbusContext> {
        if self.context.is_none() {
            let controller = Slave(DeviceId::Controller.unit_id());
            self.context = Some(
                timeout(IO_TIMEOUT, tcp::connect_slave(self.address, controller))
                    .await
                    .context("timed out connecting to simulated Modbus device")?
                    .context("connect to simulated Modbus device")?,
            );
        }
        self.context
            .as_mut()
            .ok_or_else(|| anyhow!("Modbus connection was not initialized"))
    }

    /// Runs one request against `unit` on the shared bus connection. Any failure drops the
    /// connection so the next call reconnects.
    async fn transact<T>(
        &mut self,
        unit: u8,
        what: &str,
        request: impl AsyncFnOnce(&mut ModbusContext) -> tokio_modbus::Result<T>,
    ) -> Result<T> {
        let result = async {
            let context = self.context().await?;
            context.set_slave(Slave(unit));
            match timeout(IO_TIMEOUT, request(context)).await {
                Err(_) => bail!("timed out: {what}"),
                Ok(Err(error)) => bail!("{what}: {error}"),
                Ok(Ok(Err(code))) => bail!("{what}: Modbus exception {code:?}"),
                Ok(Ok(Ok(value))) => Ok(value),
            }
        }
        .await;
        if result.is_err() {
            self.context = None;
        }
        result
    }

    /// Reads happen one device at a time because the units share a single bus connection.
    pub async fn read_all(&mut self) -> Result<(SupplyReading, Vec<OutletReading>)> {
        let supply_registers = self.read_controller_inputs(SUPPLY_BASE, 4).await?;
        let supply = SupplyReading {
            hot_temperature_c: signed_tenths(supply_registers[0]),
            cold_temperature_c: signed_tenths(supply_registers[1]),
            hot_pressure_kpa: f64::from(supply_registers[2]),
            cold_pressure_kpa: f64::from(supply_registers[3]),
        };
        let mut outlets = Vec::with_capacity(self.channels);
        for index in 0..self.channels {
            let temperature_register = self.read_controller_inputs(channel_base(index)?, 1).await?;
            outlets.push(OutletReading {
                hot_flow_lpm: self.read_flow_lpm(index, Branch::Hot).await?,
                cold_flow_lpm: self.read_flow_lpm(index, Branch::Cold).await?,
                mixed_temperature_c: signed_tenths(temperature_register[0]),
            });
        }
        Ok((supply, outlets))
    }

    async fn read_controller_inputs(&mut self, address: u16, count: u16) -> Result<Vec<u16>> {
        let unit = DeviceId::Controller.unit_id();
        let registers = self
            .transact(unit, "read simulated Modbus registers", async |context| {
                context.read_input_registers(address, count).await
            })
            .await?;
        if registers.len() != usize::from(count) {
            self.context = None;
            bail!(
                "simulated Modbus device returned {} registers; expected {count}",
                registers.len()
            );
        }
        Ok(registers)
    }

    async fn read_flow_lpm(&mut self, channel: usize, branch: Branch) -> Result<f64> {
        let meter =
            FlowmeterId::new(channel, branch).context("channel index exceeds K24 unit ID range")?;
        let range = INSTANTANEOUS_FLOW_RANGE;
        let registers = self
            .transact(meter.unit_id(), "read K24 flowmeter", async |context| {
                context
                    .read_holding_registers(range.address, range.count)
                    .await
            })
            .await?;
        decode_flow_lpm(&registers).ok_or_else(|| {
            self.context = None;
            anyhow!(
                "K24 flowmeter returned {} registers; expected {}",
                registers.len(),
                range.count
            )
        })
    }

    pub async fn write_valves(&mut self, index: usize, demand: ValveDemand) -> Result<()> {
        let target = |branch, per_mille| -> Result<_> {
            let unit =
                default_valve_unit(index, branch).context("channel exceeds valve unit ID range")?;
            let position =
                a20::encode_per_mille(per_mille).context("valve demand exceeds 1000 per mille")?;
            Ok((unit, position))
        };
        let (hot_unit, hot) = target(Branch::Hot, demand.hot_per_mille)?;
        let (cold_unit, cold) = target(Branch::Cold, demand.cold_per_mille)?;
        let hot_result = self.write_valve(hot_unit, hot).await;
        if hot_result.is_err() && (hot != 0 || cold != 0) {
            return hot_result;
        }
        // A close request should reach the cold valve even if the hot valve didn't respond.
        let cold_result = self.write_valve(cold_unit, cold).await;
        match (hot_result, cold_result) {
            (Err(hot), Err(cold)) => {
                Err(hot.context(format!("both valve writes failed; cold: {cold:#}")))
            }
            (hot, cold) => hot.and(cold),
        }
    }

    async fn write_valve(&mut self, unit: u8, position: u16) -> Result<()> {
        let what = format!("write A20-485 position on unit {unit}");
        self.transact(unit, &what, async |context| {
            context
                .write_single_register(a20::POSITION_SETTING, position)
                .await
        })
        .await
    }
}

fn channel_base(index: usize) -> Result<u16> {
    u16::try_from(index)
        .ok()
        .and_then(|index| index.checked_mul(CHANNEL_STRIDE))
        .and_then(|offset| CHANNEL_BASE.checked_add(offset))
        .context("channel index exceeds Modbus map")
}

fn signed_tenths(register: u16) -> f64 {
    f64::from(i16::from_be_bytes(register.to_be_bytes())) / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use plestev_sim::{PlantOptions, Simulator};
    use tokio_modbus::{client::tcp, prelude::Reader};

    #[test]
    fn decodes_twos_complement_temperature_registers() {
        assert_eq!(signed_tenths((-12_i16) as u16), -1.2);
    }

    #[tokio::test]
    async fn adapter_reads_and_writes_through_real_loopback_modbus_tcp() {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
        })
        .await
        .unwrap();
        let mut adapter = ModbusAdapter::new(simulator.address(), 1);
        let (supply, channels) = adapter.read_all().await.unwrap();
        assert_eq!(supply.hot_temperature_c, 60.0);
        assert_eq!(channels.len(), 1);
        adapter
            .write_valves(
                0,
                ValveDemand {
                    hot_per_mille: 500,
                    cold_per_mille: 250,
                },
            )
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let readings = loop {
            let (_, readings) = adapter.read_all().await.unwrap();
            let settled = (readings[0].hot_flow_lpm - 5.0).abs() <= 0.01
                && (readings[0].cold_flow_lpm - 2.5).abs() <= 0.01;
            if settled {
                break readings;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "flows never settled: {readings:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(readings.len(), 1);

        let mut client = tcp::connect_slave(simulator.address(), Slave(128))
            .await
            .unwrap();
        for (unit, position) in [(128, 5000), (129, 2500)] {
            client.set_slave(Slave(unit));
            let registers = client.read_holding_registers(1, 3).await.unwrap().unwrap();
            assert_eq!(&registers[..2], &[position, 0]);
            assert!(registers[2].abs_diff(position) <= 10);
        }
    }

    #[tokio::test]
    async fn closing_still_reaches_the_cold_valve_if_the_hot_unit_is_missing() {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
        })
        .await
        .unwrap();
        let mut client = tcp::connect_slave(simulator.address(), Slave(128))
            .await
            .unwrap();
        client.write_single_register(0, 254).await.unwrap().unwrap();
        client.set_slave(Slave(129));
        client
            .write_single_register(1, 5000)
            .await
            .unwrap()
            .unwrap();

        let mut adapter = ModbusAdapter::new(simulator.address(), 1);
        assert!(
            adapter
                .write_valves(0, ValveDemand::default())
                .await
                .is_err()
        );
        assert_eq!(
            client.read_holding_registers(1, 1).await.unwrap().unwrap(),
            [0]
        );
    }
}
