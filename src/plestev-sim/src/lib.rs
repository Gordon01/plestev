use std::{
    future::{Ready, ready},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use plestev_devices::{
    Device, Exception,
    bus::{Branch, DeviceId, FlowmeterId, MAX_CHANNELS},
    k24::K24Meter,
    read_range,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time,
};
use tokio_modbus::{
    ExceptionCode, Request, Response, SlaveRequest,
    server::{Service, tcp::Server},
};
use tracing::{debug, warn};

pub const SUPPLY_BASE: u16 = 0;
pub const CHANNEL_BASE: u16 = 100;
pub const CHANNEL_STRIDE: u16 = 10;

const DEFAULT_HOT_C: f64 = 60.0;
const DEFAULT_COLD_C: f64 = 12.0;
const DEFAULT_PRESSURE_KPA: f64 = 300.0;
const MAX_BRANCH_FLOW_LPM: f64 = 10.0;
const VALVE_FULL_SCALE: f64 = 1000.0;

#[derive(Clone, Debug)]
pub struct PlantOptions {
    pub channels: usize,
    pub capacity_lpm: f64,
}

impl PlantOptions {
    pub fn validate(&self) -> Result<()> {
        if self.channels == 0 || self.channels > MAX_CHANNELS {
            bail!("simulator channel count must be between 1 and {MAX_CHANNELS}");
        }
        if !self.capacity_lpm.is_finite() || self.capacity_lpm <= 0.0 {
            bail!("simulator capacity must be finite and positive");
        }
        CHANNEL_BASE
            .checked_add((self.channels as u16 - 1) * CHANNEL_STRIDE)
            .context("simulator channel map exceeds Modbus address space")?;
        Ok(())
    }
}

#[derive(Debug)]
struct Plant {
    options: PlantOptions,
    unix_time_s: f64,
    inlet_hot_c: f64,
    inlet_cold_c: f64,
    hot_pressure_kpa: f64,
    cold_pressure_kpa: f64,
    channels: Vec<Actuator>,
}

#[derive(Clone, Copy, Debug)]
struct Actuator {
    hot_command: u16,
    cold_command: u16,
    hot_position: f64,
    cold_position: f64,
    mixed_temperature_c: f64,
    hot_flowmeter: K24Meter,
    cold_flowmeter: K24Meter,
}

impl Actuator {
    fn new(channel: usize) -> Result<Self> {
        let meter = |branch| {
            FlowmeterId::new(channel, branch)
                .map(K24Meter::new)
                .context("channel exceeds the flowmeter unit ID range")
        };
        Ok(Self {
            hot_command: 0,
            cold_command: 0,
            hot_position: 0.0,
            cold_position: 0.0,
            mixed_temperature_c: DEFAULT_COLD_C,
            hot_flowmeter: meter(Branch::Hot)?,
            cold_flowmeter: meter(Branch::Cold)?,
        })
    }
}

impl Plant {
    /// `unix_time_s` seeds the clock exposed by the flowmeters; the plant advances it itself.
    fn new(options: PlantOptions, unix_time_s: f64) -> Result<Self> {
        options.validate()?;
        let channels = (0..options.channels)
            .map(Actuator::new)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            channels,
            options,
            unix_time_s,
            inlet_hot_c: DEFAULT_HOT_C,
            inlet_cold_c: DEFAULT_COLD_C,
            hot_pressure_kpa: DEFAULT_PRESSURE_KPA,
            cold_pressure_kpa: DEFAULT_PRESSURE_KPA,
        })
    }

    fn device_mut(&mut self, id: DeviceId) -> Option<&mut dyn Device> {
        match id {
            DeviceId::Controller => Some(self),
            DeviceId::Flowmeter(id) => {
                let channel = self.channels.get_mut(id.channel())?;
                Some(match id.branch() {
                    Branch::Hot => &mut channel.hot_flowmeter,
                    Branch::Cold => &mut channel.cold_flowmeter,
                })
            }
        }
    }

    fn step(&mut self, elapsed_seconds: f64) {
        self.unix_time_s += elapsed_seconds;
        let unix_time = self.unix_time_s as u32;
        let position_step = (elapsed_seconds * 700.0).max(0.0);
        for channel in &mut self.channels {
            channel.hot_position = approach(
                channel.hot_position,
                f64::from(channel.hot_command),
                position_step,
            );
            channel.cold_position = approach(
                channel.cold_position,
                f64::from(channel.cold_command),
                position_step,
            );
        }

        let pressure_scale = (self.hot_pressure_kpa.min(self.cold_pressure_kpa)
            / DEFAULT_PRESSURE_KPA)
            .clamp(0.0, 1.0)
            .sqrt();
        let proposed: Vec<(f64, f64)> = self
            .channels
            .iter()
            .map(|channel| {
                (
                    channel.hot_position / VALVE_FULL_SCALE * MAX_BRANCH_FLOW_LPM * pressure_scale,
                    channel.cold_position / VALVE_FULL_SCALE * MAX_BRANCH_FLOW_LPM * pressure_scale,
                )
            })
            .collect();
        let proposed_total: f64 = proposed.iter().map(|(hot, cold)| hot + cold).sum();
        let shared_scale = if proposed_total > self.options.capacity_lpm {
            self.options.capacity_lpm / proposed_total
        } else {
            1.0
        };

        for (channel, (hot, cold)) in self.channels.iter_mut().zip(proposed) {
            let hot_flow = hot * shared_scale;
            let cold_flow = cold * shared_scale;
            channel
                .hot_flowmeter
                .step(hot_flow, elapsed_seconds, unix_time);
            channel
                .cold_flowmeter
                .step(cold_flow, elapsed_seconds, unix_time);
            let total = hot_flow + cold_flow;
            let measured_temperature = if total > 0.05 {
                (hot_flow * self.inlet_hot_c + cold_flow * self.inlet_cold_c) / total
            } else {
                self.inlet_cold_c
            };
            let alpha = (elapsed_seconds / 0.4).clamp(0.0, 1.0);
            channel.mixed_temperature_c +=
                (measured_temperature - channel.mixed_temperature_c) * alpha;
        }
    }

    fn input_registers(&self) -> Vec<u16> {
        let mut registers = vec![0; usize::from(CHANNEL_BASE) + self.channels.len() * 10];
        registers[0] = encode_temperature(self.inlet_hot_c);
        registers[1] = encode_temperature(self.inlet_cold_c);
        registers[2] = encode_pressure(self.hot_pressure_kpa);
        registers[3] = encode_pressure(self.cold_pressure_kpa);
        for (index, channel) in self.channels.iter().enumerate() {
            let base = usize::from(CHANNEL_BASE + index as u16 * CHANNEL_STRIDE);
            registers[base] = encode_temperature(channel.mixed_temperature_c);
        }
        registers
    }

    fn holding_registers(&self) -> Vec<u16> {
        let mut registers = vec![0; usize::from(CHANNEL_BASE) + self.channels.len() * 10];
        for (index, channel) in self.channels.iter().enumerate() {
            let base = usize::from(CHANNEL_BASE + index as u16 * CHANNEL_STRIDE);
            registers[base] = channel.hot_command;
            registers[base + 1] = channel.cold_command;
        }
        registers
    }

    fn read_map_range(
        &self,
        address: u16,
        quantity: u16,
        supply_registers: u16,
        channel_registers: u16,
        registers: &[u16],
    ) -> Result<Vec<u16>, Exception> {
        let end = address
            .checked_add(quantity)
            .ok_or(Exception::IllegalDataAddress)?;
        let supply_range = address < supply_registers && end <= supply_registers;
        let channel_range = (0..self.channels.len()).any(|index| {
            let base = CHANNEL_BASE + index as u16 * CHANNEL_STRIDE;
            address >= base && end <= base + channel_registers
        });
        if !supply_range && !channel_range {
            return Err(Exception::IllegalDataAddress);
        }
        read_range(registers, address, quantity)
    }
}

/// The unit-1 controller: supply readings, mixed temperatures and valve commands.
impl Device for Plant {
    fn read_input(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        self.read_map_range(address, quantity, 4, 1, &self.input_registers())
    }

    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        self.read_map_range(address, quantity, 0, 2, &self.holding_registers())
    }

    fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<(), Exception> {
        let channel_index = address
            .checked_sub(CHANNEL_BASE)
            .map(|offset| usize::from(offset / CHANNEL_STRIDE))
            .ok_or(Exception::IllegalDataAddress)?;
        let channel_base = CHANNEL_BASE + channel_index as u16 * CHANNEL_STRIDE;
        if values.is_empty()
            || values.len() > 2
            || usize::from(address - channel_base) + values.len() > 2
            || values.iter().any(|value| *value > 1000)
        {
            return Err(Exception::IllegalDataAddress);
        }
        let channel = self
            .channels
            .get_mut(channel_index)
            .ok_or(Exception::IllegalDataAddress)?;
        for (index, value) in values.iter().copied().enumerate() {
            match address - channel_base + index as u16 {
                0 => channel.hot_command = value,
                1 => channel.cold_command = value,
                _ => unreachable!("holding register range validated above"),
            }
        }
        Ok(())
    }
}

fn approach(current: f64, target: f64, maximum_step: f64) -> f64 {
    if (target - current).abs() <= maximum_step {
        target
    } else {
        current + (target - current).signum() * maximum_step
    }
}

fn encode_temperature(celsius: f64) -> u16 {
    (celsius * 10.0).round() as i16 as u16
}

fn encode_pressure(kpa: f64) -> u16 {
    kpa.round().clamp(0.0, f64::from(u16::MAX)) as u16
}

#[derive(Clone)]
struct ModbusService(Arc<Mutex<Plant>>);

impl Service for ModbusService {
    type Request = SlaveRequest<'static>;
    type Response = Response;
    type Exception = ExceptionCode;
    type Future = Ready<std::result::Result<Response, ExceptionCode>>;

    fn call(&self, request: Self::Request) -> Self::Future {
        let SlaveRequest { slave, request } = request;
        let mut plant = self.0.lock().expect("simulated plant mutex poisoned");
        let response = DeviceId::from_unit_id(slave)
            .and_then(|id| plant.device_mut(id))
            .ok_or(ExceptionCode::GatewayTargetDevice)
            .and_then(|device| dispatch(device, request).map_err(exception_code));
        ready(response)
    }
}

fn dispatch(device: &mut dyn Device, request: Request<'_>) -> Result<Response, Exception> {
    match request {
        Request::ReadHoldingRegisters(address, quantity) => device
            .read_holding(address, quantity)
            .map(Response::ReadHoldingRegisters),
        Request::ReadInputRegisters(address, quantity) => device
            .read_input(address, quantity)
            .map(Response::ReadInputRegisters),
        Request::WriteSingleRegister(address, value) => device
            .write_registers(address, &[value])
            .map(|()| Response::WriteSingleRegister(address, value)),
        Request::WriteMultipleRegisters(address, values) => device
            .write_registers(address, &values)
            .map(|()| Response::WriteMultipleRegisters(address, values.len() as u16)),
        _ => Err(Exception::IllegalFunction),
    }
}

fn exception_code(exception: Exception) -> ExceptionCode {
    match exception {
        Exception::IllegalFunction => ExceptionCode::IllegalFunction,
        Exception::IllegalDataAddress => ExceptionCode::IllegalDataAddress,
    }
}

pub struct Simulator {
    address: SocketAddr,
    state: Arc<Mutex<Plant>>,
    server_task: JoinHandle<()>,
    simulation_task: JoinHandle<()>,
}

impl Simulator {
    pub async fn start(options: PlantOptions) -> Result<Self> {
        let unix_time_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let plant = Plant::new(options, unix_time_s)?;
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .context("bind loopback Modbus simulator")?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(plant));
        let server_state = Arc::clone(&state);
        let server_task = tokio::spawn(async move {
            let server = Server::new(listener);
            let on_connected = move |stream: TcpStream, _peer| {
                let service = ModbusService(Arc::clone(&server_state));
                async move { Ok::<_, io::Error>(Some((service, stream))) }
            };
            if let Err(error) = server
                .serve(
                    &on_connected,
                    |error| warn!(%error, "simulator client failed"),
                )
                .await
            {
                warn!(%error, "simulator server stopped");
            }
        });

        let simulation_state = Arc::clone(&state);
        let simulation_task = tokio::spawn(async move {
            let mut ticker = time::interval(Duration::from_millis(50));
            let mut previous = time::Instant::now();
            loop {
                ticker.tick().await;
                let elapsed = previous.elapsed().as_secs_f64();
                previous = time::Instant::now();
                if let Ok(mut plant) = simulation_state.lock() {
                    plant.step(elapsed);
                }
            }
        });

        debug!(%address, "started loopback Modbus simulator");
        Ok(Self {
            address,
            state,
            server_task,
            simulation_task,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn channel_count(&self) -> usize {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .channels
            .len()
    }

    #[cfg(test)]
    pub fn set_supply(&self, hot_c: f64, cold_c: f64, hot_kpa: f64, cold_kpa: f64) {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        plant.inlet_hot_c = hot_c;
        plant.inlet_cold_c = cold_c;
        plant.hot_pressure_kpa = hot_kpa;
        plant.cold_pressure_kpa = cold_kpa;
    }

    #[cfg(test)]
    pub fn set_capacity(&self, capacity_lpm: f64) {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .options
            .capacity_lpm = capacity_lpm;
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        self.server_task.abort();
        self.simulation_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plestev_devices::k24::{INSTANTANEOUS_FLOW_RANGE, decode_flow_lpm, reg};

    fn plant(channels: usize, capacity_lpm: f64) -> Plant {
        Plant::new(
            PlantOptions {
                channels,
                capacity_lpm,
            },
            1_000.0,
        )
        .unwrap()
    }

    fn flow_lpm(plant: &mut Plant, channel: usize, branch: Branch) -> f64 {
        let id = DeviceId::Flowmeter(FlowmeterId::new(channel, branch).unwrap());
        let range = INSTANTANEOUS_FLOW_RANGE;
        let registers = plant
            .device_mut(id)
            .unwrap()
            .read_holding(range.address, range.count)
            .unwrap();
        decode_flow_lpm(&registers).unwrap()
    }

    #[test]
    fn input_registers_use_the_documented_fixed_point_encodings() {
        assert_eq!(encode_temperature(-1.2), (-12_i16) as u16);
        assert_eq!(encode_pressure(300.0), 300);
    }

    #[test]
    fn plant_temperature_registers_keep_channels_at_ten_register_intervals() {
        let mut plant = plant(2, 20.0);
        plant.channels[0].mixed_temperature_c = 35.5;
        plant.channels[1].mixed_temperature_c = 37.5;
        let registers = plant.input_registers();
        assert_eq!(registers[100], 355);
        assert_eq!(registers[110], 375);
        assert!(plant.read_input(101, 1).is_err());
    }

    #[test]
    fn total_flow_is_limited_by_shared_capacity() {
        let mut plant = plant(2, 4.0);
        for channel in &mut plant.channels {
            channel.hot_command = 500;
            channel.cold_command = 500;
        }
        plant.step(2.0);
        let total: f64 = (0..2)
            .flat_map(|channel| [(channel, Branch::Hot), (channel, Branch::Cold)])
            .map(|(channel, branch)| flow_lpm(&mut plant, channel, branch))
            .sum();
        assert!((total - 4.0).abs() < 0.01);
    }

    #[test]
    fn flowmeters_report_their_branch_flow_and_the_simulated_clock() {
        let mut plant = plant(2, 40.0);
        plant.write_registers(110, &[500, 300]).unwrap();
        plant.step(2.5);
        assert_eq!(flow_lpm(&mut plant, 0, Branch::Hot), 0.0);
        assert_eq!(flow_lpm(&mut plant, 1, Branch::Hot), 5.0);
        assert_eq!(flow_lpm(&mut plant, 1, Branch::Cold), 3.0);
        let id = DeviceId::Flowmeter(FlowmeterId::new(1, Branch::Cold).unwrap());
        let timestamp = plant
            .device_mut(id)
            .unwrap()
            .read_holding(reg::TIMESTAMP as u16, 2)
            .unwrap();
        assert_eq!(timestamp, [0, 1002]);
    }

    #[test]
    fn devices_missing_from_the_plant_are_not_addressable() {
        let mut plant = plant(1, 10.0);
        assert!(plant.device_mut(DeviceId::Controller).is_some());
        let absent = FlowmeterId::new(1, Branch::Hot).unwrap();
        assert!(plant.device_mut(DeviceId::Flowmeter(absent)).is_none());
    }

    #[test]
    fn invalid_ranges_and_valves_are_rejected_without_partial_writes() {
        let mut plant = plant(1, 10.0);
        assert!(plant.read_input(4, 1).is_err());
        assert!(plant.read_holding(102, 1).is_err());
        assert!(plant.write_registers(100, &[500, 1001]).is_err());
        assert_eq!(plant.holding_registers()[100..102], [0, 0]);
        assert!(plant.write_registers(101, &[500, 300]).is_err());
        assert_eq!(plant.holding_registers()[100..102], [0, 0]);
    }

    #[tokio::test]
    async fn serves_real_modbus_tcp_on_an_ephemeral_loopback_port() {
        use tokio_modbus::{client::tcp, prelude::*};

        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 20.0,
        })
        .await
        .unwrap();
        let controller = DeviceId::Controller.unit_id();
        let hot_meter = FlowmeterId::new(0, Branch::Hot).unwrap().unit_id();
        let mut client = tcp::connect_slave(simulator.address(), Slave(controller))
            .await
            .unwrap();
        let supply = client.read_input_registers(0, 4).await.unwrap().unwrap();
        assert_eq!(supply.len(), 4);
        assert_eq!(supply[0] as i16, 600);
        assert_eq!(supply[1] as i16, 120);

        client
            .write_multiple_registers(100, &[500, 300])
            .await
            .unwrap()
            .unwrap();
        let commands = client
            .read_holding_registers(100, 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(commands, vec![500, 300]);

        client.set_slave(Slave(hot_meter));
        let range = INSTANTANEOUS_FLOW_RANGE;
        let deadline = time::Instant::now() + Duration::from_secs(5);
        loop {
            let registers = client
                .read_holding_registers(range.address, range.count)
                .await
                .unwrap()
                .unwrap();
            if decode_flow_lpm(&registers) == Some(5.0) {
                break;
            }
            assert!(time::Instant::now() < deadline, "flow never settled");
            time::sleep(Duration::from_millis(20)).await;
        }

        let write = client.write_single_register(reg::ADDRESS as u16, 9).await;
        assert_eq!(write.unwrap(), Err(ExceptionCode::IllegalFunction));
        client.set_slave(Slave(hot_meter + 100));
        let unknown = client.read_holding_registers(0, 1).await;
        assert_eq!(unknown.unwrap(), Err(ExceptionCode::GatewayTargetDevice));
    }
}
