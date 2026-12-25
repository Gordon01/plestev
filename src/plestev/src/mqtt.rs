use std::{collections::HashMap, str, time::Duration};

use anyhow::{Context, Result, bail};
use plestev_devices::a20;
use rumqttc::{
    Transport,
    v5::{
        AsyncClient, ConnectionError, Event, EventLoop, MqttOptions,
        mqttbytes::{
            QoS,
            v5::{Filter, LastWill, Publish, RetainForwardRule},
        },
    },
};
use serde_json::{Value, json};
use tokio::{sync::mpsc, time};

use crate::{
    config::{OutletConfig, OutletKind, ServiceConfig},
    controller::{OutletController, OutletState},
    modbus::{OutletSample, ReadError, ValveFeedback},
};

const MQTT_QUEUE_CAPACITY: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub enum MqttCommand {
    Start(usize),
    Stop(usize),
    SetTemperature(usize, f64),
    SetFlow(usize, f64),
    Reset(usize),
}

#[derive(Clone, Copy)]
enum Route {
    StartStop(usize),
    Temperature(usize),
    Flow(usize),
    Reset(usize),
}

pub struct MqttBridge {
    client: AsyncClient,
    events: mpsc::Receiver<Result<Event, ConnectionError>>,
    subscriptions: Vec<String>,
    routes: HashMap<String, Route>,
    base_topic: String,
    availability_topic: String,
    ha_status_topic: String,
    allow_retained_presence: bool,
    connected: bool,
    ha_online: bool,
}

impl MqttBridge {
    pub fn new(config: &ServiceConfig) -> Result<Self> {
        let username = read_environment_secret(&config.mqtt.username_env)?;
        let password = read_environment_secret(&config.mqtt.password_env)?;
        if username.is_some() != password.is_some() {
            bail!("MQTT username and password environment variables must be set together");
        }

        let mut options =
            MqttOptions::new(&config.mqtt.client_id, &config.mqtt.host, config.mqtt.port);
        options.set_keep_alive(Duration::from_secs(30));
        options.set_clean_start(true);
        if let (Some(username), Some(password)) = (username, password) {
            options.set_credentials(username, password);
        }
        if config.mqtt.tls {
            options.set_transport(Transport::tls_with_default_config());
        }

        let base_topic = format!("plestev/{}", config.installation_id);
        let availability_topic = format!("{base_topic}/availability");
        options.set_last_will(LastWill::new(
            availability_topic.clone(),
            "offline",
            QoS::AtLeastOnce,
            true,
            None,
        ));
        let (client, eventloop) = AsyncClient::new(options, MQTT_QUEUE_CAPACITY);
        let (event_tx, events) = mpsc::channel(MQTT_QUEUE_CAPACITY);
        tokio::spawn(run_event_loop(eventloop, event_tx));

        let mut bridge = Self {
            client,
            events,
            subscriptions: vec![config.mqtt.ha_status_topic.clone()],
            routes: HashMap::new(),
            base_topic,
            availability_topic,
            ha_status_topic: config.mqtt.ha_status_topic.clone(),
            allow_retained_presence: config.mqtt.allow_retained_presence,
            connected: false,
            ha_online: false,
        };
        for (index, outlet) in config.outlets.iter().enumerate() {
            bridge.add_outlet_routes(index, outlet);
        }
        Ok(bridge)
    }

    fn add_outlet_routes(&mut self, index: usize, outlet: &OutletConfig) {
        let root = self.outlet_topic(&outlet.id);
        let routes = [
            (format!("{root}/start/set"), Route::StartStop(index)),
            (format!("{root}/target_flow/set"), Route::Flow(index)),
            (format!("{root}/reset/set"), Route::Reset(index)),
        ];
        for (topic, route) in routes {
            self.subscriptions.push(topic.clone());
            self.routes.insert(topic, route);
        }
        if outlet.temperature_limits().is_some() {
            let topic = format!("{root}/target_temperature/set");
            self.subscriptions.push(topic.clone());
            self.routes.insert(topic, Route::Temperature(index));
        }
    }

    pub async fn recv(&mut self) -> Option<Result<Event, ConnectionError>> {
        self.events.recv().await
    }

    pub fn is_ha_online(&self) -> bool {
        self.connected && self.ha_online
    }

    pub fn on_disconnected(&mut self) {
        self.connected = false;
        self.ha_online = false;
    }

    pub fn on_connected(&mut self, config: &ServiceConfig) -> Result<()> {
        self.connected = true;
        self.ha_online = false;
        let filters = self
            .subscriptions
            .iter()
            .map(|topic| {
                let mut filter = Filter::new(topic, QoS::AtMostOnce);
                filter.preserve_retain = true;
                filter.retain_forward_rule = RetainForwardRule::OnEverySubscribe;
                filter
            })
            .collect::<Vec<_>>();
        self.client
            .try_subscribe_many(filters)
            .context("subscribe to MQTT command and presence topics")?;
        self.publish(
            self.availability_topic.clone(),
            "online",
            QoS::AtLeastOnce,
            true,
        )?;
        self.publish_discovery(config)
    }

    pub fn handle_publish(&mut self, publish: &Publish) -> Result<Option<MqttCommand>> {
        let topic = str::from_utf8(&publish.topic).context("MQTT topic is not UTF-8")?;
        let payload = str::from_utf8(&publish.payload).context("MQTT payload is not UTF-8")?;
        if topic == self.ha_status_topic {
            self.ha_online = if payload == "online" {
                !publish.retain || self.allow_retained_presence
            } else {
                false
            };
            return Ok(None);
        }
        let Some(route) = self.routes.get(topic).copied() else {
            return Ok(None);
        };
        // Home Assistant announces itself only when it connects. A fresh command shows it is
        // live now, so a service started after it does not wait for the next announcement.
        if !publish.retain {
            self.ha_online = true;
        }

        match route {
            Route::StartStop(index) => match payload {
                "ON" if !publish.retain => Ok(Some(MqttCommand::Start(index))),
                "ON" => Ok(None),
                "OFF" => Ok(Some(MqttCommand::Stop(index))),
                _ => bail!("start/stop command must be ON or OFF"),
            },
            Route::Temperature(index) if !publish.retain => {
                let value = payload
                    .parse::<f64>()
                    .context("temperature command must be a number")?;
                Ok(Some(MqttCommand::SetTemperature(index, value)))
            }
            Route::Flow(index) if !publish.retain => {
                let value = payload
                    .parse::<f64>()
                    .context("flow command must be a number")?;
                Ok(Some(MqttCommand::SetFlow(index, value)))
            }
            Route::Reset(index) if !publish.retain && payload == "RESET" => {
                Ok(Some(MqttCommand::Reset(index)))
            }
            Route::Temperature(_) | Route::Flow(_) | Route::Reset(_) => Ok(None),
        }
    }

    pub fn publish_state(
        &self,
        controllers: &[OutletController],
        readings: Option<&[Result<OutletSample, ReadError>]>,
    ) -> Result<()> {
        for (index, controller) in controllers.iter().enumerate() {
            let id = &controller.config().id;
            let root = self.outlet_topic(id);
            let sample = readings.and_then(|values| values.get(index));
            let sample_value = sample.and_then(|sample| sample.as_ref().ok());
            let reading = sample_value.map(|sample| &sample.reading);
            let valve_feedback = sample_value.map(|sample| sample.valves);
            let switch_state = if matches!(
                controller.state(),
                OutletState::Off | OutletState::Faulted { .. }
            ) {
                "OFF"
            } else {
                "ON"
            };
            self.publish(
                format!("{root}/start/state"),
                switch_state,
                QoS::AtLeastOnce,
                true,
            )?;
            if let Some(target) = controller.target_temperature_c() {
                self.publish(
                    format!("{root}/target_temperature/state"),
                    format!("{target:.1}"),
                    QoS::AtLeastOnce,
                    true,
                )?;
            }
            self.publish(
                format!("{root}/target_flow/state"),
                format!("{:.1}", controller.target_flow_lpm()),
                QoS::AtLeastOnce,
                true,
            )?;
            let mut telemetry = vec![("flow_total", reading.map(|value| value.total_flow_lpm()))];
            if controller.config().temperature_limits().is_some() {
                telemetry.extend([
                    (
                        "temperature",
                        reading.and_then(|value| value.mixed_temperature_c),
                    ),
                    ("flow_hot", reading.map(|value| value.hot_flow_lpm)),
                    ("flow_cold", reading.map(|value| value.cold_flow_lpm)),
                    (
                        "valve_hot_feedback",
                        match valve_feedback {
                            Some(ValveFeedback::Mixing { hot, .. }) => {
                                Some(a20::feedback_percent(hot.feedback))
                            }
                            _ => None,
                        },
                    ),
                    (
                        "valve_cold_feedback",
                        match valve_feedback {
                            Some(ValveFeedback::Mixing { cold, .. }) => {
                                Some(a20::feedback_percent(cold.feedback))
                            }
                            _ => None,
                        },
                    ),
                ]);
            } else {
                telemetry.extend([
                    ("flow", reading.and_then(|value| value.clean_flow_lpm)),
                    (
                        "valve_feedback",
                        match valve_feedback {
                            Some(ValveFeedback::Clean { valve }) => {
                                Some(a20::feedback_percent(valve.feedback))
                            }
                            _ => None,
                        },
                    ),
                ]);
            }
            for (name, value) in telemetry {
                self.publish(
                    format!("{root}/{name}"),
                    value.map_or_else(|| "unknown".to_owned(), |value| format!("{value:.1}")),
                    QoS::AtLeastOnce,
                    true,
                )?;
            }
            self.publish(
                format!("{root}/flow_shortfall"),
                format!("{:.1}", controller.flow_shortfall_lpm()),
                QoS::AtLeastOnce,
                true,
            )?;
            self.publish(
                format!("{root}/state"),
                controller.state_name(),
                QoS::AtLeastOnce,
                true,
            )?;
            self.publish(
                format!("{root}/sensor_status"),
                match sample {
                    Some(Err(_)) => "unavailable",
                    Some(Ok(_)) => "available",
                    None => "unknown",
                },
                QoS::AtLeastOnce,
                true,
            )?;
            let (fault, closure) = match controller.state() {
                OutletState::Faulted {
                    reason,
                    flowmeter_reports_stopped,
                } => (
                    reason.as_str(),
                    if *flowmeter_reports_stopped {
                        "meter-reported-stopped"
                    } else {
                        "unconfirmed"
                    },
                ),
                _ => (
                    "none",
                    if controller.flowmeter_reports_stopped() {
                        "meter-reported-stopped"
                    } else if matches!(
                        controller.state(),
                        OutletState::ProvingColdFlow
                            | OutletState::Regulating
                            | OutletState::Stopping
                    ) {
                        "open"
                    } else {
                        "unverified"
                    },
                ),
            };
            self.publish(format!("{root}/fault"), fault, QoS::AtLeastOnce, true)?;
            self.publish(
                format!("{root}/fault_latched"),
                if controller.has_fault() { "ON" } else { "OFF" },
                QoS::AtLeastOnce,
                true,
            )?;
            self.publish(format!("{root}/closure"), closure, QoS::AtLeastOnce, true)?;
            let demand = controller.demand();
            if controller.config().temperature_limits().is_some() {
                self.publish(
                    format!("{root}/valve_hot"),
                    demand.hot_per_mille.to_string(),
                    QoS::AtLeastOnce,
                    true,
                )?;
                self.publish(
                    format!("{root}/valve_cold"),
                    demand.cold_per_mille.to_string(),
                    QoS::AtLeastOnce,
                    true,
                )?;
            } else {
                self.publish(
                    format!("{root}/valve"),
                    demand.clean_per_mille.to_string(),
                    QoS::AtLeastOnce,
                    true,
                )?;
            }
        }
        Ok(())
    }

    fn publish_discovery(&self, config: &ServiceConfig) -> Result<()> {
        for outlet in &config.outlets {
            self.publish_outlet_discovery(config, outlet)?;
        }
        Ok(())
    }

    fn publish_outlet_discovery(
        &self,
        config: &ServiceConfig,
        outlet: &OutletConfig,
    ) -> Result<()> {
        let root = self.outlet_topic(&outlet.id);
        let object_id = outlet.id.replace('-', "_");
        let device = json!({
            "identifiers": [format!("plestev_{}_{}", config.installation_id, outlet.id)],
            "name": outlet.name,
            "manufacturer": "Plestev",
            "model": match outlet.kind {
                OutletKind::Mixing { .. } => "Mixing outlet",
                OutletKind::Clean { .. } => "Clean-water outlet",
            }
        });
        let common = json!({
            "availability_topic": self.availability_topic,
            "device": device
        });
        let switch = merge(
            common.clone(),
            json!({
                "name": format!("{} start", outlet.name),
                "unique_id": format!("plestev_{}_{}_start", config.installation_id, outlet.id),
                "state_topic": format!("{root}/start/state"),
                "command_topic": format!("{root}/start/set"),
                "payload_on": "ON",
                "payload_off": "OFF",
                "state_on": "ON",
                "state_off": "OFF",
                "optimistic": false
            }),
        );
        self.publish_discovery_payload("switch", &format!("{object_id}_start"), switch)?;

        if let Some((_, max_temperature_c, _)) = outlet.temperature_limits() {
            let temp_number = merge(
                common.clone(),
                json!({
                    "name": format!("{} target temperature", outlet.name),
                    "unique_id": format!("plestev_{}_{}_target_temperature", config.installation_id, outlet.id),
                    "state_topic": format!("{root}/target_temperature/state"),
                    "command_topic": format!("{root}/target_temperature/set"),
                    "min": 25,
                    "max": max_temperature_c,
                    "step": 0.1,
                    "mode": "slider",
                    "unit_of_measurement": "°C",
                    "device_class": "temperature"
                }),
            );
            self.publish_discovery_payload(
                "number",
                &format!("{object_id}_target_temperature"),
                temp_number,
            )?;
        }

        let flow_number = merge(
            common.clone(),
            json!({
                "name": format!("{} target flow", outlet.name),
                "unique_id": format!("plestev_{}_{}_target_flow", config.installation_id, outlet.id),
                "state_topic": format!("{root}/target_flow/state"),
                "command_topic": format!("{root}/target_flow/set"),
                "min": 0.1,
                "max": outlet.max_flow_lpm,
                "step": 0.1,
                "mode": "slider",
                "unit_of_measurement": "L/min"
            }),
        );
        self.publish_discovery_payload("number", &format!("{object_id}_target_flow"), flow_number)?;

        let reset = merge(
            common.clone(),
            json!({
                "name": format!("{} reset fault", outlet.name),
                "unique_id": format!("plestev_{}_{}_reset", config.installation_id, outlet.id),
                "command_topic": format!("{root}/reset/set"),
                "payload_press": "RESET"
            }),
        );
        self.publish_discovery_payload("button", &format!("{object_id}_reset"), reset)?;

        let mut sensors = vec![(
            "flow_total",
            "Total measured flow",
            "flow_total",
            "L/min",
            None,
        )];
        match &outlet.kind {
            OutletKind::Mixing { .. } => sensors.extend([
                (
                    "temperature",
                    "Mixed temperature",
                    "temperature",
                    "°C",
                    Some("temperature"),
                ),
                ("flow_hot", "Hot branch flow", "flow_hot", "L/min", None),
                ("flow_cold", "Cold branch flow", "flow_cold", "L/min", None),
                ("valve_hot", "Hot valve command", "valve_hot", "‰", None),
                ("valve_cold", "Cold valve command", "valve_cold", "‰", None),
                (
                    "valve_hot_feedback",
                    "Hot valve feedback",
                    "valve_hot_feedback",
                    "%",
                    None,
                ),
                (
                    "valve_cold_feedback",
                    "Cold valve feedback",
                    "valve_cold_feedback",
                    "%",
                    None,
                ),
            ]),
            OutletKind::Clean { .. } => sensors.extend([
                ("valve", "Valve command", "valve", "‰", None),
                (
                    "valve_feedback",
                    "Valve feedback",
                    "valve_feedback",
                    "%",
                    None,
                ),
            ]),
        }
        sensors.extend([(
            "flow_shortfall",
            "Flow shortfall",
            "flow_shortfall",
            "L/min",
            None,
        )]);
        for (object, name, topic, unit, device_class) in sensors {
            let payload = self.sensor_discovery(
                object,
                &format!("{} {name}", outlet.name),
                &format!("{root}/{topic}"),
                unit,
                device_class,
                &device,
            );
            self.publish_discovery_payload("sensor", &format!("{object_id}_{object}"), payload)?;
        }
        for (object, name, topic) in [
            ("state", "Operating state", "state"),
            ("sensor_status", "Sensor status", "sensor_status"),
            ("fault", "Fault", "fault"),
            ("closure", "Flowmeter stopped status", "closure"),
        ] {
            let payload = self.sensor_discovery(
                object,
                &format!("{} {name}", outlet.name),
                &format!("{root}/{topic}"),
                "",
                None,
                &device,
            );
            self.publish_discovery_payload("sensor", &format!("{object_id}_{object}"), payload)?;
        }
        let fault_binary = merge(
            common,
            json!({
                "name": format!("{} fault latched", outlet.name),
                "unique_id": format!("plestev_{}_{}_fault_latched", config.installation_id, outlet.id),
                "state_topic": format!("{root}/fault_latched"),
                "payload_on": "ON",
                "payload_off": "OFF"
            }),
        );
        self.publish_discovery_payload(
            "binary_sensor",
            &format!("{object_id}_fault_latched"),
            fault_binary,
        )
    }

    fn publish_discovery_payload(&self, domain: &str, object: &str, payload: Value) -> Result<()> {
        let topic = format!(
            "homeassistant/{domain}/{}_{object}/config",
            self.base_topic.replace('/', "_")
        );
        self.publish(topic, payload.to_string(), QoS::AtLeastOnce, true)
    }

    fn sensor_discovery(
        &self,
        object: &str,
        name: &str,
        state_topic: &str,
        unit: &str,
        device_class: Option<&str>,
        device: &Value,
    ) -> Value {
        let mut payload = json!({
            "name": name,
            "unique_id": format!("plestev_{object}_{}", state_topic.replace('/', "_")),
            "state_topic": state_topic,
            "availability_topic": self.availability_topic,
            "device": device
        });
        if !unit.is_empty() {
            payload["unit_of_measurement"] = json!(unit);
        }
        if let Some(device_class) = device_class {
            payload["device_class"] = json!(device_class);
        }
        payload
    }

    fn publish(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        qos: QoS,
        retain: bool,
    ) -> Result<()> {
        let payload: Vec<u8> = payload.into();
        self.client
            .try_publish(topic, qos, retain, payload)
            .context("queue MQTT publish")
    }

    fn outlet_topic(&self, outlet_id: &str) -> String {
        format!("{}/{outlet_id}", self.base_topic)
    }
}

async fn run_event_loop(
    mut eventloop: EventLoop,
    sender: mpsc::Sender<Result<Event, ConnectionError>>,
) {
    loop {
        let event = eventloop.poll().await;
        let failed = event.is_err();
        if sender.send(event).await.is_err() {
            break;
        }
        if failed {
            time::sleep(Duration::from_secs(1)).await;
        }
    }
}

fn read_environment_secret(name: &Option<String>) -> Result<Option<String>> {
    name.as_ref()
        .map(|variable| {
            std::env::var(variable).with_context(|| {
                format!("MQTT credential environment variable {variable} is not set")
            })
        })
        .transpose()
}

fn merge(mut left: Value, right: Value) -> Value {
    if let (Some(left), Some(right)) = (left.as_object_mut(), right.as_object()) {
        left.extend(right.clone());
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MqttConfig, OutletConfig, SupplyConfig};

    fn config() -> ServiceConfig {
        ServiceConfig {
            installation_id: "house".to_owned(),
            mqtt: MqttConfig {
                host: "localhost".to_owned(),
                client_id: "plestev-test".to_owned(),
                ..MqttConfig::default()
            },
            supply: Some(SupplyConfig {
                hot_temperature_c: 60.0,
                cold_temperature_c: 12.0,
                pressure_kpa: 300.0,
            }),
            gateways: Vec::new(),
            valves: Vec::new(),
            flowmeters: Vec::new(),
            probes: Vec::new(),
            branches: Vec::new(),
            outlets: vec![OutletConfig {
                id: "shower".to_owned(),
                name: "Shower".to_owned(),
                default_flow_lpm: 7.0,
                max_flow_lpm: 8.0,
                max_run_seconds: 900,
                kind: OutletKind::Mixing {
                    default_temperature_c: 38.0,
                    max_temperature_c: 40.0,
                    trip_temperature_c: 42.0,
                    probe: "shower-probe".to_owned(),
                    hot: "hot-branch".to_owned(),
                    cold: "cold-branch".to_owned(),
                },
                flow_models: [
                    plestev_devices::curve::ValveFlowModel::Linear,
                    plestev_devices::curve::ValveFlowModel::Linear,
                ],
            }],
        }
    }

    fn message(topic: &str, payload: &str, retain: bool) -> Publish {
        let mut publish = Publish::new(
            topic.to_owned(),
            QoS::AtMostOnce,
            payload.as_bytes().to_vec(),
            None,
        );
        publish.retain = retain;
        publish
    }

    #[tokio::test]
    async fn ignores_retained_start_and_targets_but_always_honors_stop() {
        let mut config = config();
        config.mqtt.allow_retained_presence = true;
        let mut bridge = MqttBridge::new(&config).unwrap();
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/start/set", "ON", true))
                .unwrap(),
            None
        );
        assert_eq!(
            bridge
                .handle_publish(&message(
                    "plestev/house/shower/target_temperature/set",
                    "39",
                    true
                ))
                .unwrap(),
            None
        );
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/start/set", "OFF", true))
                .unwrap(),
            Some(MqttCommand::Stop(0))
        );
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/start/set", "ON", false))
                .unwrap(),
            Some(MqttCommand::Start(0))
        );
    }

    #[tokio::test]
    async fn clean_outlet_has_no_temperature_command_route() {
        let mut config = config();
        config.outlets[0].kind = OutletKind::Clean {
            branch: "garden-branch".to_owned(),
        };
        let mut bridge = MqttBridge::new(&config).unwrap();
        assert!(
            !bridge
                .routes
                .contains_key("plestev/house/shower/target_temperature/set")
        );
        assert_eq!(
            bridge
                .handle_publish(&message(
                    "plestev/house/shower/target_temperature/set",
                    "38",
                    false,
                ))
                .unwrap(),
            None
        );
        assert!(
            bridge
                .routes
                .contains_key("plestev/house/shower/target_flow/set")
        );
    }

    #[tokio::test]
    async fn retained_ha_presence_is_explicitly_configurable() {
        let mut config = config();
        let mut bridge = MqttBridge::new(&config).unwrap();
        bridge.connected = true;
        bridge
            .handle_publish(&message("homeassistant/status", "online", true))
            .unwrap();
        assert!(!bridge.is_ha_online());
        config.mqtt.allow_retained_presence = true;
        let mut bridge = MqttBridge::new(&config).unwrap();
        bridge.connected = true;
        bridge
            .handle_publish(&message("homeassistant/status", "online", true))
            .unwrap();
        assert!(bridge.is_ha_online());
        bridge
            .handle_publish(&message("homeassistant/status", "offline", true))
            .unwrap();
        assert!(!bridge.is_ha_online());
    }

    #[tokio::test]
    async fn fresh_command_proves_ha_online_until_it_reports_offline() {
        let mut bridge = MqttBridge::new(&config()).unwrap();
        bridge.connected = true;
        bridge
            .handle_publish(&message("plestev/house/shower/start/set", "OFF", true))
            .unwrap();
        assert!(!bridge.is_ha_online());
        bridge
            .handle_publish(&message("plestev/house/shower/target_flow/set", "5", false))
            .unwrap();
        assert!(bridge.is_ha_online());
        bridge
            .handle_publish(&message("homeassistant/status", "offline", false))
            .unwrap();
        assert!(!bridge.is_ha_online());
    }

    #[tokio::test]
    async fn invalid_commands_are_reported() {
        let config = config();
        let mut bridge = MqttBridge::new(&config).unwrap();
        assert!(
            bridge
                .handle_publish(&message(
                    "plestev/house/shower/target_flow/set",
                    "not-a-number",
                    false
                ))
                .is_err()
        );
    }
}
