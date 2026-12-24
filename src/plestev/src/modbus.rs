use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, bail};
use thiserror::Error;
use tokio::time::timeout;
use tokio_modbus::{
    ExceptionCode,
    client::{Context as ModbusContext, tcp},
    prelude::{Reader, Slave, SlaveContext, Writer},
};

use crate::config::{OutletConfig, OutletKind};
use crate::controller::{OutletReading, SupplyReading, ValveDemand};
use plestev_devices::{
    RegisterRange, a20,
    bus::{Branch, DeviceId, FlowmeterId, default_valve_unit},
    k24::{self, INSTANTANEOUS_FLOW_RANGE, decode_flow_lpm},
};
use plestev_sim::{CHANNEL_BASE, CHANNEL_STRIDE, SUPPLY_BASE};

const IO_TIMEOUT: Duration = Duration::from_millis(400);

/// A Modbus exception answered by a unit; the connection stays usable.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{what} on unit {unit}: Modbus exception {code:?}")]
pub struct DeviceException {
    pub unit: u8,
    pub code: ExceptionCode,
    what: String,
}

/// A request that got no reply in time; the connection is dropped, so the next request
/// reconnects.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("timed out: {what} on unit {unit}")]
pub struct NoReply {
    pub unit: u8,
    what: String,
}

/// One Modbus TCP connection shared by every unit behind an endpoint. Requests run one at a
/// time; transport failures drop the connection so the next request reconnects.
pub struct Bus {
    endpoint: SocketAddr,
    timeout: Duration,
    context: Option<ModbusContext>,
}

impl Bus {
    pub fn new(endpoint: SocketAddr, timeout: Duration) -> Self {
        Self {
            endpoint,
            timeout,
            context: None,
        }
    }

    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    async fn context(&mut self) -> Result<ModbusContext> {
        match self.context.take() {
            Some(context) => Ok(context),
            None => {
                let endpoint = self.endpoint;
                timeout(self.timeout, tcp::connect(endpoint))
                    .await
                    .with_context(|| format!("timed out connecting to Modbus endpoint {endpoint}"))?
                    .with_context(|| format!("connect to Modbus endpoint {endpoint}"))
            }
        }
    }

    async fn transact<T>(
        &mut self,
        unit: u8,
        what: &str,
        request: impl AsyncFnOnce(&mut ModbusContext) -> tokio_modbus::Result<T>,
    ) -> Result<T> {
        let mut context = self.context().await?;
        context.set_slave(Slave(unit));
        let response = match timeout(self.timeout, request(&mut context)).await {
            Err(_) => {
                return Err(NoReply {
                    unit,
                    what: what.to_owned(),
                }
                .into());
            }
            Ok(Err(error)) => {
                return Err(anyhow::Error::new(error).context(format!("{what} on unit {unit}")));
            }
            Ok(Ok(response)) => response,
        };
        match response {
            Ok(value) => {
                self.context = Some(context);
                Ok(value)
            }
            Err(code) => {
                self.context = Some(context);
                Err(DeviceException {
                    unit,
                    code,
                    what: what.to_owned(),
                }
                .into())
            }
        }
    }

    pub async fn read_holding(&mut self, unit: u8, address: u16, count: u16) -> Result<Vec<u16>> {
        let what = format!("read holding registers {address:#06x}+{count}");
        let registers = self
            .transact(unit, &what, async |context| {
                context.read_holding_registers(address, count).await
            })
            .await?;
        self.expect_len(unit, &what, registers, count)
    }

    pub async fn read_input(&mut self, unit: u8, address: u16, count: u16) -> Result<Vec<u16>> {
        let what = format!("read input registers {address:#06x}+{count}");
        let registers = self
            .transact(unit, &what, async |context| {
                context.read_input_registers(address, count).await
            })
            .await?;
        self.expect_len(unit, &what, registers, count)
    }

    fn expect_len(
        &mut self,
        unit: u8,
        what: &str,
        registers: Vec<u16>,
        count: u16,
    ) -> Result<Vec<u16>> {
        if registers.len() != usize::from(count) {
            self.context = None;
            bail!("{what} on unit {unit}: got {} registers", registers.len());
        }
        Ok(registers)
    }

    async fn read_range(&mut self, unit: u8, range: RegisterRange) -> Result<Vec<u16>> {
        self.read_holding(unit, range.address, range.count).await
    }

    pub async fn write_register(&mut self, unit: u8, address: u16, value: u16) -> Result<()> {
        let what = format!("write register {address:#06x}={value}");
        self.transact(unit, &what, async |context| {
            context.write_single_register(address, value).await
        })
        .await
    }

    pub async fn write_registers(&mut self, unit: u8, address: u16, values: &[u16]) -> Result<()> {
        let what = format!("write registers {address:#06x}={values:?}");
        self.transact(unit, &what, async |context| {
            context.write_multiple_registers(address, values).await
        })
        .await
    }

    pub async fn read_flow_lpm(&mut self, unit: u8) -> Result<f64> {
        let registers = self.read_range(unit, INSTANTANEOUS_FLOW_RANGE).await?;
        decode_flow_lpm(&registers).with_context(|| format!("decode the flow of K24 unit {unit}"))
    }

    pub async fn read_flowmeter(&mut self, unit: u8) -> Result<k24::Snapshot> {
        let info = self.read_range(unit, k24::INFO_RANGE).await?;
        let flow = self.read_range(unit, INSTANTANEOUS_FLOW_RANGE).await?;
        k24::Snapshot::decode(&info, &flow)
            .with_context(|| format!("decode the registers of K24 unit {unit}"))
    }

    pub async fn read_valve(&mut self, unit: u8) -> Result<a20::Status> {
        let registers = self.read_range(unit, a20::STATUS_RANGE).await?;
        a20::Status::decode(&registers).context("decode A20-485 status")
    }

    /// Communication-loss delay (seconds) and the target applied when it expires.
    pub async fn read_valve_loss(&mut self, unit: u8) -> Result<(u16, u16)> {
        let registers = self.read_range(unit, a20::LOSS_RANGE).await?;
        Ok((registers[0], registers[1]))
    }

    /// Uses function 16: A20-485 valves do not answer function 6.
    pub async fn set_valve_target(&mut self, unit: u8, target: u16) -> Result<()> {
        self.write_registers(unit, a20::POSITION_SETTING, &[target])
            .await
    }
}

/// The controller's view of the simulated plant: unit 1 plus the per-channel meters and valves.
pub struct ModbusAdapter {
    bus: Bus,
    channels: Vec<ChannelLayout>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelLayout {
    Mixing,
    Clean,
}

impl ModbusAdapter {
    pub fn new(address: SocketAddr, channels: usize) -> Self {
        Self {
            bus: Bus::new(address, IO_TIMEOUT),
            channels: vec![ChannelLayout::Mixing; channels],
        }
    }

    pub fn for_outlets(address: SocketAddr, outlets: &[OutletConfig]) -> Self {
        Self {
            bus: Bus::new(address, IO_TIMEOUT),
            channels: outlets
                .iter()
                .map(|outlet| match &outlet.kind {
                    OutletKind::Mixing { .. } => ChannelLayout::Mixing,
                    OutletKind::Clean { .. } => ChannelLayout::Clean,
                })
                .collect(),
        }
    }

    /// Reads happen one device at a time because the units share a single bus connection.
    pub async fn read_all(&mut self) -> Result<(Option<SupplyReading>, Vec<OutletReading>)> {
        let supply = if self.channels.contains(&ChannelLayout::Mixing) {
            let registers = self.read_controller_inputs(SUPPLY_BASE, 4).await?;
            Some(SupplyReading {
                hot_temperature_c: signed_tenths(registers[0]),
                cold_temperature_c: signed_tenths(registers[1]),
                hot_pressure_kpa: f64::from(registers[2]),
                cold_pressure_kpa: f64::from(registers[3]),
            })
        } else {
            None
        };
        let mut outlets = Vec::with_capacity(self.channels.len());
        for index in 0..self.channels.len() {
            match self.channels[index] {
                ChannelLayout::Mixing => {
                    let temperature_register =
                        self.read_controller_inputs(channel_base(index)?, 1).await?;
                    let hot = self.read_meter(index, Branch::Hot).await?;
                    let cold = self.read_meter(index, Branch::Cold).await?;
                    outlets.push(OutletReading {
                        hot_flow_lpm: hot.flow_lpm,
                        cold_flow_lpm: cold.flow_lpm,
                        mixed_temperature_c: Some(signed_tenths(temperature_register[0])),
                        clean_flow_lpm: None,
                        cold_measured_liters: Some(cold.measured_liters),
                    });
                }
                ChannelLayout::Clean => {
                    let meter = self.read_meter(index, Branch::Hot).await?;
                    outlets.push(OutletReading {
                        hot_flow_lpm: 0.0,
                        cold_flow_lpm: 0.0,
                        mixed_temperature_c: None,
                        clean_flow_lpm: Some(meter.flow_lpm),
                        cold_measured_liters: None,
                    });
                }
            }
        }
        Ok((supply, outlets))
    }

    async fn read_controller_inputs(&mut self, address: u16, count: u16) -> Result<Vec<u16>> {
        self.bus
            .read_input(DeviceId::Controller.unit_id(), address, count)
            .await
    }

    async fn read_meter(&mut self, channel: usize, branch: Branch) -> Result<k24::Snapshot> {
        let meter =
            FlowmeterId::new(channel, branch).context("channel index exceeds K24 unit ID range")?;
        self.bus.read_flowmeter(meter.unit_id()).await
    }

    pub async fn write_valves(&mut self, index: usize, demand: ValveDemand) -> Result<()> {
        if self.channels.get(index) == Some(&ChannelLayout::Clean) {
            let unit = default_valve_unit(index, Branch::Hot)
                .context("channel exceeds valve unit ID range")?;
            let position = a20::encode_per_mille(demand.clean_per_mille)
                .context("clean-water valve demand exceeds 1000 per mille")?;
            return self.bus.set_valve_target(unit, position).await;
        }
        let target = |branch, per_mille| -> Result<_> {
            let unit =
                default_valve_unit(index, branch).context("channel exceeds valve unit ID range")?;
            let position =
                a20::encode_per_mille(per_mille).context("valve demand exceeds 1000 per mille")?;
            Ok((unit, position))
        };
        let (hot_unit, hot) = target(Branch::Hot, demand.hot_per_mille)?;
        let (cold_unit, cold) = target(Branch::Cold, demand.cold_per_mille)?;
        let hot_result = self.bus.set_valve_target(hot_unit, hot).await;
        if hot_result.is_err() && (hot != 0 || cold != 0) {
            return hot_result;
        }
        // A close request should reach the cold valve even if the hot valve didn't respond.
        let cold_result = self.bus.set_valve_target(cold_unit, cold).await;
        match (hot_result, cold_result) {
            (Err(hot), Err(cold)) => {
                Err(hot.context(format!("both valve writes failed; cold: {cold:#}")))
            }
            (hot, cold) => hot.and(cold),
        }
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
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    use super::*;
    use plestev_devices::curve::ValveFlowModel;
    use plestev_sim::{ChannelModel, PlantOptions, Simulator};
    use tokio_modbus::{client::tcp, prelude::Reader};

    #[test]
    fn decodes_twos_complement_temperature_registers() {
        assert_eq!(signed_tenths((-12_i16) as u16), -1.2);
    }

    #[tokio::test]
    async fn cancelling_a_read_discards_its_connection_before_the_next_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (request_seen, seen) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut abandoned, _) = listener.accept().await.unwrap();
            let mut first_request = [0; 12];
            abandoned.read_exact(&mut first_request).await.unwrap();
            request_seen.send(()).unwrap();

            let (mut reconnected, _) = listener.accept().await.unwrap();
            let mut second_request = [0; 12];
            reconnected.read_exact(&mut second_request).await.unwrap();
            assert_eq!(second_request[6..8], [50, 3]);

            let mut response = [0; 11];
            response[..2].copy_from_slice(&second_request[..2]);
            response[5] = 5;
            response[6..11].copy_from_slice(&[50, 3, 2, 0x12, 0x34]);
            reconnected.write_all(&response).await.unwrap();
        });

        let mut bus = Bus::new(endpoint, Duration::from_secs(5));
        {
            let request = bus.read_holding(50, 0, 1);
            tokio::pin!(request);
            tokio::select! {
                result = &mut request => panic!("read unexpectedly completed: {result:?}"),
                result = seen => result.unwrap(),
            }
        }

        assert_eq!(bus.read_holding(50, 0, 1).await.unwrap(), [0x1234]);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn adapter_reads_and_writes_through_real_loopback_modbus_tcp() {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
            channel_models: Vec::new(),
        })
        .await
        .unwrap();
        let mut adapter = ModbusAdapter::new(simulator.address(), 1);
        let (supply, channels) = adapter.read_all().await.unwrap();
        assert_eq!(supply.unwrap().hot_temperature_c, 60.0);
        assert_eq!(channels.len(), 1);
        adapter
            .write_valves(
                0,
                ValveDemand {
                    hot_per_mille: 500,
                    cold_per_mille: 250,
                    ..ValveDemand::default()
                },
            )
            .await
            .unwrap();

        // The simulated meters' readings creep up to the real flow over about 40 s.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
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
            crate::advance_test_time(Duration::from_millis(50)).await;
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
    async fn clean_channel_runs_without_shared_temperature_or_pressure_sensors() {
        let outlet = OutletConfig {
            id: "garden-tap".to_owned(),
            name: "Garden tap".to_owned(),
            default_flow_lpm: 5.0,
            max_flow_lpm: 8.0,
            max_run_seconds: 900,
            kind: OutletKind::Clean {
                branch: crate::config::SimulationValve::Linear,
            },
            simulation_flow_models: [ValveFlowModel::Linear, ValveFlowModel::Linear],
        };
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
            channel_models: vec![ChannelModel {
                mixing: false,
                hot: ValveFlowModel::Linear,
                cold: ValveFlowModel::Linear,
            }],
        })
        .await
        .unwrap();
        let mut adapter = ModbusAdapter::for_outlets(simulator.address(), &[outlet]);
        let (supply, initial) = adapter.read_all().await.unwrap();
        assert!(supply.is_none());
        assert_eq!(initial[0].clean_flow_lpm, Some(0.0));
        adapter
            .write_valves(
                0,
                ValveDemand {
                    clean_per_mille: 500,
                    ..ValveDemand::default()
                },
            )
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (supply, readings) = adapter.read_all().await.unwrap();
            assert!(supply.is_none());
            if readings[0].clean_flow_lpm.unwrap() > 2.0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "clean flow did not settle above 2 L/min: {readings:?}"
            );
            crate::advance_test_time(Duration::from_millis(50)).await;
        }
        let mut bus = Bus::new(simulator.address(), IO_TIMEOUT);
        assert!(bus.read_input(1, CHANNEL_BASE, 1).await.is_err());
        assert!(bus.read_valve(129).await.is_err());
        assert!(bus.read_flowmeter(3).await.is_err());
    }

    #[tokio::test]
    async fn bus_decodes_devices_and_reports_exceptions_as_typed_errors() {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
            channel_models: Vec::new(),
        })
        .await
        .unwrap();
        let mut bus = Bus::new(simulator.address(), IO_TIMEOUT);
        let error = bus.set_valve_target(128, 10_001).await.unwrap_err();
        let exception = error.downcast_ref::<DeviceException>().unwrap();
        assert_eq!(
            (exception.unit, exception.code),
            (128, ExceptionCode::IllegalDataValue)
        );
        assert!(bus.context.is_some(), "an exception must not drop the link");

        bus.set_valve_target(128, 2500).await.unwrap();
        let status = bus.read_valve(128).await.unwrap();
        assert_eq!(
            (status.address, status.target, status.error),
            (128, 2500, 0)
        );
        assert_eq!(bus.read_valve_loss(128).await.unwrap(), (0, 0));
        let meter = bus.read_flowmeter(2).await.unwrap();
        assert_eq!((meter.address, meter.baud_rate), (2, 9600));
        let missing = bus.read_valve(200).await.unwrap_err();
        assert_eq!(
            missing.downcast_ref::<DeviceException>().unwrap().code,
            ExceptionCode::GatewayTargetDevice
        );
    }

    #[tokio::test]
    async fn closing_still_reaches_the_cold_valve_if_the_hot_unit_is_missing() {
        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 16.0,
            channel_models: Vec::new(),
        })
        .await
        .unwrap();
        let mut client = tcp::connect_slave(simulator.address(), Slave(128))
            .await
            .unwrap();
        client
            .write_multiple_registers(0, &[254])
            .await
            .unwrap()
            .unwrap();
        client.set_slave(Slave(129));
        client
            .write_multiple_registers(1, &[5000])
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
