use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow};
use tokio::time::timeout;
use tokio_modbus::{
    client::{Context as ModbusContext, tcp},
    prelude::{Reader, Slave, Writer},
};

use crate::controller::{OutletReading, SupplyReading, ValveDemand};
use plestev_sim::{CHANNEL_BASE, CHANNEL_STRIDE, SUPPLY_BASE, UNIT_ID};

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
            self.context = Some(
                timeout(IO_TIMEOUT, tcp::connect_slave(self.address, Slave(UNIT_ID)))
                    .await
                    .context("timed out connecting to simulated Modbus device")?
                    .context("connect to simulated Modbus device")?,
            );
        }
        self.context
            .as_mut()
            .ok_or_else(|| anyhow!("Modbus connection was not initialized"))
    }

    pub async fn read_all(&mut self) -> Result<(SupplyReading, Vec<OutletReading>)> {
        let supply_registers = self.read_registers(SUPPLY_BASE, 4).await?;
        let supply = SupplyReading {
            hot_temperature_c: signed_tenths(supply_registers[0]),
            cold_temperature_c: signed_tenths(supply_registers[1]),
            hot_pressure_kpa: f64::from(supply_registers[2]),
            cold_pressure_kpa: f64::from(supply_registers[3]),
        };
        let mut outlets = Vec::with_capacity(self.channels);
        for index in 0..self.channels {
            let index = u16::try_from(index).context("channel index exceeds Modbus map")?;
            let base = CHANNEL_BASE
                .checked_add(
                    index
                        .checked_mul(CHANNEL_STRIDE)
                        .context("channel address overflow")?,
                )
                .context("channel address exceeds Modbus map")?;
            let registers = self.read_registers(base, 3).await?;
            outlets.push(OutletReading {
                hot_flow_lpm: f64::from(registers[0]) / 10.0,
                cold_flow_lpm: f64::from(registers[1]) / 10.0,
                mixed_temperature_c: signed_tenths(registers[2]),
            });
        }
        Ok((supply, outlets))
    }

    async fn read_registers(&mut self, address: u16, count: u16) -> Result<Vec<u16>> {
        let result = match timeout(
            IO_TIMEOUT,
            self.context().await?.read_input_registers(address, count),
        )
        .await
        {
            Err(_) => Err(anyhow!("timed out reading simulated Modbus registers")),
            Ok(Err(error)) => Err(anyhow!("read simulated Modbus registers: {error}")),
            Ok(Ok(Err(code))) => Err(anyhow!(
                "simulated Modbus device returned exception {code:?}"
            )),
            Ok(Ok(Ok(registers))) if registers.len() == usize::from(count) => Ok(registers),
            Ok(Ok(Ok(registers))) => Err(anyhow!(
                "simulated Modbus device returned {} registers; expected {count}",
                registers.len()
            )),
        };
        match result {
            Ok(registers) => Ok(registers),
            Err(error) => {
                self.context = None;
                Err(error)
            }
        }
    }

    pub async fn write_valves(&mut self, index: usize, demand: ValveDemand) -> Result<()> {
        let index = u16::try_from(index).context("channel index exceeds Modbus map")?;
        let address = CHANNEL_BASE
            .checked_add(
                index
                    .checked_mul(CHANNEL_STRIDE)
                    .context("channel address overflow")?,
            )
            .context("channel address exceeds Modbus map")?;
        let result = match timeout(
            IO_TIMEOUT,
            self.context()
                .await?
                .write_multiple_registers(address, &[demand.hot_per_mille, demand.cold_per_mille]),
        )
        .await
        {
            Err(_) => Err(anyhow!("timed out writing simulated valve registers")),
            Ok(Err(error)) => Err(anyhow!("write simulated valve registers: {error}")),
            Ok(Ok(Err(code))) => Err(anyhow!(
                "simulated Modbus device returned exception {code:?}"
            )),
            Ok(Ok(Ok(_))) => Ok(()),
        };
        if result.is_err() {
            self.context = None;
        }
        result
    }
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
        let mut client = tcp::connect_slave(simulator.address(), Slave(UNIT_ID))
            .await
            .unwrap();
        assert_eq!(
            client
                .read_holding_registers(CHANNEL_BASE, 2)
                .await
                .unwrap()
                .unwrap(),
            vec![500, 250]
        );
    }
}
