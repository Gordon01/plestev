use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU8,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use plestev_devices::{
    Device, Exception,
    a20::{BenchFeedback, Valve},
    curve::ValveFlowModel,
    k24::K24Meter,
    sbwr::{self, SbwrProbe},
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
mod mixing;
mod supply;
mod timing;

use mixing::MixedWater;
use supply::HotInlet;
pub use supply::SupplyStrength;
use timing::GatewayTiming;
pub use timing::{BenchBus, ReadLoss};

const DEFAULT_HOT_C: f64 = 60.0;
const DEFAULT_COLD_C: f64 = 12.0;
const DEFAULT_PRESSURE_KPA: f64 = 300.0;

#[derive(Clone, Debug)]
pub struct Installation {
    pub gateways: Vec<Gateway>,
    pub valves: Vec<ValveConfig>,
    pub meters: Vec<MeterConfig>,
    pub probes: Vec<ProbeConfig>,
    pub branches: Vec<Branch>,
    pub outlets: Vec<Outlet>,
    pub hot_temperature_c: f64,
    pub cold_temperature_c: f64,
    pub pressure_kpa: f64,
}

impl Default for Installation {
    fn default() -> Self {
        Self {
            gateways: Vec::new(),
            valves: Vec::new(),
            meters: Vec::new(),
            probes: Vec::new(),
            branches: Vec::new(),
            outlets: Vec::new(),
            hot_temperature_c: DEFAULT_HOT_C,
            cold_temperature_c: DEFAULT_COLD_C,
            pressure_kpa: DEFAULT_PRESSURE_KPA,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Gateway {
    pub id: String,
}

#[derive(Clone, Debug)]
pub struct ValveConfig {
    pub gateway: String,
    pub unit: u8,
    pub flow_model: ValveFlowModel,
}

#[derive(Clone, Debug)]
pub struct MeterConfig {
    pub gateway: String,
    pub unit: u8,
}

#[derive(Clone, Debug)]
pub struct ProbeConfig {
    pub gateway: String,
    pub unit: u8,
}

#[derive(Clone, Debug)]
pub struct Branch {
    pub id: String,
    pub valve_gateway: String,
    pub valve_unit: u8,
    pub meter_gateway: Option<String>,
    pub meter_unit: Option<u8>,
}

#[derive(Clone, Debug)]
pub enum Outlet {
    Mixing {
        hot_branch: String,
        cold_branch: String,
        probe_gateway: String,
        probe_unit: u8,
    },
    Clean {
        branch: String,
    },
}

#[derive(Clone, Copy, Debug)]
enum DeviceRef {
    Valve(usize),
    Meter(usize),
    Probe(usize),
}

struct GatewayState {
    id: String,
    devices: HashMap<u8, DeviceRef>,
    timing: Option<GatewayTiming>,
}

struct ValveState {
    device: Valve,
    flow_model: ValveFlowModel,
    last_position: f64,
    opening: bool,
    flow_lpm: f64,
    pressure_scaled: bool,
    supply_available: bool,
    strength: Option<SupplyStrength>,
}

struct MeterState {
    device: K24Meter,
}

struct ProbeState {
    device: SbwrProbe,
    water: MixedWater,
}

#[derive(Clone)]
struct MixingOutlet {
    hot_valve: usize,
    cold_valve: usize,
    probe: usize,
}

struct Plant {
    gateways: Vec<GatewayState>,
    valves: Vec<ValveState>,
    valve_to_meter: Vec<Option<usize>>,
    meters: Vec<MeterState>,
    probes: Vec<ProbeState>,
    outlets: Vec<MixingOutlet>,
    hot_temperature_c: f64,
    warming_inlet: Option<HotInlet>,
    cold_temperature_c: f64,
    pressure_kpa: f64,
    unix_time_s: f64,
    elapsed_seconds: f64,
    valve_speed: f64,
}

impl Plant {
    fn new(installation: Installation, unix_time_s: f64) -> Result<Self> {
        if installation.gateways.is_empty() || installation.outlets.is_empty() {
            bail!("simulation requires at least one gateway and outlet");
        }
        let mut gateway_indexes = HashMap::new();
        let mut gateways = installation
            .gateways
            .iter()
            .enumerate()
            .map(|(index, gateway)| {
                if gateway.id.is_empty()
                    || gateway_indexes.insert(gateway.id.clone(), index).is_some()
                {
                    bail!("simulator gateway IDs must be unique and nonempty");
                }
                Ok(GatewayState {
                    id: gateway.id.clone(),
                    devices: HashMap::new(),
                    timing: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let mut valves = Vec::new();
        let mut meters = Vec::new();
        let mut probes = Vec::new();
        for valve in &installation.valves {
            let gateway = *gateway_indexes
                .get(&valve.gateway)
                .with_context(|| format!("valve gateway {} is not configured", valve.gateway))?;
            let device = Valve::new(valve.unit)
                .with_context(|| format!("invalid simulated valve unit {}", valve.unit))?;
            insert_device(
                &mut gateways[gateway].devices,
                valve.unit,
                DeviceRef::Valve(valves.len()),
            )?;
            valves.push(ValveState {
                device,
                flow_model: valve.flow_model.clone(),
                last_position: 0.0,
                opening: true,
                flow_lpm: 0.0,
                pressure_scaled: false,
                supply_available: true,
                strength: None,
            });
        }
        for meter in &installation.meters {
            let gateway = *gateway_indexes
                .get(&meter.gateway)
                .with_context(|| format!("meter gateway {} is not configured", meter.gateway))?;
            if !(1..=247).contains(&meter.unit) {
                bail!("invalid simulated flowmeter unit {}", meter.unit);
            }
            insert_device(
                &mut gateways[gateway].devices,
                meter.unit,
                DeviceRef::Meter(meters.len()),
            )?;
            meters.push(MeterState {
                device: K24Meter::new(meter.unit),
            });
        }
        for probe in &installation.probes {
            let gateway = *gateway_indexes
                .get(&probe.gateway)
                .with_context(|| format!("probe gateway {} is not configured", probe.gateway))?;
            let address = sbwr::Address::new(probe.unit)
                .with_context(|| format!("invalid simulated probe unit {}", probe.unit))?;
            insert_device(
                &mut gateways[gateway].devices,
                probe.unit,
                DeviceRef::Probe(probes.len()),
            )?;
            let mut device = SbwrProbe::new(address);
            device.set_temperature_c(mixing::ROOM_C);
            probes.push(ProbeState {
                device,
                water: MixedWater::new(mixing::ROOM_C),
            });
        }

        let valve_indexes: HashMap<_, _> = installation
            .valves
            .iter()
            .enumerate()
            .map(|(index, valve)| ((valve.gateway.as_str(), valve.unit), index))
            .collect();
        let meter_indexes: HashMap<_, _> = installation
            .meters
            .iter()
            .enumerate()
            .map(|(index, meter)| ((meter.gateway.as_str(), meter.unit), index))
            .collect();
        let branch_indexes: HashMap<_, _> = installation
            .branches
            .iter()
            .enumerate()
            .map(|(index, branch)| (branch.id.as_str(), index))
            .collect();
        let mut branches = Vec::with_capacity(installation.branches.len());
        let mut valve_to_meter = vec![None; valves.len()];
        for branch in &installation.branches {
            let valve = *valve_indexes
                .get(&(branch.valve_gateway.as_str(), branch.valve_unit))
                .with_context(|| format!("branch {} has no simulated valve", branch.id))?;
            let meter = match (&branch.meter_gateway, branch.meter_unit) {
                (Some(gateway), Some(unit)) => Some(
                    *meter_indexes
                        .get(&(gateway.as_str(), unit))
                        .with_context(|| format!("branch {} has no simulated meter", branch.id))?,
                ),
                (None, None) => None,
                _ => bail!("branch {} has an incomplete meter assignment", branch.id),
            };
            if let Some(meter) = meter
                && valve_to_meter[valve].replace(meter).is_some()
            {
                bail!(
                    "simulated valve {} is assigned to multiple branches",
                    branch.valve_unit
                );
            }
            branches.push((valve, meter));
        }
        let probe_indexes: HashMap<_, _> = installation
            .probes
            .iter()
            .enumerate()
            .map(|(index, probe)| ((probe.gateway.as_str(), probe.unit), index))
            .collect();
        let mut outlet_states = Vec::with_capacity(installation.outlets.len());
        for outlet in &installation.outlets {
            match outlet {
                Outlet::Mixing {
                    hot_branch,
                    cold_branch,
                    probe_gateway,
                    probe_unit,
                } => {
                    let hot = branch_indexes
                        .get(hot_branch.as_str())
                        .with_context(|| format!("unknown simulated branch {hot_branch}"))?;
                    let cold = branch_indexes
                        .get(cold_branch.as_str())
                        .with_context(|| format!("unknown simulated branch {cold_branch}"))?;
                    let probe = probe_indexes
                        .get(&(probe_gateway.as_str(), *probe_unit))
                        .copied()
                        .with_context(|| {
                            format!("outlet probe {probe_gateway}:{probe_unit} is not configured")
                        })?;
                    let (hot_valve, _) = branches[*hot];
                    let (cold_valve, _) = branches[*cold];
                    valves[hot_valve].pressure_scaled = true;
                    valves[cold_valve].pressure_scaled = true;
                    outlet_states.push(MixingOutlet {
                        hot_valve,
                        cold_valve,
                        probe,
                    });
                }
                Outlet::Clean { branch } => {
                    branch_indexes
                        .get(branch.as_str())
                        .with_context(|| format!("unknown simulated branch {branch}"))?;
                }
            }
        }
        Ok(Self {
            gateways,
            valves,
            valve_to_meter,
            meters,
            probes,
            outlets: outlet_states,
            hot_temperature_c: installation.hot_temperature_c,
            warming_inlet: None,
            cold_temperature_c: installation.cold_temperature_c,
            pressure_kpa: installation.pressure_kpa,
            unix_time_s,
            elapsed_seconds: 0.0,
            valve_speed: 1.0,
        })
    }

    fn serve(
        &mut self,
        gateway: usize,
        unit: u8,
        request: Request<'_>,
    ) -> Result<Option<Response>, ExceptionCode> {
        let device = self.gateways[gateway]
            .devices
            .get(&unit)
            .copied()
            .ok_or(ExceptionCode::GatewayTargetDevice)?;
        let device: &mut dyn Device = match device {
            DeviceRef::Valve(index) => &mut self.valves[index].device,
            DeviceRef::Meter(index) => &mut self.meters[index].device,
            DeviceRef::Probe(index) => &mut self.probes[index].device,
        };
        dispatch(device, request)
    }

    fn step(&mut self, elapsed_seconds: f64) {
        self.unix_time_s += elapsed_seconds;
        self.elapsed_seconds += elapsed_seconds;
        let travel = elapsed_seconds * self.valve_speed;
        let pressure_scale = (self.pressure_kpa / DEFAULT_PRESSURE_KPA)
            .clamp(0.0, 1.0)
            .sqrt();
        let mut meter_flows = vec![0.0; self.meters.len()];
        for (valve, &meter) in self.valves.iter_mut().zip(&self.valve_to_meter) {
            valve.device.step(travel);
            let position = valve.device.opening();
            if position > valve.last_position {
                valve.opening = true;
            } else if position < valve.last_position {
                valve.opening = false;
            }
            valve.last_position = position;
            valve.flow_lpm = if valve.supply_available {
                let percent = position * 100.0;
                let pressure = if valve.pressure_scaled {
                    pressure_scale
                } else {
                    1.0
                };
                let strength = valve.strength.as_ref().map_or(1.0, |strength| {
                    strength.multiplier(percent, self.elapsed_seconds)
                });
                valve.flow_model.flow_at(percent, valve.opening) * pressure * strength
            } else {
                0.0
            };
            if let Some(meter) = meter {
                meter_flows[meter] = valve.flow_lpm;
            }
        }
        for (meter, flow) in self.meters.iter_mut().zip(meter_flows) {
            meter
                .device
                .step(flow, elapsed_seconds, self.unix_time_s as u32);
        }
        let hot_c = match &mut self.warming_inlet {
            Some(inlet) => {
                let hot_lpm: f64 = self
                    .outlets
                    .iter()
                    .map(|outlet| self.valves[outlet.hot_valve].flow_lpm)
                    .sum();
                inlet.step(
                    self.hot_temperature_c,
                    hot_lpm * elapsed_seconds / 60.0,
                    elapsed_seconds,
                )
            }
            None => self.hot_temperature_c,
        };
        for outlet in &self.outlets {
            let probe = &mut self.probes[outlet.probe];
            let temperature = probe.water.step(
                elapsed_seconds,
                (self.valves[outlet.hot_valve].flow_lpm, hot_c),
                (
                    self.valves[outlet.cold_valve].flow_lpm,
                    self.cold_temperature_c,
                ),
            );
            probe.device.set_temperature_c(temperature);
        }
    }

    fn valve_index(&self, gateway: &str, unit: u8) -> Result<usize> {
        match self
            .gateways
            .iter()
            .find(|item| item.id == gateway)
            .and_then(|item| item.devices.get(&unit))
        {
            Some(&DeviceRef::Valve(index)) => Ok(index),
            _ => bail!("the simulator has no valve {gateway}:{unit}"),
        }
    }

    fn change_valve(
        &mut self,
        gateway: &str,
        unit: u8,
        change: impl FnOnce(&mut Valve),
    ) -> Result<()> {
        let index = self.valve_index(gateway, unit)?;
        change(&mut self.valves[index].device);
        Ok(())
    }

    fn change_meter(
        &mut self,
        gateway: &str,
        unit: u8,
        change: impl FnOnce(&mut K24Meter),
    ) -> Result<()> {
        let gateway = self
            .gateways
            .iter()
            .find(|item| item.id == gateway)
            .with_context(|| format!("the simulator has no gateway {gateway}"))?;
        let Some(DeviceRef::Meter(index)) = gateway.devices.get(&unit).copied() else {
            bail!("the simulator has no flowmeter {}:{unit}", gateway.id);
        };
        change(&mut self.meters[index].device);
        Ok(())
    }
}

fn insert_device(devices: &mut HashMap<u8, DeviceRef>, unit: u8, device: DeviceRef) -> Result<()> {
    if devices.insert(unit, device).is_some() {
        bail!("duplicate simulated unit {unit} behind one gateway");
    }
    Ok(())
}

#[derive(Clone)]
struct ModbusService(Arc<Mutex<Plant>>, usize);

impl Service for ModbusService {
    type Request = SlaveRequest<'static>;
    type Response = Option<Response>;
    type Exception = ExceptionCode;
    type Future = Pin<Box<dyn Future<Output = Result<Option<Response>, ExceptionCode>> + Send>>;

    fn call(&self, request: Self::Request) -> Self::Future {
        let SlaveRequest { slave, request } = request;
        let read = matches!(
            request,
            Request::ReadHoldingRegisters(..) | Request::ReadInputRegisters(..)
        );
        let (response, delay) = {
            let mut plant = self.0.lock().expect("simulated plant mutex poisoned");
            let response = plant.serve(self.1, slave, request);
            match (&mut plant.gateways[self.1].timing, response) {
                (Some(timing), response @ Ok(Some(_))) => {
                    if read && timing.loses_read(slave) {
                        (Ok(None), Duration::ZERO)
                    } else {
                        (response, timing.delay())
                    }
                }
                (_, response) => (response, Duration::ZERO),
            }
        };
        Box::pin(async move {
            if !delay.is_zero() {
                time::sleep(delay).await;
            }
            response
        })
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
    addresses: HashMap<String, SocketAddr>,
    state: Arc<Mutex<Plant>>,
    server_tasks: Vec<JoinHandle<()>>,
    simulation_task: JoinHandle<()>,
}

impl Simulator {
    pub async fn start(installation: Installation) -> Result<Self> {
        Self::start_with_valve_speed(installation, NonZeroU8::MIN).await
    }

    pub async fn start_with_valve_speed(
        installation: Installation,
        speed: NonZeroU8,
    ) -> Result<Self> {
        let unix_time_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let plant = Plant::new(installation, unix_time_s)?;
        let gateway_count = plant.gateways.len();
        let state = Arc::new(Mutex::new(plant));
        let mut addresses = HashMap::new();
        let mut server_tasks = Vec::with_capacity(gateway_count);
        for gateway_index in 0..gateway_count {
            let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .context("bind loopback Modbus simulator")?;
            let address = listener.local_addr()?;
            let gateway_id = state
                .lock()
                .expect("simulated plant mutex poisoned")
                .gateways[gateway_index]
                .id
                .clone();
            addresses.insert(gateway_id, address);
            let server_state = Arc::clone(&state);
            server_tasks.push(tokio::spawn(async move {
                let server = Server::new(listener);
                let on_connected = move |stream: TcpStream, _peer| {
                    let service = ModbusService(Arc::clone(&server_state), gateway_index);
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
            }));
        }
        let mut plant = state.lock().expect("simulated plant mutex poisoned");
        plant.valve_speed = f64::from(speed.get());
        drop(plant);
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
        debug!(
            gateways = addresses.len(),
            "started configured loopback simulators"
        );
        Ok(Self {
            addresses,
            state,
            server_tasks,
            simulation_task,
        })
    }

    pub fn address(&self, gateway: &str) -> Option<SocketAddr> {
        self.addresses.get(gateway).copied()
    }

    pub fn addresses(&self) -> &HashMap<String, SocketAddr> {
        &self.addresses
    }

    pub fn use_bench_bus(
        &self,
        gateway: &str,
        bus: BenchBus,
        loss: Option<ReadLoss>,
        seed: u64,
    ) -> Result<()> {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        let gateway = plant
            .gateways
            .iter_mut()
            .find(|item| item.id == gateway)
            .with_context(|| format!("the simulator has no gateway {gateway}"))?;
        gateway.timing = Some(GatewayTiming::new(bus, loss, seed));
        Ok(())
    }

    /// Changes the simulated hot inlet without changing the controller's configured estimate.
    pub fn set_hot_supply_temperature_c(&self, temperature_c: f64) -> Result<()> {
        anyhow::ensure!(
            (0.0..=100.0).contains(&temperature_c),
            "simulated hot inlet must be between 0 and 100 °C"
        );
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .hot_temperature_c = temperature_c;
        Ok(())
    }

    /// Starts a simulated run with an idle hot line and fixed inlet plateaus.
    pub fn set_warming_supply(&self, hot_plateau_c: f64, cold_c: f64) -> Result<()> {
        anyhow::ensure!(
            cold_c >= 0.0 && cold_c < hot_plateau_c && hot_plateau_c <= 100.0,
            "simulated inlet temperatures must be ordered in 0 to 100 °C"
        );
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        plant.hot_temperature_c = hot_plateau_c;
        plant.cold_temperature_c = cold_c;
        plant.warming_inlet = Some(HotInlet::default());
        Ok(())
    }

    /// Model water temperature at a probe, before the probe's response lag.
    ///
    /// This is simulation diagnostics, not a sensor reading.
    pub fn modeled_water_at_probe_c(&self, gateway: &str, unit: u8) -> Result<f64> {
        let plant = self.state.lock().expect("simulated plant mutex poisoned");
        let probe = plant
            .gateways
            .iter()
            .find(|item| item.id == gateway)
            .and_then(|item| item.devices.get(&unit));
        let Some(&DeviceRef::Probe(index)) = probe else {
            bail!("the simulator has no probe {gateway}:{unit}");
        };
        Ok(plant.probes[index].water.water_temperature_c())
    }

    /// Model flow through a valve, before meter reporting. This is simulation diagnostics.
    pub fn modeled_branch_flow_lpm(&self, gateway: &str, unit: u8) -> Result<f64> {
        let plant = self.state.lock().expect("simulated plant mutex poisoned");
        let index = plant.valve_index(gateway, unit)?;
        Ok(plant.valves[index].flow_lpm)
    }

    /// Applies a high-opening supply profile without changing the branch's calibration curve.
    pub fn set_supply_strength(
        &self,
        gateway: &str,
        unit: u8,
        strength: SupplyStrength,
    ) -> Result<()> {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        let index = plant.valve_index(gateway, unit)?;
        plant.valves[index].strength = Some(strength);
        Ok(())
    }

    /// Interrupts the water supply upstream of a simulated valve without changing its feedback.
    pub fn cut_branch_supply(&self, gateway: &str, unit: u8) -> Result<()> {
        let mut plant = self.state.lock().expect("simulated plant mutex poisoned");
        let index = plant.valve_index(gateway, unit)?;
        plant.valves[index].supply_available = false;
        Ok(())
    }

    pub fn restart_valve_on_reversals(&self, gateway: &str, unit: u8, reversals: u8) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_valve(gateway, unit, |valve| valve.restart_on_reversals(reversals))
    }

    pub fn use_wet_valve_restarts(&self, gateway: &str, unit: u8, seed: u64) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_valve(gateway, unit, |valve| valve.use_wet_restarts(seed))
    }

    pub fn use_bench_valve_feedback(
        &self,
        gateway: &str,
        unit: u8,
        profile: BenchFeedback,
    ) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_valve(gateway, unit, |valve| valve.use_bench_feedback(profile))
    }

    pub fn leave_valve_reads_unanswered(&self, gateway: &str, unit: u8, reads: u8) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_valve(gateway, unit, |valve| valve.leave_reads_unanswered(reads))
    }

    pub fn drop_out_flowmeter(&self, gateway: &str, unit: u8, seconds: f64) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_meter(gateway, unit, |meter| meter.drop_out(seconds))
    }

    pub fn use_calibration_meter_readout(&self, gateway: &str, unit: u8) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_meter(gateway, unit, K24Meter::use_calibration_readout)
    }

    pub fn leave_flowmeter_reads_unanswered(
        &self,
        gateway: &str,
        unit: u8,
        reads: u8,
    ) -> Result<()> {
        self.state
            .lock()
            .expect("simulated plant mutex poisoned")
            .change_meter(gateway, unit, |meter| meter.leave_reads_unanswered(reads))
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        for task in &self.server_tasks {
            task.abort();
        }
        self.simulation_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plestev_devices::{a20, k24::INSTANTANEOUS_FLOW_RANGE};
    use tokio_modbus::{client::tcp, prelude::*};

    fn installation() -> Installation {
        Installation {
            gateways: vec![Gateway {
                id: "meter-bus".to_owned(),
            }],
            valves: vec![ValveConfig {
                gateway: "meter-bus".to_owned(),
                unit: 70,
                flow_model: ValveFlowModel::Linear,
            }],
            meters: vec![MeterConfig {
                gateway: "meter-bus".to_owned(),
                unit: 50,
            }],
            probes: vec![ProbeConfig {
                gateway: "meter-bus".to_owned(),
                unit: 30,
            }],
            branches: vec![Branch {
                id: "shower".to_owned(),
                valve_gateway: "meter-bus".to_owned(),
                valve_unit: 70,
                meter_gateway: Some("meter-bus".to_owned()),
                meter_unit: Some(50),
            }],
            outlets: vec![Outlet::Clean {
                branch: "shower".to_owned(),
            }],
            ..Installation::default()
        }
    }

    #[test]
    fn mixing_branches_do_not_limit_each_other_above_the_old_shared_capacity() {
        let mut config = installation();
        config.valves.push(ValveConfig {
            unit: 71,
            ..config.valves[0].clone()
        });
        config.branches.push(Branch {
            id: "cold".to_owned(),
            valve_gateway: "meter-bus".to_owned(),
            valve_unit: 71,
            meter_gateway: None,
            meter_unit: None,
        });
        config.outlets = vec![Outlet::Mixing {
            hot_branch: "shower".to_owned(),
            cold_branch: "cold".to_owned(),
            probe_gateway: "meter-bus".to_owned(),
            probe_unit: 30,
        }];
        let mut plant = Plant::new(config, 0.0).unwrap();
        for (targets, flows) in [
            ([a20::FULL_SCALE, 0], [10.0, 0.0]),
            ([a20::FULL_SCALE, a20::FULL_SCALE], [10.0, 10.0]),
            ([0, a20::FULL_SCALE], [0.0, 10.0]),
        ] {
            for (valve, target) in plant.valves.iter_mut().zip(targets) {
                valve
                    .device
                    .write_registers(a20::POSITION_SETTING, &[target])
                    .unwrap();
            }
            plant.step(15.0);
            assert_eq!([plant.valves[0].flow_lpm, plant.valves[1].flow_lpm], flows);
        }
    }

    #[tokio::test]
    async fn serves_configured_device_ids_only_on_their_gateway() {
        let simulator = Simulator::start(installation()).await.unwrap();
        let endpoint = simulator.address("meter-bus").unwrap();
        let mut client = tcp::connect_slave(endpoint, Slave(70)).await.unwrap();
        assert_eq!(
            client.read_holding_registers(0, 1).await.unwrap().unwrap(),
            [70]
        );
        client.set_slave(Slave(50));
        let registers = client
            .read_holding_registers(
                INSTANTANEOUS_FLOW_RANGE.address,
                INSTANTANEOUS_FLOW_RANGE.count,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(registers.len(), 3);
        client.set_slave(Slave(129));
        assert_eq!(
            client.read_holding_registers(0, 1).await.unwrap(),
            Err(ExceptionCode::GatewayTargetDevice)
        );
        assert!(simulator.address("unknown").is_none());
    }
}
