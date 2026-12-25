use std::{
    collections::{HashMap, HashSet},
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use plestev_devices::{
    curve::{FlowPoint, MeasuredFlowCurve, ValveFlowModel},
    sbwr,
};
use serde::Deserialize;

use crate::gateway::GatewayConfig;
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
    #[serde(default)]
    pub simulator: SimulatorConfig,
    /// A serial gateway to bring to its settings when the service starts.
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

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct SimulatorConfig {
    pub capacity_lpm: f64,
}

impl Default for SimulatorConfig {
    fn default() -> Self {
        Self { capacity_lpm: 16.0 }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct OutletConfig {
    pub id: String,
    pub name: String,
    pub default_flow_lpm: f64,
    pub max_flow_lpm: f64,
    pub max_run_seconds: u64,
    #[serde(flatten)]
    pub kind: OutletKind,
    #[serde(skip, default = "default_simulation_models")]
    pub simulation_flow_models: [ValveFlowModel; 2],
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutletKind {
    Mixing {
        default_temperature_c: f64,
        max_temperature_c: f64,
        trip_temperature_c: f64,
        probe: ProbeKind,
        hot: SimulationValve,
        cold: SimulationValve,
    },
    Clean {
        branch: SimulationValve,
    },
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    Simulated,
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

    pub fn simulation_valves(&self) -> [Option<String>; 2] {
        fn inventory_valve(valve: &SimulationValve) -> Option<String> {
            match valve {
                SimulationValve::Linear => None,
                SimulationValve::Inventory { valve } => Some(valve.clone()),
            }
        }
        match &self.kind {
            OutletKind::Mixing { hot, cold, .. } => [inventory_valve(hot), inventory_valve(cold)],
            OutletKind::Clean { branch } => [inventory_valve(branch), None],
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "model", rename_all = "snake_case")]
pub enum SimulationValve {
    Linear,
    Inventory { valve: String },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledGateway {
    pub id: String,
    #[serde(deserialize_with = "physical_endpoint")]
    pub(crate) modbus_endpoint: Endpoint,
    #[serde(default)]
    pub manage: bool,
    pub management: Option<GatewayConfig>,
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
    pub flowmeter: String,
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
        let mut models = HashMap::new();
        for valve in &self.valves {
            let Some(curve_path) = valve.curve.as_ref() else {
                models.insert(valve.id.as_str(), ValveFlowModel::Linear);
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
            let meter = self
                .flowmeters
                .iter()
                .find(|meter| meter.id == branch.flowmeter)
                .context("validated branch flowmeter disappeared")?;
            ensure!(
                document.settings.flowmeter == meter.unit,
                "curve {} pairs valve {} with flowmeter {}, not configured flowmeter {}",
                path.display(),
                valve.unit,
                document.settings.flowmeter,
                meter.unit
            );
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
            models.insert(valve.id.as_str(), ValveFlowModel::Measured(curve));
        }

        for outlet in &mut self.outlets {
            let refs = outlet.simulation_valves();
            for (index, valve_id) in refs.into_iter().enumerate() {
                if let Some(valve_id) = valve_id {
                    outlet.simulation_flow_models[index] =
                        models.get(valve_id.as_str()).cloned().with_context(|| {
                            format!(
                                "outlet {} references missing valve model {valve_id}",
                                outlet.id
                            )
                        })?;
                }
            }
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
        if !self.simulator.capacity_lpm.is_finite()
            || !(0.1..=100.0).contains(&self.simulator.capacity_lpm)
        {
            bail!("simulator capacity must be between 0.1 and 100 L/min");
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
            if gateway.manage {
                let management = gateway.management.as_ref().with_context(|| {
                    format!("gateway {} enables management without settings", gateway.id)
                })?;
                management.check()?;
            } else {
                ensure!(
                    gateway.management.is_none(),
                    "gateway {} has management settings but manage is false",
                    gateway.id
                );
            }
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
                flowmeter_by_id.contains_key(branch.flowmeter.as_str()),
                "branch {} references unknown flowmeter {}",
                branch.id,
                branch.flowmeter
            );
            ensure!(
                assigned_devices.insert(branch.valve.as_str())
                    && assigned_devices.insert(branch.flowmeter.as_str()),
                "branch {} reuses an assigned device",
                branch.id
            );
            branch
                .calibration_limits
                .validate()
                .with_context(|| format!("invalid calibration limits for branch {}", branch.id))?;
        }
        for outlet in &self.outlets {
            validate_id(&outlet.id).with_context(|| format!("invalid outlet id: {}", outlet.id))?;
            if !ids.insert(&outlet.id) {
                bail!("duplicate outlet id: {}", outlet.id);
            }
            if outlet.name.trim().is_empty() {
                bail!("outlet {} must have a name", outlet.id);
            }
            for (name, value) in [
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
            if outlet.default_flow_lpm <= 0.0
                || outlet.default_flow_lpm > outlet.max_flow_lpm
                || outlet.max_flow_lpm > 20.0
            {
                bail!(
                    "outlet {} flow limits must satisfy 0 < default <= max <= 20 L/min",
                    outlet.id
                );
            }
            if !(1..=86_400).contains(&outlet.max_run_seconds) {
                bail!(
                    "outlet {} max_run_seconds must be between 1 and 86400",
                    outlet.id
                );
            }
            for valve_id in outlet.simulation_valves().into_iter().flatten() {
                ensure!(
                    valve_by_id.contains_key(valve_id.as_str()),
                    "outlet {} simulation references unknown valve {}",
                    outlet.id,
                    valve_id
                );
            }
            match &outlet.kind {
                OutletKind::Mixing {
                    probe, hot, cold, ..
                } => {
                    let _ = probe;
                    ensure!(
                        !matches!((hot, cold), (SimulationValve::Inventory { valve: a }, SimulationValve::Inventory { valve: b }) if a == b),
                        "outlet {} cannot use one valve for both mixing branches",
                        outlet.id
                    );
                }
                OutletKind::Clean { .. } => {}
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
        for gateway in &self.gateways {
            if let Some(management) = &gateway.management {
                ensure!(
                    management.host() != gateway.modbus_endpoint.to_string(),
                    "gateway {} management and Modbus endpoints must be configured separately",
                    gateway.id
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

    /// The configured branch with this ID: where to reach its valve and flowmeter, which may
    /// sit behind different gateways, and its calibration limits.
    pub(crate) fn locate_branch(&self, id: &str) -> Result<LocatedBranch> {
        let branch = self
            .branches
            .iter()
            .find(|branch| branch.id == id)
            .with_context(|| format!("no branch {id} in the configuration"))?;
        let meter = self
            .flowmeters
            .iter()
            .find(|meter| meter.id == branch.flowmeter)
            .context("validated branch flowmeter disappeared")?;
        Ok(LocatedBranch {
            valve: self.locate_valve(&branch.valve)?,
            flowmeter: self.locate(meter.unit, &meter.gateway)?,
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
    pub flowmeter: Located,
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

fn default_simulation_models() -> [ValveFlowModel; 2] {
    [ValveFlowModel::Linear, ValveFlowModel::Linear]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ServiceConfig {
        ServiceConfig {
            installation_id: "house".to_owned(),
            mqtt: MqttConfig::default(),
            simulator: SimulatorConfig::default(),
            gateways: Vec::new(),
            valves: Vec::new(),
            flowmeters: Vec::new(),
            probes: Vec::new(),
            branches: Vec::new(),
            outlets: vec![OutletConfig {
                id: "shower".to_owned(),
                name: "Shower (simulation)".to_owned(),
                default_flow_lpm: 7.0,
                max_flow_lpm: 8.0,
                max_run_seconds: 900,
                kind: OutletKind::Mixing {
                    default_temperature_c: 38.0,
                    max_temperature_c: 40.0,
                    trip_temperature_c: 42.0,
                    probe: ProbeKind::Simulated,
                    hot: SimulationValve::Linear,
                    cold: SimulationValve::Linear,
                },
                simulation_flow_models: default_simulation_models(),
            }],
        }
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
            *max_temperature_c = 42.0;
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
        let loaded = ServiceConfig::from_toml(
            r#"
installation_id = "house"

[[outlets]]
id = "bathroom-hand-faucet"
name = "Bathroom hand faucet (simulation)"
type = "clean"
branch = { model = "linear" }
default_flow_lpm = 4.0
max_flow_lpm = 6.0
max_run_seconds = 180
"#,
        )
        .unwrap();
        assert_eq!(loaded.outlets[0].id, "bathroom-hand-faucet");
        assert!(
            ServiceConfig::from_toml(
                r#"
[gateway]
model = "waveshare"
host = "127.0.0.1"

[[outlets]]
id = "faucet"
name = "Faucet"
type = "clean"
branch = { model = "linear" }
default_flow_lpm = 1.0
max_flow_lpm = 2.0
max_run_seconds = 60
"#
            )
            .is_err()
        );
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
            ["shower", "bathroom-hand-faucet", "kitchen"]
        );
        assert_eq!(config.valves.len(), 2);
        assert_eq!(config.flowmeters.len(), 2);
        assert_eq!(config.branches.len(), 2);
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
                    Located {
                        unit: meter,
                        endpoint: dr134.clone()
                    }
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
        assert_eq!(
            config
                .gateways
                .iter()
                .map(|gateway| (gateway.id.as_str(), gateway.manage))
                .collect::<Vec<_>>(),
            [("waveshare", false), ("dr134", true)]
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
        let ValveFlowModel::Measured(curve) = &shower.simulation_flow_models[1] else {
            panic!("shower cold branch did not load its measured curve");
        };
        assert!((curve.full_scale_lpm() - 12.255920479212403).abs() < 1e-12);
        assert_eq!(curve.target_per_mille(curve.full_scale_lpm(), true), 569);
    }

    #[test]
    fn inventory_rejects_dangling_references_and_duplicate_units() {
        let mut config = ServiceConfig::from_toml(include_str!("../../../config.toml")).unwrap();
        config.branches[0].flowmeter = "missing".to_owned();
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
}
