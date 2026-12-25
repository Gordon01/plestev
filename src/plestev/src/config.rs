use std::{
    collections::{HashMap, HashSet},
    fs,
    net::IpAddr,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use plestev_devices::{
    curve::{FlowPoint, MeasuredFlowCurve, ValveFlowModel},
    sbwr,
};
use serde::Deserialize;
use toml::value::{Date, Datetime};

use crate::net::{self, Endpoint};

/// The service and live calibration's default configuration file.
pub const DEFAULT_CONFIG: &str = "/etc/plestev/config.toml";
pub(crate) const CALIBRATION_STEP: u8 = 5;
pub(crate) const MIN_CALIBRATION_FLOW_LPM: f64 = 0.1;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    #[serde(default = "default_installation_id")]
    pub installation_id: String,
    #[serde(default)]
    pub mqtt: MqttConfig,
    pub supply: Option<SupplyConfig>,
    /// A serial gateway in the configured installation.
    #[serde(default)]
    pub gateways: Vec<InstalledGateway>,
    #[serde(default)]
    pub valves: Vec<ValveInventory>,
    #[serde(default)]
    pub flowmeters: Vec<FlowmeterInventory>,
    #[serde(default)]
    pub probes: Vec<ProbeInventory>,
    #[serde(default)]
    pub branches: Vec<PhysicalBranch>,
    pub outlets: Vec<OutletConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub tls: bool,
    pub allow_plaintext_remote: bool,
    pub username_env: Option<String>,
    pub password_env: Option<String>,
    pub ha_status_topic: String,
    pub allow_retained_presence: bool,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 1883,
            client_id: "plestev-sim".to_owned(),
            tls: false,
            allow_plaintext_remote: false,
            username_env: None,
            password_env: None,
            ha_status_topic: "homeassistant/status".to_owned(),
            allow_retained_presence: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyConfig {
    pub hot_temperature_c: f64,
    pub cold_temperature_c: f64,
    pub pressure_kpa: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OutletConfig {
    pub id: String,
    pub name: String,
    pub min_flow_lpm: f64,
    pub default_flow_lpm: f64,
    pub max_flow_lpm: f64,
    pub max_run_seconds: u64,
    #[serde(flatten)]
    pub kind: OutletKind,
    #[serde(skip, default = "default_flow_models")]
    pub flow_models: [ValveFlowModel; 2],
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutletKind {
    Mixing {
        default_temperature_c: f64,
        max_temperature_c: f64,
        trip_temperature_c: f64,
        probe: String,
        hot: String,
        cold: String,
    },
    Clean {
        branch: String,
    },
}

impl OutletConfig {
    pub fn temperature_limits(&self) -> Option<(f64, f64, f64)> {
        match self.kind {
            OutletKind::Mixing {
                default_temperature_c,
                max_temperature_c,
                trip_temperature_c,
                ..
            } => Some((default_temperature_c, max_temperature_c, trip_temperature_c)),
            OutletKind::Clean { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledGateway {
    pub id: String,
    #[serde(deserialize_with = "physical_endpoint")]
    pub(crate) modbus_endpoint: Endpoint,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValveInventory {
    pub id: String,
    pub gateway: String,
    pub unit: u8,
    pub nominal_diameter_mm: u16,
    pub v_port_angle_degrees: u16,
    pub curve: Option<PathBuf>,
    /// Park at the learned no-flow position after a normal Stop instead of at zero.
    #[serde(default)]
    pub parking: bool,
    /// When this valve was fitted. The A20 has no serial register, so a new date is how a
    /// replaced valve sheds what the old one taught; parking valves must set it.
    #[serde(default, deserialize_with = "install_date")]
    pub installed: Option<Date>,
    #[serde(skip, default = "linear_flow_model")]
    pub(crate) flow_model: ValveFlowModel,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowmeterInventory {
    pub id: String,
    pub gateway: String,
    pub unit: u8,
}

/// An SBWR temperature probe; see `docs/sbwr/README.md`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeInventory {
    pub id: String,
    pub gateway: String,
    #[serde(deserialize_with = "probe_address")]
    pub unit: sbwr::Address,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalBranch {
    pub id: String,
    pub valve: String,
    pub flowmeter: Option<String>,
    #[serde(default)]
    pub(crate) calibration_limits: CalibrationLimits,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CalibrationLimits {
    pub max_percent: Option<u8>,
    pub max_flow_lpm: Option<f64>,
    pub max_seconds: Option<u32>,
}

impl CalibrationLimits {
    pub fn validate(self) -> Result<()> {
        if let Some(percent) = self.max_percent {
            ensure!(
                (CALIBRATION_STEP..=100).contains(&percent)
                    && percent.is_multiple_of(CALIBRATION_STEP),
                "max-percent must be a positive multiple of {CALIBRATION_STEP}, at most 100"
            );
        }
        if let Some(flow) = self.max_flow_lpm {
            ensure!(
                flow > MIN_CALIBRATION_FLOW_LPM && flow <= 50.0,
                "max-flow-lpm must be above {MIN_CALIBRATION_FLOW_LPM} and at most 50"
            );
        }
        ensure!(self.max_seconds != Some(0), "max-seconds must be positive");
        Ok(())
    }
}

impl ServiceConfig {
    /// Reads and validates a service configuration file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, parsed, or validated.
    pub fn load(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("read configuration {}", path.display()))?;
        let mut config = Self::from_toml(&contents)
            .with_context(|| format!("load configuration {}", path.display()))?;
        let root = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        config.load_simulation_curves(root)?;
        Ok(config)
    }

    pub fn from_toml(contents: &str) -> Result<Self> {
        let config: Self = toml::from_str(contents).context("parse TOML configuration")?;
        config.validate()?;
        Ok(config)
    }

    fn load_simulation_curves(&mut self, root: &Path) -> Result<()> {
        for valve in &mut self.valves {
            let Some(curve_path) = valve.curve.as_ref() else {
                continue;
            };
            let path = if curve_path.is_absolute() {
                curve_path.clone()
            } else {
                root.join(curve_path)
            };
            let text = fs::read_to_string(&path).with_context(|| {
                format!(
                    "read flow curve for valve {} from {}",
                    valve.id,
                    path.display()
                )
            })?;
            let document: CalibrationFile = toml::from_str(&text).with_context(|| {
                format!(
                    "parse flow curve for valve {} from {}",
                    valve.id,
                    path.display()
                )
            })?;
            ensure!(
                !document.settings.simulated && document.settings.valve == valve.unit,
                "curve {} does not identify physical valve {}",
                path.display(),
                valve.id
            );
            let branch = self
                .branches
                .iter()
                .find(|branch| branch.valve == valve.id)
                .with_context(|| {
                    format!(
                        "valve {} with a curve must be assigned to an inventory branch",
                        valve.id
                    )
                })?;
            if let Some(flowmeter) = &branch.flowmeter {
                let meter = self
                    .flowmeters
                    .iter()
                    .find(|meter| meter.id == *flowmeter)
                    .context("validated branch flowmeter disappeared")?;
                ensure!(
                    document.settings.flowmeter == meter.unit,
                    "curve {} pairs valve {} with flowmeter {}, not configured flowmeter {}",
                    path.display(),
                    valve.unit,
                    document.settings.flowmeter,
                    meter.unit
                );
            }
            let points = |curve: CalibrationFileCurve| {
                curve
                    .points
                    .into_iter()
                    .map(|point| FlowPoint {
                        position_percent: point.feedback_percent.clamp(0.0, 100.0),
                        flow_lpm: point.fitted_lpm,
                    })
                    .collect::<Vec<_>>()
            };
            let curve = MeasuredFlowCurve::new(
                points(document.opening),
                points(document.closing),
                document.linear_flow.full_scale_lpm,
                document.settings.max_percent,
                document.linear_flow.target_counts_by_percent,
            )
            .with_context(|| {
                format!(
                    "validate flow curve for valve {} at {}",
                    valve.id,
                    path.display()
                )
            })?;
            valve.flow_model = ValveFlowModel::Measured(curve);
        }
        let valve_models: HashMap<_, _> = self
            .valves
            .iter()
            .map(|valve| (valve.id.as_str(), valve.flow_model.clone()))
            .collect();
        let branch_models: HashMap<_, _> = self
            .branches
            .iter()
            .map(|branch| {
                let valve_model = valve_models
                    .get(branch.valve.as_str())
                    .with_context(|| format!("branch {} valve model disappeared", branch.id))?;
                Ok((branch.id.as_str(), valve_model.clone()))
            })
            .collect::<Result<_>>()?;
        for outlet in &mut self.outlets {
            outlet.flow_models = match &outlet.kind {
                OutletKind::Mixing { hot, cold, .. } => [
                    branch_models
                        .get(hot.as_str())
                        .with_context(|| format!("outlet {} hot branch disappeared", outlet.id))?
                        .clone(),
                    branch_models
                        .get(cold.as_str())
                        .with_context(|| format!("outlet {} cold branch disappeared", outlet.id))?
                        .clone(),
                ],
                OutletKind::Clean { branch } => [
                    branch_models
                        .get(branch.as_str())
                        .with_context(|| format!("outlet {} branch disappeared", outlet.id))?
                        .clone(),
                    ValveFlowModel::Linear,
                ],
            };
        }
        Ok(())
    }

    pub fn simulated_installation(&self) -> Result<plestev_sim::Installation> {
        let mut installation = plestev_sim::Installation {
            gateways: self
                .gateways
                .iter()
                .map(|gateway| plestev_sim::Gateway {
                    id: gateway.id.clone(),
                })
                .collect(),
            valves: self
                .valves
                .iter()
                .map(|valve| plestev_sim::ValveConfig {
                    gateway: valve.gateway.clone(),
                    unit: valve.unit,
                    flow_model: valve.flow_model.clone(),
                })
                .collect(),
            meters: self
                .flowmeters
                .iter()
                .map(|meter| plestev_sim::MeterConfig {
                    gateway: meter.gateway.clone(),
                    unit: meter.unit,
                })
                .collect(),
            probes: self
                .probes
                .iter()
                .map(|probe| plestev_sim::ProbeConfig {
                    gateway: probe.gateway.clone(),
                    unit: probe.unit.get(),
                })
                .collect(),
            branches: self
                .branches
                .iter()
                .map(|branch| {
                    let valve = self
                        .valves
                        .iter()
                        .find(|valve| valve.id == branch.valve)
                        .context("validated branch valve disappeared")?;
                    let meter = self
                        .flowmeters
                        .iter()
                        .find(|meter| branch.flowmeter.as_ref() == Some(&meter.id));
                    Ok(plestev_sim::Branch {
                        id: branch.id.clone(),
                        valve_gateway: valve.gateway.clone(),
                        valve_unit: valve.unit,
                        meter_gateway: meter.map(|meter| meter.gateway.clone()),
                        meter_unit: meter.map(|meter| meter.unit),
                    })
                })
                .collect::<Result<_>>()?,
            outlets: self
                .outlets
                .iter()
                .map(|outlet| match &outlet.kind {
                    OutletKind::Mixing {
                        hot, cold, probe, ..
                    } => {
                        let probe = self
                            .probes
                            .iter()
                            .find(|item| item.id == *probe)
                            .context("validated outlet probe disappeared")?;
                        Ok(plestev_sim::Outlet::Mixing {
                            hot_branch: hot.clone(),
                            cold_branch: cold.clone(),
                            probe_gateway: probe.gateway.clone(),
                            probe_unit: probe.unit.get(),
                        })
                    }
                    OutletKind::Clean { branch } => Ok(plestev_sim::Outlet::Clean {
                        branch: branch.clone(),
                    }),
                })
                .collect::<Result<_>>()?,
            ..plestev_sim::Installation::default()
        };
        if let Some(supply) = self.supply {
            installation.hot_temperature_c = supply.hot_temperature_c;
            installation.cold_temperature_c = supply.cold_temperature_c;
            installation.pressure_kpa = supply.pressure_kpa;
        }
        Ok(installation)
    }

    pub fn use_simulated_endpoints(
        &mut self,
        addresses: &HashMap<String, SocketAddr>,
    ) -> Result<()> {
        for gateway in &mut self.gateways {
            let address = addresses
                .get(&gateway.id)
                .with_context(|| format!("simulator has no endpoint for gateway {}", gateway.id))?;
            gateway.modbus_endpoint = Endpoint::Ip(*address);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        validate_id(&self.installation_id).context("invalid installation_id")?;
        if self.outlets.is_empty() {
            bail!("configure at least one outlet");
        }
        if self.mqtt.host.trim().is_empty() || self.mqtt.port == 0 {
            bail!("MQTT broker host and port must be configured");
        }
        let host_is_local = self.mqtt.host.eq_ignore_ascii_case("localhost")
            || self
                .mqtt
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !host_is_local && !self.mqtt.tls && !self.mqtt.allow_plaintext_remote {
            bail!(
                "TLS must be enabled for a non-loopback MQTT broker unless \
                 allow_plaintext_remote is set for a trusted, encrypted network"
            );
        }
        validate_id(&self.mqtt.client_id).context("invalid MQTT client_id")?;
        if self.mqtt.ha_status_topic.trim().is_empty() {
            bail!("Home Assistant status topic must not be empty");
        }
        let has_mixing_outlet = self
            .outlets
            .iter()
            .any(|outlet| outlet.temperature_limits().is_some());
        if has_mixing_outlet {
            let supply = self
                .supply
                .context("mixing outlets require a [supply] configuration")?;
            ensure!(
                supply.hot_temperature_c.is_finite()
                    && supply.cold_temperature_c.is_finite()
                    && supply.pressure_kpa.is_finite()
                    && (-10.0..=100.0).contains(&supply.hot_temperature_c)
                    && (-10.0..=50.0).contains(&supply.cold_temperature_c)
                    && supply.hot_temperature_c - supply.cold_temperature_c >= 5.0
                    && (100.0..=1200.0).contains(&supply.pressure_kpa),
                "configured supply temperatures and pressure are outside healthy operating bounds"
            );
        }
        let mut gateway_ids = HashSet::new();
        for gateway in &self.gateways {
            validate_id(&gateway.id)
                .with_context(|| format!("invalid gateway id: {}", gateway.id))?;
            ensure!(
                gateway_ids.insert(gateway.id.as_str()),
                "duplicate gateway id: {}",
                gateway.id
            );
        }

        let mut ids = HashSet::with_capacity(self.outlets.len());
        let mut inventory_ids = HashSet::new();
        let mut units = HashSet::new();
        let gateway_by_id: HashMap<_, _> = self
            .gateways
            .iter()
            .map(|gateway| (gateway.id.as_str(), gateway))
            .collect();
        let mut valve_by_id = HashMap::new();
        let mut flowmeter_by_id = HashMap::new();
        for valve in &self.valves {
            validate_id(&valve.id).with_context(|| format!("invalid valve id: {}", valve.id))?;
            ensure!(
                inventory_ids.insert(valve.id.as_str()),
                "duplicate device id: {}",
                valve.id
            );
            let gateway = gateway_by_id.get(valve.gateway.as_str()).with_context(|| {
                format!(
                    "valve {} references unknown gateway {}",
                    valve.id, valve.gateway
                )
            })?;
            ensure!(
                (1..=254).contains(&valve.unit)
                    && units.insert((gateway.modbus_endpoint.clone(), valve.unit)),
                "valve {} has an invalid or already assigned Modbus unit {}",
                valve.id,
                valve.unit
            );
            ensure!(
                valve.nominal_diameter_mm > 0 && (1..=180).contains(&valve.v_port_angle_degrees),
                "valve {} has invalid geometry",
                valve.id
            );
            ensure!(
                !valve.parking || valve.installed.is_some(),
                "valve {} parks, so it needs an installed date",
                valve.id
            );
            valve_by_id.insert(valve.id.as_str(), valve);
        }
        for meter in &self.flowmeters {
            validate_id(&meter.id)
                .with_context(|| format!("invalid flowmeter id: {}", meter.id))?;
            ensure!(
                inventory_ids.insert(meter.id.as_str()),
                "duplicate device id: {}",
                meter.id
            );
            let gateway = gateway_by_id.get(meter.gateway.as_str()).with_context(|| {
                format!(
                    "flowmeter {} references unknown gateway {}",
                    meter.id, meter.gateway
                )
            })?;
            ensure!(
                (1..=254).contains(&meter.unit)
                    && units.insert((gateway.modbus_endpoint.clone(), meter.unit)),
                "flowmeter {} has an invalid or already assigned Modbus unit {}",
                meter.id,
                meter.unit
            );
            flowmeter_by_id.insert(meter.id.as_str(), meter);
        }
        for probe in &self.probes {
            validate_id(&probe.id).with_context(|| format!("invalid probe id: {}", probe.id))?;
            ensure!(
                inventory_ids.insert(probe.id.as_str()),
                "duplicate device id: {}",
                probe.id
            );
            let gateway = gateway_by_id.get(probe.gateway.as_str()).with_context(|| {
                format!(
                    "probe {} references unknown gateway {}",
                    probe.id, probe.gateway
                )
            })?;
            ensure!(
                units.insert((gateway.modbus_endpoint.clone(), probe.unit.get())),
                "probe {} has an already assigned Modbus unit {}",
                probe.id,
                probe.unit.get()
            );
        }
        let mut assigned_devices = HashSet::new();
        let mut branch_ids = HashSet::new();
        for branch in &self.branches {
            validate_id(&branch.id).with_context(|| format!("invalid branch id: {}", branch.id))?;
            ensure!(
                inventory_ids.insert(branch.id.as_str()),
                "duplicate inventory id: {}",
                branch.id
            );
            ensure!(
                valve_by_id.contains_key(branch.valve.as_str()),
                "branch {} references unknown valve {}",
                branch.id,
                branch.valve
            );
            ensure!(
                assigned_devices.insert(branch.valve.as_str()),
                "branch {} reuses an assigned valve",
                branch.id
            );
            if let Some(flowmeter) = &branch.flowmeter {
                ensure!(
                    flowmeter_by_id.contains_key(flowmeter.as_str()),
                    "branch {} references unknown flowmeter {}",
                    branch.id,
                    flowmeter
                );
                ensure!(
                    assigned_devices.insert(flowmeter.as_str()),
                    "branch {} reuses an assigned flowmeter",
                    branch.id
                );
            }
            branch
                .calibration_limits
                .validate()
                .with_context(|| format!("invalid calibration limits for branch {}", branch.id))?;
            branch_ids.insert(branch.id.as_str());
        }
        let probe_ids: HashSet<_> = self.probes.iter().map(|probe| probe.id.as_str()).collect();
        let mut assigned_branches = HashSet::new();
        for outlet in &self.outlets {
            validate_id(&outlet.id).with_context(|| format!("invalid outlet id: {}", outlet.id))?;
            if !ids.insert(&outlet.id) {
                bail!("duplicate outlet id: {}", outlet.id);
            }
            if outlet.name.trim().is_empty() {
                bail!("outlet {} must have a name", outlet.id);
            }
            for (name, value) in [
                ("min_flow_lpm", outlet.min_flow_lpm),
                ("default_flow_lpm", outlet.default_flow_lpm),
                ("max_flow_lpm", outlet.max_flow_lpm),
            ] {
                if !value.is_finite() {
                    bail!("outlet {} {name} must be finite", outlet.id);
                }
            }
            if let Some((default, max, trip)) = outlet.temperature_limits()
                && ([default, max, trip].iter().any(|value| !value.is_finite())
                    || default < 25.0
                    || default > max
                    || max >= trip
                    || trip > 60.0)
            {
                bail!(
                    "outlet {} temperature defaults and limits must satisfy 25 <= default <= max < trip <= 60 C",
                    outlet.id
                );
            }
            if outlet.min_flow_lpm <= 0.0
                || outlet.default_flow_lpm < outlet.min_flow_lpm
                || outlet.default_flow_lpm > outlet.max_flow_lpm
                || outlet.max_flow_lpm > 20.0
            {
                bail!(
                    "outlet {} flow limits must satisfy 0 < min <= default <= max <= 20 L/min",
                    outlet.id
                );
            }
            if !(1..=86_400).contains(&outlet.max_run_seconds) {
                bail!(
                    "outlet {} max_run_seconds must be between 1 and 86400",
                    outlet.id
                );
            }
            match &outlet.kind {
                OutletKind::Mixing {
                    probe, hot, cold, ..
                } => {
                    ensure!(
                        probe_ids.contains(probe.as_str()),
                        "outlet {} references unknown probe {}",
                        outlet.id,
                        probe
                    );
                    ensure!(
                        branch_ids.contains(hot.as_str()) && branch_ids.contains(cold.as_str()),
                        "outlet {} references an unknown mixing branch",
                        outlet.id
                    );
                    ensure!(
                        hot != cold,
                        "outlet {} cannot use one branch for both mixing sides",
                        outlet.id
                    );
                    ensure!(
                        assigned_branches.insert(hot.as_str())
                            && assigned_branches.insert(cold.as_str()),
                        "outlet {} reuses a branch assigned to another outlet",
                        outlet.id
                    );
                }
                OutletKind::Clean { branch } => {
                    ensure!(
                        branch_ids.contains(branch.as_str()),
                        "outlet {} references unknown branch {}",
                        outlet.id,
                        branch
                    );
                    ensure!(
                        assigned_branches.insert(branch.as_str()),
                        "outlet {} reuses a branch assigned to another outlet",
                        outlet.id
                    );
                }
            }
        }
        for valve in &self.valves {
            if let Some(curve) = &valve.curve {
                ensure!(
                    !curve.as_os_str().is_empty(),
                    "valve {} has an empty curve path",
                    valve.id
                );
            }
        }
        Ok(())
    }

    /// The configured valve with this ID, and where to reach it.
    pub(crate) fn locate_valve(&self, id: &str) -> Result<Located> {
        let valve = self
            .valves
            .iter()
            .find(|valve| valve.id == id)
            .with_context(|| format!("no valve {id} in the configuration"))?;
        self.locate(valve.unit, &valve.gateway)
    }

    pub(crate) fn locate_probe(&self, id: &str) -> Result<Located> {
        let probe = self
            .probes
            .iter()
            .find(|probe| probe.id == id)
            .with_context(|| format!("no probe {id} in the configuration"))?;
        self.locate(probe.unit.get(), &probe.gateway)
    }

    /// The configured branch with this ID: where to reach its valve and flowmeter, which may
    /// sit behind different gateways, and its calibration limits.
    pub(crate) fn locate_branch(&self, id: &str) -> Result<LocatedBranch> {
        let branch = self
            .branches
            .iter()
            .find(|branch| branch.id == id)
            .with_context(|| format!("no branch {id} in the configuration"))?;
        let meter = branch
            .flowmeter
            .as_ref()
            .and_then(|id| self.flowmeters.iter().find(|meter| meter.id == *id));
        Ok(LocatedBranch {
            valve: self.locate_valve(&branch.valve)?,
            flowmeter: meter
                .map(|meter| self.locate(meter.unit, &meter.gateway))
                .transpose()?,
            calibration_limits: branch.calibration_limits,
        })
    }

    fn locate(&self, unit: u8, gateway: &str) -> Result<Located> {
        let gateway = self
            .gateways
            .iter()
            .find(|item| item.id == gateway)
            .context("validated device gateway disappeared")?;
        Ok(Located {
            unit,
            endpoint: gateway.modbus_endpoint.clone(),
        })
    }
}

/// A configured device's unit ID and its gateway's Modbus endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Located {
    pub unit: u8,
    pub endpoint: Endpoint,
}

#[derive(Clone, Debug)]
pub(crate) struct LocatedBranch {
    pub valve: Located,
    pub flowmeter: Option<Located>,
    pub calibration_limits: CalibrationLimits,
}

pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 48
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || !id.as_bytes()[0].is_ascii_lowercase()
    {
        bail!(
            "IDs must start with a lowercase ASCII letter and contain only lowercase letters, digits or hyphens (maximum 48 characters)"
        );
    }
    Ok(())
}

fn default_installation_id() -> String {
    "plestev".to_owned()
}

fn physical_endpoint<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Endpoint, D::Error> {
    let endpoint = String::deserialize(input)?;
    net::modbus_endpoint(&endpoint)
        .map_err(|error| serde::de::Error::custom(format_args!("{error:#}")))
}

fn probe_address<'de, D: serde::Deserializer<'de>>(input: D) -> Result<sbwr::Address, D::Error> {
    let unit = u8::deserialize(input)?;
    sbwr::Address::new(unit)
        .ok_or_else(|| serde::de::Error::custom(format_args!("probe unit {unit} is outside 1-247")))
}

fn install_date<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Date>, D::Error> {
    match Datetime::deserialize(input)? {
        Datetime {
            date: Some(date),
            time: None,
            offset: None,
        } => Ok(Some(date)),
        other => Err(serde::de::Error::custom(format_args!(
            "installed must be a date such as 2026-12-22, not {other}"
        ))),
    }
}

#[derive(Deserialize)]
struct CalibrationFile {
    settings: CalibrationFileSettings,
    opening: CalibrationFileCurve,
    closing: CalibrationFileCurve,
    linear_flow: CalibrationFileInverse,
}

#[derive(Deserialize)]
struct CalibrationFileSettings {
    simulated: bool,
    valve: u8,
    flowmeter: u8,
    max_percent: u8,
}

#[derive(Deserialize)]
struct CalibrationFileCurve {
    points: Vec<CalibrationFilePoint>,
}

#[derive(Deserialize)]
struct CalibrationFilePoint {
    feedback_percent: f64,
    fitted_lpm: f64,
}

#[derive(Deserialize)]
struct CalibrationFileInverse {
    full_scale_lpm: f64,
    target_counts_by_percent: Vec<u16>,
}

fn default_flow_models() -> [ValveFlowModel; 2] {
    [ValveFlowModel::Linear, ValveFlowModel::Linear]
}

fn linear_flow_model() -> ValveFlowModel {
    ValveFlowModel::Linear
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ServiceConfig {
        ServiceConfig::from_toml(include_str!("../../../config.toml")).unwrap()
    }

    #[test]
    fn validates_unique_outlets_and_profile_bounds() {
        assert!(config().validate().is_ok());
        let mut duplicate = config();
        duplicate.outlets.push(duplicate.outlets[0].clone());
        assert!(duplicate.validate().is_err());
        let mut unsafe_target = config();
        if let OutletKind::Mixing {
            max_temperature_c, ..
        } = &mut unsafe_target.outlets[0].kind
        {
            *max_temperature_c = 50.0;
        }
        assert!(unsafe_target.validate().is_err());
        let mut invalid_flow = config();
        invalid_flow.outlets[0].default_flow_lpm = f64::NAN;
        assert!(invalid_flow.validate().is_err());
    }

    #[test]
    fn non_loopback_mqtt_requires_tls_or_explicit_plaintext_opt_in() {
        let mut config = config();
        config.mqtt = toml::from_str(r#"host = "wsl""#).unwrap();
        assert!(config.validate().is_err());

        config.mqtt.tls = true;
        config.validate().unwrap();

        config.mqtt = toml::from_str("host = \"wsl\"\nallow_plaintext_remote = true").unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn loads_toml_and_rejects_bad_ids() {
        assert_eq!(config().outlets[0].id, "shower");
        let invalid =
            include_str!("../../../config.toml").replace("id = \"shower\"", "id = \"Shower\"");
        assert!(ServiceConfig::from_toml(&invalid).is_err());
        let unknown = format!(
            "{}\n[unknown]\nfield = true",
            include_str!("../../../config.toml")
        );
        assert!(ServiceConfig::from_toml(&unknown).is_err());
        assert!(validate_id("Kitchen").is_err());
        assert!(validate_id("bad id").is_err());
    }

    #[test]
    fn installation_configuration_records_both_pairs_and_curves() {
        let config = ServiceConfig::from_toml(include_str!("../../../config.toml"))
            .expect("installation configuration should be valid");
        assert_eq!(
            config
                .outlets
                .iter()
                .map(|outlet| outlet.id.as_str())
                .collect::<Vec<_>>(),
            ["shower"]
        );
        assert_eq!(config.valves.len(), 2);
        assert_eq!(config.flowmeters.len(), 2);
        assert_eq!(config.branches.len(), 2);
        let simulation = config.simulated_installation().unwrap();
        assert_eq!(
            simulation
                .branches
                .iter()
                .map(|branch| (branch.meter_gateway.as_deref(), branch.meter_unit))
                .collect::<Vec<_>>(),
            [(Some("dr134"), Some(50)), (Some("dr134"), Some(51))]
        );
        assert_eq!(
            config
                .probes
                .iter()
                .map(|probe| (probe.id.as_str(), probe.gateway.as_str(), probe.unit.get()))
                .collect::<Vec<_>>(),
            [("shower-mixed-temperature", "dr134", 30)]
        );
        let endpoint = |host: &str| net::modbus_endpoint(host).unwrap();
        let (waveshare, dr134) = (endpoint("192.168.1.200"), endpoint("192.168.1.112"));
        for (branch, valve, meter) in [("shower-hot", 70, 50), ("shower-cold", 71, 51)] {
            let located = config.locate_branch(branch).unwrap();
            assert_eq!(
                (located.valve, located.flowmeter),
                (
                    Located {
                        unit: valve,
                        endpoint: waveshare.clone()
                    },
                    Some(Located {
                        unit: meter,
                        endpoint: dr134.clone()
                    })
                ),
                "{branch}"
            );
            let limits = located.calibration_limits;
            assert_eq!(
                (limits.max_percent, limits.max_flow_lpm, limits.max_seconds),
                (Some(100), Some(15.0), Some(900))
            );
        }
        assert!(config.locate_branch("shower").is_err());
        assert!(config.locate_valve("valve-72").is_err());
        let geometry = |unit| {
            let valve = config
                .valves
                .iter()
                .find(|valve| valve.unit == unit)
                .unwrap();
            (valve.nominal_diameter_mm, valve.v_port_angle_degrees)
        };
        assert_eq!((geometry(70), geometry(71)), ((20, 30), (25, 30)));
        assert_eq!(
            config
                .valves
                .iter()
                .find(|valve| valve.unit == 71)
                .unwrap()
                .curve
                .as_deref(),
            Some(Path::new("docs/a20/calibrations/valve-71.toml"))
        );
    }

    #[test]
    fn branch_flowmeters_are_optional_in_simulation_configuration() {
        let contents = include_str!("../../../config.toml")
            .replace("flowmeter = \"flowmeter-50\"\n", "")
            .replace("flowmeter = \"flowmeter-51\"\n", "")
            .replace(
                "[[flowmeters]]\nid = \"flowmeter-50\"\ngateway = \"dr134\"\nunit = 50\n\n",
                "",
            )
            .replace(
                "[[flowmeters]]\nid = \"flowmeter-51\"\ngateway = \"dr134\"\nunit = 51\n\n",
                "",
            );
        let config = ServiceConfig::from_toml(&contents).unwrap();
        assert!(config.flowmeters.is_empty());
        assert!(
            config
                .branches
                .iter()
                .all(|branch| branch.flowmeter.is_none())
        );
        let installation = config.simulated_installation().unwrap();
        assert!(
            installation
                .branches
                .iter()
                .all(|branch| branch.meter_gateway.is_none() && branch.meter_unit.is_none())
        );
    }

    #[test]
    fn service_load_resolves_the_selected_curve_relative_to_the_config() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&config_path).unwrap();
        let shower = config
            .outlets
            .iter()
            .find(|outlet| outlet.id == "shower")
            .unwrap();
        let ValveFlowModel::Measured(curve) = &shower.flow_models[1] else {
            panic!("shower cold branch did not load its measured curve");
        };
        assert!((curve.full_scale_lpm() - 12.255920479212403).abs() < 1e-12);
        assert_eq!(curve.target_per_mille(curve.full_scale_lpm(), true), 569);
    }

    #[test]
    fn inventory_rejects_dangling_references_and_duplicate_units() {
        let mut config = ServiceConfig::from_toml(include_str!("../../../config.toml")).unwrap();
        config.branches[0].flowmeter = Some("missing".to_owned());
        assert!(config.validate().is_err());
        let mut config = ServiceConfig::from_toml(include_str!("../../../config.toml")).unwrap();
        config.valves[1].unit = config.valves[0].unit;
        assert!(config.validate().is_err());
        let mut config = ServiceConfig::from_toml(include_str!("../../../config.toml")).unwrap();
        config.probes[0].unit = sbwr::Address::new(config.flowmeters[0].unit).unwrap();
        assert!(config.validate().is_err());
        // Above the SBWR's address range, which a valve or meter could use.
        let config = include_str!("../../../config.toml").replace("unit = 30", "unit = 248");
        assert!(ServiceConfig::from_toml(&config).is_err());
    }

    #[test]
    fn parking_valves_need_an_install_date_and_nothing_finer() {
        let config = include_str!("../../../config.toml");
        assert!(config.contains("installed = 2026-12-22\n"));
        let undated = config.replace("installed = 2026-12-22\n", "");
        assert!(ServiceConfig::from_toml(&undated).is_err());
        let timed = config.replace("installed = 2026-12-22", "installed = 2026-12-22T10:00:00");
        assert!(ServiceConfig::from_toml(&timed).is_err());
    }
}
