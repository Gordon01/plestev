use std::{
    future::{Ready, ready},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU8,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use plestev_devices::{
    Device, Exception,
    a20::{self, Valve},
    bus::{Branch, DeviceId, FlowmeterId, MAX_CHANNELS, default_valve_unit},
    curve::ValveFlowModel,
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

pub mod gateway;

pub const SUPPLY_BASE: u16 = 0;
pub const CHANNEL_BASE: u16 = 100;
pub const CHANNEL_STRIDE: u16 = 10;

const DEFAULT_HOT_C: f64 = 60.0;
const DEFAULT_COLD_C: f64 = 12.0;
const DEFAULT_PRESSURE_KPA: f64 = 300.0;

#[derive(Clone, Debug)]
pub struct PlantOptions {
    pub channels: usize,
    pub capacity_lpm: f64,
    pub channel_models: Vec<ChannelModel>,
}

#[derive(Clone, Debug)]
pub struct ChannelModel {
    pub mixing: bool,
    pub hot: ValveFlowModel,
    pub cold: ValveFlowModel,
}

impl PlantOptions {
    pub fn validate(&self) -> Result<()> {
        if self.channels == 0 || self.channels > MAX_CHANNELS {
            bail!("simulator channel count must be between 1 and {MAX_CHANNELS}");
        }
        if !self.capacity_lpm.is_finite() || self.capacity_lpm <= 0.0 {
            bail!("simulator capacity must be finite and positive");
        }
        if !self.channel_models.is_empty() && self.channel_models.len() != self.channels {
            bail!("simulator channel model count must match the configured channels");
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
    valve_speed: NonZeroU8,
    unix_time_s: f64,
    inlet_hot_c: f64,
    inlet_cold_c: f64,
    hot_pressure_kpa: f64,
    cold_pressure_kpa: f64,
    channels: Vec<Actuator>,
}

#[derive(Debug)]
struct Actuator {
    hot_valve: Valve,
    cold_valve: Valve,
    channel_model: ChannelModel,
    last_positions: [f64; 2],
    opening: [bool; 2],
    mixed_temperature_c: f64,
    hot_flowmeter: K24Meter,
    cold_flowmeter: K24Meter,
}

impl Actuator {
    fn new(channel: usize, channel_model: ChannelModel) -> Result<Self> {
        let meter = |branch| {
            FlowmeterId::new(channel, branch)
                .map(K24Meter::new)
                .context("channel exceeds the flowmeter unit ID range")
        };
        let valve = |branch| {
            default_valve_unit(channel, branch)
                .and_then(Valve::new)
                .context("channel exceeds the valve unit ID range")
        };
        Ok(Self {
            hot_valve: valve(Branch::Hot)?,
            cold_valve: valve(Branch::Cold)?,
            channel_model,
            last_positions: [0.0; 2],
            opening: [true; 2],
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
        let channel_models = if options.channel_models.is_empty() {
            vec![
                ChannelModel {
                    mixing: true,
                    hot: ValveFlowModel::Linear,
                    cold: ValveFlowModel::Linear,
                };
                options.channels
            ]
        } else {
            options.channel_models.clone()
        };
        let channels = channel_models
            .into_iter()
            .enumerate()
            .map(|(index, model)| Actuator::new(index, model))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            channels,
            options,
            valve_speed: NonZeroU8::MIN,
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
            DeviceId::Flowmeter(id) => self.flowmeter_mut(id).map(|meter| meter as _),
        }
    }

    fn flowmeter_mut(&mut self, id: FlowmeterId) -> Option<&mut K24Meter> {
        let channel = self.channels.get_mut(id.channel())?;
        match id.branch() {
            Branch::Hot => Some(&mut channel.hot_flowmeter),
            Branch::Cold if channel.channel_model.mixing => Some(&mut channel.cold_flowmeter),
            Branch::Cold => None,
        }
    }

    fn valves_mut(&mut self) -> impl Iterator<Item = &mut Valve> {
        self.channels.iter_mut().flat_map(|channel| {
            std::iter::once(&mut channel.hot_valve).chain(
                channel
                    .channel_model
                    .mixing
                    .then_some(&mut channel.cold_valve),
            )
        })
    }

    /// `Ok(None)` sends no reply.
    fn serve(&mut self, unit: u8, request: Request<'_>) -> Result<Option<Response>, ExceptionCode> {
        if let Some(device) = DeviceId::from_unit_id(unit).and_then(|id| self.device_mut(id)) {
            return dispatch(device, request);
        }

        let new_address = match &request {
            Request::WriteMultipleRegisters(a20::ADDRESS, values) => values.first().copied(),
            _ => None,
        };
        let address_in_use = new_address
            .and_then(|value| u8::try_from(value).ok())
            .filter(|&value| value != unit)
            .is_some_and(|new_unit| {
                DeviceId::from_unit_id(new_unit).is_some_and(|id| self.device_mut(id).is_some())
                    || self.valves_mut().any(|valve| valve.unit() == new_unit)
            });
        let valve = self
            .valves_mut()
            .find(|valve| valve.unit() == unit)
            .ok_or(ExceptionCode::GatewayTargetDevice)?;
        if address_in_use {
            return Err(ExceptionCode::IllegalDataValue);
        }
        dispatch(valve, request)
    }

    fn step(&mut self, elapsed_seconds: f64) {
        self.unix_time_s += elapsed_seconds;
        let unix_time = self.unix_time_s as u32;
        let travel = elapsed_seconds * f64::from(self.valve_speed.get());
        for valve in self.valves_mut() {
            valve.step(travel);
        }

        let pressure_scale = (self.hot_pressure_kpa.min(self.cold_pressure_kpa)
            / DEFAULT_PRESSURE_KPA)
            .clamp(0.0, 1.0)
            .sqrt();
        let proposed: Vec<(f64, f64)> = self
            .channels
            .iter_mut()
            .map(|channel| {
                let positions = [channel.hot_valve.opening(), channel.cold_valve.opening()];
                for (index, position) in positions.into_iter().enumerate() {
                    if position > channel.last_positions[index] {
                        channel.opening[index] = true;
                    } else if position < channel.last_positions[index] {
                        channel.opening[index] = false;
                    }
                    channel.last_positions[index] = position;
                }
                let hot = channel
                    .channel_model
                    .hot
                    .flow_at(positions[0] * 100.0, channel.opening[0])
                    * if channel.channel_model.mixing {
                        pressure_scale
                    } else {
                        1.0
                    };
                let cold = if channel.channel_model.mixing {
                    channel
                        .channel_model
                        .cold
                        .flow_at(positions[1] * 100.0, channel.opening[1])
                        * pressure_scale
                } else {
                    0.0
                };
                (hot, cold)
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
            if channel.channel_model.mixing {
                let base = usize::from(CHANNEL_BASE + index as u16 * CHANNEL_STRIDE);
                registers[base] = encode_temperature(channel.mixed_temperature_c);
            }
        }
        registers
    }
}

/// The unit-1 controller: supply readings and mixed temperatures.
impl Device for Plant {
    fn read_input(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        let supply_range = address < 4 && quantity <= 4 - address;
        let channel_range = quantity == 1
            && (0..self.channels.len()).any(|index| {
                self.channels[index].channel_model.mixing
                    && address == CHANNEL_BASE + index as u16 * CHANNEL_STRIDE
            });
        if !supply_range && !channel_range {
            return Err(Exception::IllegalDataAddress);
        }
        read_range(&self.input_registers(), address, quantity)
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
    type Response = Option<Response>;
    type Exception = ExceptionCode;
    type Future = Ready<std::result::Result<Option<Response>, ExceptionCode>>;

    fn call(&self, request: Self::Request) -> Self::Future {
        let SlaveRequest { slave, request } = request;
        let mut plant = self.0.lock().expect("simulated plant mutex poisoned");
        ready(plant.serve(slave, request))
    }
}

fn dispatch(
    device: &mut dyn Device,
    request: Request<'_>,
) -> Result<Option<Response>, ExceptionCode> {
    let result = match request {
        Request::ReadHoldingRegisters(address, quantity) => device
            .read_holding(address, quantity)
            .map(Response::ReadHoldingRegisters),
        Request::ReadInputRegisters(address, quantity) => device
            .read_input(address, quantity)
            .map(Response::ReadInputRegisters),
        Request::WriteSingleRegister(address, value) => device
            .write_register(address, value)
            .map(|()| Response::WriteSingleRegister(address, value)),
        Request::WriteMultipleRegisters(address, values) => device
            .write_registers(address, &values)
            .map(|()| Response::WriteMultipleRegisters(address, values.len() as u16)),
        _ => Err(Exception::IllegalFunction),
    };
    match result {
        Ok(response) => Ok(Some(response)),
        Err(Exception::NoReply) => Ok(None),
        Err(Exception::IllegalFunction) => Err(ExceptionCode::IllegalFunction),
        Err(Exception::IllegalDataAddress) => Err(ExceptionCode::IllegalDataAddress),
        Err(Exception::IllegalDataValue) => Err(ExceptionCode::IllegalDataValue),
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
        Self::start_with_valve_speed(options, NonZeroU8::MIN).await
    }

    /// Speed up valve travel for bench tests without accelerating the meter clock or volume.
    pub async fn start_with_valve_speed(options: PlantOptions, speed: NonZeroU8) -> Result<Self> {
        let unix_time_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let mut plant = Plant::new(options, unix_time_s)?;
        plant.valve_speed = speed;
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

    /// Makes the valve's controller restart at each of its next `reversals` moves against both
    /// the drive's last motion and the controller's last move, as the bench valve's did.
    pub fn restart_valve_on_reversals(&self, unit: u8, reversals: u8) -> Result<()> {
        self.change_valve(unit, |valve| valve.restart_on_reversals(reversals))
    }

    /// Leaves the valve's next `reads` reads unanswered, as the bench valve left one at a few
    /// of its restarts.
    pub fn leave_valve_reads_unanswered(&self, unit: u8, reads: u8) -> Result<()> {
        self.change_valve(unit, |valve| valve.leave_reads_unanswered(reads))
    }

    /// Makes the meter sense no flow for `seconds` while it keeps answering, as bench meter 50
    /// did with water running.
    pub fn drop_out_flowmeter(&self, unit: u8, seconds: f64) -> Result<()> {
        self.change_flowmeter(unit, |meter| meter.drop_out(seconds))
    }

    /// Leaves the meter's next `reads` reads unanswered, as bench meter 50 left one.
    pub fn leave_flowmeter_reads_unanswered(&self, unit: u8, reads: u8) -> Result<()> {
        self.change_flowmeter(unit, |meter| meter.leave_reads_unanswered(reads))
    }

    fn change_flowmeter(&self, unit: u8, change: impl FnOnce(&mut K24Meter)) -> Result<()> {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        let meter = match DeviceId::from_unit_id(unit) {
            Some(DeviceId::Flowmeter(id)) => plant.flowmeter_mut(id),
            _ => None,
        }
        .with_context(|| format!("the simulator has no flowmeter with unit ID {unit}"))?;
        change(meter);
        Ok(())
    }

    fn change_valve(&self, unit: u8, change: impl FnOnce(&mut Valve)) -> Result<()> {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        let valve = plant
            .valves_mut()
            .find(|valve| valve.unit() == unit)
            .with_context(|| format!("the simulator has no valve with unit ID {unit}"))?;
        change(valve);
        Ok(())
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
                channel_models: Vec::new(),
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
        for valve in plant.valves_mut() {
            valve
                .write_registers(a20::POSITION_SETTING, &[5000])
                .unwrap();
        }
        // Long enough for the meters' readings to catch up.
        plant.step(60.0);
        let total: f64 = (0..2)
            .flat_map(|channel| [(channel, Branch::Hot), (channel, Branch::Cold)])
            .map(|(channel, branch)| flow_lpm(&mut plant, channel, branch))
            .sum();
        assert!((total - 4.0).abs() < 0.01);
    }

    #[test]
    fn flowmeters_report_their_branch_flow_and_the_simulated_clock() {
        let mut plant = plant(2, 40.0);
        plant.channels[1]
            .hot_valve
            .write_registers(a20::POSITION_SETTING, &[5000])
            .unwrap();
        plant.channels[1]
            .cold_valve
            .write_registers(a20::POSITION_SETTING, &[3000])
            .unwrap();
        plant.step(10.0);
        assert_eq!(flow_lpm(&mut plant, 0, Branch::Hot), 0.0);
        // The readings are still creeping up to the real flow.
        let hot = flow_lpm(&mut plant, 1, Branch::Hot);
        assert!(hot > 3.0 && hot < 5.0, "{hot}");
        plant.step(60.0);
        assert_eq!(flow_lpm(&mut plant, 1, Branch::Hot), 5.0);
        assert_eq!(flow_lpm(&mut plant, 1, Branch::Cold), 3.0);
        let id = DeviceId::Flowmeter(FlowmeterId::new(1, Branch::Cold).unwrap());
        let timestamp = plant
            .device_mut(id)
            .unwrap()
            .read_holding(reg::TIMESTAMP as u16, 2)
            .unwrap();
        assert_eq!(timestamp, [0, 1070]);
    }

    #[test]
    fn devices_missing_from_the_plant_are_not_addressable() {
        let mut plant = plant(1, 10.0);
        assert!(plant.device_mut(DeviceId::Controller).is_some());
        let absent = FlowmeterId::new(1, Branch::Hot).unwrap();
        assert!(plant.device_mut(DeviceId::Flowmeter(absent)).is_none());
    }

    #[test]
    fn clean_channel_has_one_meter_and_is_independent_of_mixing_supply_sensors() {
        let mut plant = Plant::new(
            PlantOptions {
                channels: 1,
                capacity_lpm: 10.0,
                channel_models: vec![ChannelModel {
                    mixing: false,
                    hot: ValveFlowModel::Linear,
                    cold: ValveFlowModel::Linear,
                }],
            },
            1_000.0,
        )
        .unwrap();
        let hot_meter = FlowmeterId::new(0, Branch::Hot).unwrap();
        let cold_meter = FlowmeterId::new(0, Branch::Cold).unwrap();
        assert!(plant.device_mut(DeviceId::Flowmeter(hot_meter)).is_some());
        assert!(plant.device_mut(DeviceId::Flowmeter(cold_meter)).is_none());
        assert!(plant.read_input(CHANNEL_BASE, 1).is_err());
        plant.inlet_hot_c = 0.0;
        plant.inlet_cold_c = 0.0;
        plant.hot_pressure_kpa = 0.0;
        plant.cold_pressure_kpa = 0.0;
        plant.channels[0]
            .hot_valve
            .write_registers(a20::POSITION_SETTING, &[5000])
            .unwrap();
        plant.step(60.0);
        assert_eq!(flow_lpm(&mut plant, 0, Branch::Hot), 5.0);
    }

    #[test]
    fn controller_has_no_legacy_valve_registers() {
        let plant = plant(1, 10.0);
        assert!(plant.read_input(4, 1).is_err());
        assert_eq!(plant.read_holding(100, 2), Err(Exception::IllegalFunction));
    }

    #[tokio::test]
    async fn serves_real_modbus_tcp_on_an_ephemeral_loopback_port() {
        use tokio_modbus::{client::tcp, prelude::*};

        let simulator = Simulator::start(PlantOptions {
            channels: 1,
            capacity_lpm: 20.0,
            channel_models: Vec::new(),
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

        client.set_slave(Slave(128));
        for occupied in [controller, hot_meter, 129] {
            assert_eq!(
                client
                    .write_multiple_registers(0, &[u16::from(occupied)])
                    .await
                    .unwrap(),
                Err(ExceptionCode::IllegalDataValue)
            );
        }
        client
            .write_multiple_registers(0, &[254, 5000])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            client.read_holding_registers(0, 1).await.unwrap(),
            Err(ExceptionCode::GatewayTargetDevice)
        );
        client.set_slave(Slave(254));
        assert_eq!(
            client.read_holding_registers(0, 2).await.unwrap().unwrap(),
            [254, 5000]
        );

        client.set_slave(Slave(hot_meter));
        let range = INSTANTANEOUS_FLOW_RANGE;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let registers = client
                .read_holding_registers(range.address, range.count)
                .await
                .unwrap()
                .unwrap();
            if decode_flow_lpm(&registers).is_ok_and(|flow| flow > 0.0) {
                break;
            }
            assert!(time::Instant::now() < deadline, "flow never started");
            time::sleep(Duration::from_millis(20)).await;
        }

        let write = client.write_single_register(reg::ADDRESS as u16, 9).await;
        assert_eq!(write.unwrap(), Err(ExceptionCode::IllegalFunction));
        client.set_slave(Slave(hot_meter + 100));
        let unknown = client.read_holding_registers(0, 1).await;
        assert_eq!(unknown.unwrap(), Err(ExceptionCode::GatewayTargetDevice));

        client.set_slave(Slave(254));
        let ignored = time::timeout(
            Duration::from_millis(200),
            client.write_single_register(a20::POSITION_SETTING, 0),
        );
        assert!(
            ignored.await.is_err(),
            "function 6 to a valve must get no reply"
        );
    }
}
