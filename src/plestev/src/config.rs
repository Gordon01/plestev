use std::collections::HashSet;
use std::net::IpAddr;

use anyhow::{Context, Result, bail};
use plestev_devices::bus::MAX_CHANNELS;
use serde::Deserialize;

use crate::gateway::GatewayConfig;

#[derive(Clone, Debug, Deserialize)]
pub struct ServiceConfig {
    #[serde(default = "default_installation_id")]
    pub installation_id: String,
    #[serde(default)]
    pub mqtt: MqttConfig,
    #[serde(default)]
    pub simulator: SimulatorConfig,
    /// A serial gateway to bring to its settings when the service starts.
    pub gateway: Option<GatewayConfig>,
    pub outlets: Vec<OutletConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub tls: bool,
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
    pub default_temperature_c: f64,
    pub max_temperature_c: f64,
    pub trip_temperature_c: f64,
    pub default_flow_lpm: f64,
    pub max_flow_lpm: f64,
    pub max_run_seconds: u64,
}

impl ServiceConfig {
    pub fn from_toml(contents: &str) -> Result<Self> {
        let config: Self = toml::from_str(contents).context("parse TOML configuration")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        validate_id(&self.installation_id).context("invalid installation_id")?;
        if self.outlets.is_empty() || self.outlets.len() > MAX_CHANNELS {
            bail!("configure between 1 and {MAX_CHANNELS} outlets");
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
        if !host_is_local && !self.mqtt.tls {
            bail!("TLS must be enabled for a non-loopback MQTT broker");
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
        if let Some(gateway) = &self.gateway {
            if gateway.host.trim().is_empty() {
                bail!("gateway host must not be empty");
            }
            gateway
                .settings
                .check()
                .context("invalid gateway settings")?;
        }

        let mut ids = HashSet::with_capacity(self.outlets.len());
        for outlet in &self.outlets {
            validate_id(&outlet.id).with_context(|| format!("invalid outlet id: {}", outlet.id))?;
            if !ids.insert(&outlet.id) {
                bail!("duplicate outlet id: {}", outlet.id);
            }
            if outlet.name.trim().is_empty() {
                bail!("outlet {} must have a name", outlet.id);
            }
            for (name, value) in [
                ("default_temperature_c", outlet.default_temperature_c),
                ("max_temperature_c", outlet.max_temperature_c),
                ("trip_temperature_c", outlet.trip_temperature_c),
                ("default_flow_lpm", outlet.default_flow_lpm),
                ("max_flow_lpm", outlet.max_flow_lpm),
            ] {
                if !value.is_finite() {
                    bail!("outlet {} {name} must be finite", outlet.id);
                }
            }
            if outlet.default_temperature_c < 25.0
                || outlet.default_temperature_c > outlet.max_temperature_c
                || outlet.max_temperature_c >= outlet.trip_temperature_c
                || outlet.trip_temperature_c > 60.0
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
        }
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use plestev_devices::gateway::{Mode, Parity};

    fn config() -> ServiceConfig {
        ServiceConfig {
            installation_id: "house".to_owned(),
            mqtt: MqttConfig::default(),
            simulator: SimulatorConfig::default(),
            gateway: None,
            outlets: vec![OutletConfig {
                id: "shower".to_owned(),
                name: "Shower (simulation)".to_owned(),
                default_temperature_c: 38.0,
                max_temperature_c: 40.0,
                trip_temperature_c: 42.0,
                default_flow_lpm: 7.0,
                max_flow_lpm: 8.0,
                max_run_seconds: 900,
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
        unsafe_target.outlets[0].max_temperature_c = 42.0;
        assert!(unsafe_target.validate().is_err());
        let mut invalid_flow = config();
        invalid_flow.outlets[0].default_flow_lpm = f64::NAN;
        assert!(invalid_flow.validate().is_err());
    }

    #[test]
    fn loads_toml_and_rejects_bad_ids() {
        let loaded = ServiceConfig::from_toml(
            r#"
installation_id = "house"

[[outlets]]
id = "bathroom-hand-faucet"
name = "Bathroom hand faucet (simulation)"
default_temperature_c = 35.0
max_temperature_c = 38.0
trip_temperature_c = 40.0
default_flow_lpm = 4.0
max_flow_lpm = 6.0
max_run_seconds = 180
"#,
        )
        .unwrap();
        assert_eq!(loaded.outlets[0].id, "bathroom-hand-faucet");
        assert!(validate_id("Kitchen").is_err());
        assert!(validate_id("bad id").is_err());
    }

    #[test]
    fn gateway_settings_are_checked_when_loading() {
        let load = |gateway: &str| {
            ServiceConfig::from_toml(&format!(
                r#"{gateway}

[[outlets]]
id = "shower"
name = "Shower"
default_temperature_c = 38.0
max_temperature_c = 40.0
trip_temperature_c = 42.0
default_flow_lpm = 7.0
max_flow_lpm = 8.0
max_run_seconds = 900
"#
            ))
        };
        let loaded = load(
            r#"
[gateway]
host = "192.168.1.200"
device_id = "28-82-C7-34-23-DE"

[gateway.settings]
parity = "even"
mode = "multi-host"
multi_host_wait_ms = 288
"#,
        )
        .unwrap();
        let gateway = loaded.gateway.unwrap();
        assert_eq!(gateway.device_id.unwrap().to_string(), "28-82-C7-34-23-DE");
        assert_eq!(gateway.settings.parity, Some(Parity::Even));
        assert_eq!(gateway.settings.mode, Some(Mode::MultiHost));
        assert!(load("").unwrap().gateway.is_none());
        let wait_only =
            load("[gateway]\nhost = \"gw\"\n[gateway.settings]\nmulti_host_wait_ms = 512")
                .unwrap()
                .gateway
                .unwrap();
        assert_eq!(wait_only.settings.multi_host_wait_ms.unwrap().ms(), 512);

        for bad in [
            "[gateway]\nhost = \"\"",
            "[gateway]\nhost = \"gw\"\nport = 1092",
            "[gateway]\nhost = \"gw\"\ndevice_id = \"28-82\"",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nspeed = 9600",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nparity = \"evn\"",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nbaud = 9601",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nmodbus_port = 0",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nname = \"much too long\"",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nmulti_host_wait_ms = 9000",
            "[gateway]\nhost = \"gw\"\n[gateway.settings]\nmode = \"simple\"\nmulti_host_wait_ms = 512",
        ] {
            assert!(load(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn example_configuration_is_valid() {
        let config = ServiceConfig::from_toml(include_str!("../../../config.example.toml"))
            .expect("example configuration should be valid");
        assert_eq!(
            config
                .outlets
                .iter()
                .map(|outlet| outlet.id.as_str())
                .collect::<Vec<_>>(),
            ["shower", "bathroom-hand-faucet", "kitchen"]
        );
    }
}
