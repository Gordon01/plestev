use std::{
    future::{Ready, ready},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time,
};
use tokio_modbus::{
    ExceptionCode, Request, Response,
    server::{Service, tcp::Server},
};
use tracing::{debug, warn};

pub const UNIT_ID: u8 = 1;
pub const SUPPLY_BASE: u16 = 0;
pub const CHANNEL_BASE: u16 = 100;
pub const CHANNEL_STRIDE: u16 = 10;

const DEFAULT_HOT_C: f64 = 60.0;
const DEFAULT_COLD_C: f64 = 12.0;
const DEFAULT_PRESSURE_KPA: f64 = 300.0;
const MAX_BRANCH_FLOW_LPM: f64 = 10.0;
const VALVE_FULL_SCALE: f64 = 1000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChannelReading {
    pub hot_flow_lpm: f64,
    pub cold_flow_lpm: f64,
    pub mixed_temperature_c: f64,
}

#[derive(Clone, Debug)]
pub struct PlantOptions {
    pub channels: usize,
    pub capacity_lpm: f64,
}

impl PlantOptions {
    pub fn validate(&self) -> Result<()> {
        if self.channels == 0 || self.channels > 100 {
            bail!("simulator channel count must be between 1 and 100");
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
    inlet_hot_c: f64,
    inlet_cold_c: f64,
    hot_pressure_kpa: f64,
    cold_pressure_kpa: f64,
    channels: Vec<Actuator>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Actuator {
    hot_command: u16,
    cold_command: u16,
    hot_position: f64,
    cold_position: f64,
    reading: ChannelReading,
}

impl Plant {
    fn new(options: PlantOptions) -> Self {
        Self {
            channels: vec![
                Actuator {
                    reading: ChannelReading {
                        mixed_temperature_c: DEFAULT_COLD_C,
                        ..ChannelReading::default()
                    },
                    ..Actuator::default()
                };
                options.channels
            ],
            options,
            inlet_hot_c: DEFAULT_HOT_C,
            inlet_cold_c: DEFAULT_COLD_C,
            hot_pressure_kpa: DEFAULT_PRESSURE_KPA,
            cold_pressure_kpa: DEFAULT_PRESSURE_KPA,
        }
    }

    fn step(&mut self, elapsed_seconds: f64) {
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
            let total = hot_flow + cold_flow;
            let measured_temperature = if total > 0.05 {
                (hot_flow * self.inlet_hot_c + cold_flow * self.inlet_cold_c) / total
            } else {
                self.inlet_cold_c
            };
            let alpha = (elapsed_seconds / 0.4).clamp(0.0, 1.0);
            channel.reading.hot_flow_lpm = hot_flow;
            channel.reading.cold_flow_lpm = cold_flow;
            channel.reading.mixed_temperature_c +=
                (measured_temperature - channel.reading.mixed_temperature_c) * alpha;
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
            registers[base] = encode_flow(channel.reading.hot_flow_lpm);
            registers[base + 1] = encode_flow(channel.reading.cold_flow_lpm);
            registers[base + 2] = encode_temperature(channel.reading.mixed_temperature_c);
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

    fn write_holding_registers(&mut self, address: u16, values: &[u16]) -> bool {
        let Some(channel_index) = address
            .checked_sub(CHANNEL_BASE)
            .map(|offset| usize::from(offset / CHANNEL_STRIDE))
        else {
            return false;
        };
        let channel_base = CHANNEL_BASE + channel_index as u16 * CHANNEL_STRIDE;
        if values.is_empty()
            || values.len() > 2
            || address < channel_base
            || usize::from(address - channel_base) + values.len() > 2
            || values.iter().any(|value| *value > 1000)
        {
            return false;
        }
        let Some(channel) = self.channels.get_mut(channel_index) else {
            return false;
        };
        for (index, value) in values.iter().copied().enumerate() {
            match address - channel_base + index as u16 {
                0 => channel.hot_command = value,
                1 => channel.cold_command = value,
                _ => unreachable!("holding register range validated above"),
            }
        }
        true
    }

    fn read_input_registers(
        &self,
        address: u16,
        quantity: u16,
    ) -> std::result::Result<Vec<u16>, ExceptionCode> {
        self.read_map_range(address, quantity, 4, 3, &self.input_registers())
    }

    fn read_holding_registers(
        &self,
        address: u16,
        quantity: u16,
    ) -> std::result::Result<Vec<u16>, ExceptionCode> {
        self.read_map_range(address, quantity, 0, 2, &self.holding_registers())
    }

    fn read_map_range(
        &self,
        address: u16,
        quantity: u16,
        supply_registers: u16,
        channel_registers: u16,
        registers: &[u16],
    ) -> std::result::Result<Vec<u16>, ExceptionCode> {
        let end = address
            .checked_add(quantity)
            .ok_or(ExceptionCode::IllegalDataAddress)?;
        let supply_range = address < supply_registers && end <= supply_registers;
        let channel_range = (0..self.channels.len()).any(|index| {
            let base = CHANNEL_BASE + index as u16 * CHANNEL_STRIDE;
            address >= base && end <= base + channel_registers
        });
        if quantity == 0 || (!supply_range && !channel_range) {
            return Err(ExceptionCode::IllegalDataAddress);
        }
        read_range(registers, address, quantity)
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

fn encode_flow(lpm: f64) -> u16 {
    (lpm * 10.0).round().clamp(0.0, f64::from(u16::MAX)) as u16
}

#[derive(Clone)]
struct ModbusService(Arc<Mutex<Plant>>);

impl Service for ModbusService {
    type Request = Request<'static>;
    type Response = Response;
    type Exception = ExceptionCode;
    type Future = Ready<std::result::Result<Response, ExceptionCode>>;

    fn call(&self, request: Self::Request) -> Self::Future {
        let response = match request {
            Request::ReadInputRegisters(address, quantity) => {
                let plant = self.0.lock().expect("simulated plant mutex poisoned");
                plant
                    .read_input_registers(address, quantity)
                    .map(Response::ReadInputRegisters)
            }
            Request::ReadHoldingRegisters(address, quantity) => {
                let plant = self.0.lock().expect("simulated plant mutex poisoned");
                plant
                    .read_holding_registers(address, quantity)
                    .map(Response::ReadHoldingRegisters)
            }
            Request::WriteSingleRegister(address, value) => {
                let mut plant = self.0.lock().expect("simulated plant mutex poisoned");
                if plant.write_holding_registers(address, &[value]) {
                    Ok(Response::WriteSingleRegister(address, value))
                } else {
                    Err(ExceptionCode::IllegalDataAddress)
                }
            }
            Request::WriteMultipleRegisters(address, values) => {
                let mut plant = self.0.lock().expect("simulated plant mutex poisoned");
                if plant.write_holding_registers(address, &values) {
                    Ok(Response::WriteMultipleRegisters(
                        address,
                        values.len() as u16,
                    ))
                } else {
                    Err(ExceptionCode::IllegalDataAddress)
                }
            }
            _ => Err(ExceptionCode::IllegalFunction),
        };
        ready(response)
    }
}

fn read_range(
    registers: &[u16],
    address: u16,
    quantity: u16,
) -> std::result::Result<Vec<u16>, ExceptionCode> {
    let start = usize::from(address);
    let end = start
        .checked_add(usize::from(quantity))
        .ok_or(ExceptionCode::IllegalDataAddress)?;
    registers
        .get(start..end)
        .map(<[u16]>::to_vec)
        .ok_or(ExceptionCode::IllegalDataAddress)
}

pub struct Simulator {
    address: SocketAddr,
    state: Arc<Mutex<Plant>>,
    server_task: JoinHandle<()>,
    simulation_task: JoinHandle<()>,
}

impl Simulator {
    pub async fn start(options: PlantOptions) -> Result<Self> {
        options.validate()?;
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .context("bind loopback Modbus simulator")?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(Plant::new(options)));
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

    #[cfg(test)]
    pub fn reading(&self, index: usize) -> Option<ChannelReading> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .channels
            .get(index)
            .map(|channel| channel.reading)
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

    #[test]
    fn input_registers_use_the_documented_fixed_point_encodings() {
        assert_eq!(encode_temperature(-1.2), (-12_i16) as u16);
        assert_eq!(encode_pressure(300.0), 300);
        assert_eq!(encode_flow(7.5), 75);
    }

    #[test]
    fn plant_register_layout_keeps_channels_at_ten_register_intervals() {
        let mut plant = Plant::new(PlantOptions {
            channels: 2,
            capacity_lpm: 20.0,
        });
        plant.channels[0].reading = ChannelReading {
            hot_flow_lpm: 2.0,
            cold_flow_lpm: 3.0,
            mixed_temperature_c: 35.5,
        };
        plant.channels[1].reading = ChannelReading {
            hot_flow_lpm: 4.0,
            cold_flow_lpm: 5.0,
            mixed_temperature_c: 37.5,
        };
        let registers = plant.input_registers();
        assert_eq!(&registers[100..103], &[20, 30, 355]);
        assert_eq!(&registers[110..113], &[40, 50, 375]);
    }

    #[test]
    fn total_flow_is_limited_by_shared_capacity() {
        let mut plant = Plant::new(PlantOptions {
            channels: 2,
            capacity_lpm: 4.0,
        });
        for channel in &mut plant.channels {
            channel.hot_command = 500;
            channel.cold_command = 500;
        }
        plant.step(2.0);
        let total: f64 = plant
            .channels
            .iter()
            .map(|channel| channel.reading.hot_flow_lpm + channel.reading.cold_flow_lpm)
            .sum();
        assert!((total - 4.0).abs() < 0.01);
    }

    #[test]
    fn invalid_ranges_and_valves_are_rejected_without_partial_writes() {
        let mut plant = Plant::new(PlantOptions {
            channels: 1,
            capacity_lpm: 10.0,
        });
        assert!(plant.read_input_registers(4, 1).is_err());
        assert!(plant.read_holding_registers(102, 1).is_err());
        assert!(!plant.write_holding_registers(100, &[500, 1001]));
        assert_eq!(plant.holding_registers()[100..102], [0, 0]);
        assert!(!plant.write_holding_registers(101, &[500, 300]));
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
        let mut client = tcp::connect_slave(simulator.address(), Slave(UNIT_ID))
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
    }
}
