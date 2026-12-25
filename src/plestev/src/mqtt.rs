use std::{collections::HashMap, str, time::Duration};

use anyhow::{Context, Result, bail};
use plestev_devices::a20;
use rumqttc::{
    Transport,
    v5::{
        AsyncClient, ConnectionError, Event, EventLoop, Incoming, MqttOptions,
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

impl MqttCommand {
    /// The index of the outlet the command addresses.
    pub fn outlet(&self) -> usize {
        match *self {
            Self::Start(index)
            | Self::Stop(index)
            | Self::SetTemperature(index, _)
            | Self::SetFlow(index, _)
            | Self::Reset(index) => index,
        }
    }

    fn setpoint_key(&self) -> Option<(usize, Setpoint)> {
        match *self {
            Self::SetTemperature(index, _) => Some((index, Setpoint::Temperature)),
            Self::SetFlow(index, _) => Some((index, Setpoint::Flow)),
            Self::Start(_) | Self::Stop(_) | Self::Reset(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Setpoint {
    Temperature,
    Flow,
}

pub fn coalesce_setpoints(
    commands: Vec<MqttCommand>,
) -> (Vec<MqttCommand>, Vec<(MqttCommand, MqttCommand)>) {
    let latest = commands
        .iter()
        .enumerate()
        .filter_map(|(index, command)| command.setpoint_key().map(|key| (key, index)))
        .collect::<HashMap<_, _>>();
    let replacements = latest
        .iter()
        .map(|(&key, &index)| (key, commands[index].clone()))
        .collect::<HashMap<_, _>>();
    let mut kept = Vec::with_capacity(commands.len());
    let mut superseded = Vec::new();
    for (index, command) in commands.into_iter().enumerate() {
        match command.setpoint_key() {
            Some(key) if latest[&key] != index => {
                superseded.push((command, replacements[&key].clone()));
            }
            _ => kept.push(command),
        }
    }
    (kept, superseded)
}

#[derive(Clone, Copy)]
enum Route {
    Run(usize),
    Temperature(usize),
    Flow(usize),
    Reset(usize),
}

pub struct MqttBridge {
    client: AsyncClient,
    events: mpsc::Receiver<ReceivedEvent>,
    subscriptions: Vec<String>,
    routes: HashMap<String, Route>,
    base_topic: String,
    availability_topic: String,
    ha_status_topic: String,
    allow_retained_presence: bool,
    connected: bool,
    ha_online: bool,
}

pub struct ReceivedEvent {
    pub received_at: time::Instant,
    pub event: Result<Event, ConnectionError>,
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
            (format!("{root}/run/set"), Route::Run(index)),
            (format!("{root}/target_flow/set"), Route::Flow(index)),
            (format!("{root}/reset_fault/set"), Route::Reset(index)),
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

    pub async fn recv_batch(&mut self) -> Option<Vec<ReceivedEvent>> {
        let mut batch = vec![self.events.recv().await?];
        while let Ok(event) = self.events.try_recv() {
            batch.push(event);
        }
        Some(batch)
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
        self.clear_legacy_state(config)?;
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
            Route::Run(index) => match payload {
                "ON" if !publish.retain => Ok(Some(MqttCommand::Start(index))),
                "ON" => Ok(None),
                "OFF" => Ok(Some(MqttCommand::Stop(index))),
                _ => bail!("run command must be ON or OFF"),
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

    pub fn publish_control_state(&self, controller: &OutletController) -> Result<()> {
        let root = self.outlet_topic(&controller.config().id);
        let (run, fault, latched) = match controller.state() {
            OutletState::Off => ("OFF", "none", "OFF"),
            OutletState::Faulted { reason, .. } => ("OFF", reason.as_str(), "ON"),
            _ => ("ON", "none", "OFF"),
        };
        for (topic, payload) in [
            ("run/state", run),
            ("state", home_assistant_state(controller.state())),
            ("fault", fault),
            ("fault_latched", latched),
        ] {
            self.publish(format!("{root}/{topic}"), payload, QoS::AtLeastOnce, true)?;
        }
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
        )
    }

    pub fn publish_state(
        &self,
        controllers: &[OutletController],
        readings: Option<&[Result<OutletSample, ReadError>]>,
    ) -> Result<()> {
        for (index, controller) in controllers.iter().enumerate() {
            self.publish_control_state(controller)?;
            let root = self.outlet_topic(&controller.config().id);
            let sample = readings.and_then(|values| values.get(index));
            let sample_value = sample.and_then(|sample| sample.as_ref().ok());
            let reading = sample_value.map(|sample| &sample.reading);
            let valve_feedback = sample_value.map(|sample| sample.valves);
            let mut telemetry = vec![("actual_flow", reading.map(|value| value.total_flow_lpm()))];
            if controller.config().temperature_limits().is_some() {
                telemetry.extend([
                    (
                        "actual_temperature",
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
                            Some(ValveFeedback::Clean { valve, .. }) => {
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
                format!("{root}/sensor_status"),
                match sample {
                    Some(Err(_)) => "unavailable",
                    Some(Ok(_)) => "available",
                    None => "unknown",
                },
                QoS::AtLeastOnce,
                true,
            )?;
            let closure = if controller.flowmeter_reports_stopped() {
                "meter reports stopped"
            } else {
                match controller.state() {
                    OutletState::Off => "unverified",
                    OutletState::Faulted { .. } => "unconfirmed",
                    _ => "open",
                }
            };
            self.publish(format!("{root}/closure"), closure, QoS::AtLeastOnce, true)?;
            let demand = controller.demand();
            if controller.config().temperature_limits().is_some() {
                self.publish(
                    format!("{root}/valve_hot"),
                    per_mille_as_percent(demand.hot_per_mille),
                    QoS::AtLeastOnce,
                    true,
                )?;
                self.publish(
                    format!("{root}/valve_cold"),
                    per_mille_as_percent(demand.cold_per_mille),
                    QoS::AtLeastOnce,
                    true,
                )?;
            } else {
                self.publish(
                    format!("{root}/valve"),
                    per_mille_as_percent(demand.clean_per_mille),
                    QoS::AtLeastOnce,
                    true,
                )?;
            }
        }
        Ok(())
    }

    fn clear_legacy_state(&self, config: &ServiceConfig) -> Result<()> {
        for outlet in &config.outlets {
            let root = self.outlet_topic(&outlet.id);
            for suffix in ["start/state", "flow_total"] {
                self.publish(
                    format!("{root}/{suffix}"),
                    Vec::<u8>::new(),
                    QoS::AtLeastOnce,
                    true,
                )?;
            }
            if outlet.temperature_limits().is_some() {
                self.publish(
                    format!("{root}/temperature"),
                    Vec::new(),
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
                "name": "Run",
                "unique_id": format!("plestev_{}_{}_start", config.installation_id, outlet.id),
                "state_topic": format!("{root}/run/state"),
                "command_topic": format!("{root}/run/set"),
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
                    "name": "Target temperature",
                    "unique_id": format!("plestev_{}_{}_target_temperature", config.installation_id, outlet.id),
                    "state_topic": format!("{root}/target_temperature/state"),
                    "command_topic": format!("{root}/target_temperature/set"),
                    "min": 25,
                    "max": max_temperature_c,
                    "step": 0.5,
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
                "name": "Target flow",
                "unique_id": format!("plestev_{}_{}_target_flow", config.installation_id, outlet.id),
                "state_topic": format!("{root}/target_flow/state"),
                "command_topic": format!("{root}/target_flow/set"),
                "min": outlet.min_flow_lpm,
                "max": outlet.max_flow_lpm,
                "step": 0.5,
                "mode": "slider",
                "unit_of_measurement": "L/min"
            }),
        );
        self.publish_discovery_payload("number", &format!("{object_id}_target_flow"), flow_number)?;

        let reset = merge(
            common.clone(),
            json!({
                "name": "Reset fault",
                "unique_id": format!("plestev_{}_{}_reset", config.installation_id, outlet.id),
                "entity_category": "config",
                "command_topic": format!("{root}/reset_fault/set"),
                "payload_press": "RESET"
            }),
        );
        self.publish_discovery_payload("button", &format!("{object_id}_reset"), reset)?;

        // Home Assistant sorts each entity group by name; the names keep related entities
        // together and leave only the main readings outside the diagnostic group.
        let mut sensors = vec![
            Sensor::main_with_topic("flow_total", "actual_flow", "Actual flow", "L/min"),
            Sensor::main("state", "Controller state", ""),
            Sensor::main("fault", "Fault reason", ""),
            Sensor::diagnostic("flow_shortfall", "Flow shortfall", "L/min"),
            Sensor::diagnostic("sensor_status", "Sensor status", ""),
            Sensor::diagnostic("closure", "Stop verification", ""),
        ];
        match &outlet.kind {
            OutletKind::Mixing { .. } => sensors.extend([
                Sensor {
                    device_class: Some("temperature"),
                    ..Sensor::main_with_topic(
                        "temperature",
                        "actual_temperature",
                        "Mixed-water temperature",
                        "°C",
                    )
                },
                Sensor::diagnostic("flow_hot", "Hot flow", "L/min"),
                Sensor::diagnostic("flow_cold", "Cold flow", "L/min"),
                Sensor::diagnostic("valve_hot", "Hot valve target", "%"),
                Sensor::diagnostic("valve_cold", "Cold valve target", "%"),
                Sensor::diagnostic("valve_hot_feedback", "Hot valve position", "%"),
                Sensor::diagnostic("valve_cold_feedback", "Cold valve position", "%"),
            ]),
            OutletKind::Clean { .. } => sensors.extend([
                Sensor::diagnostic("valve", "Valve target", "%"),
                Sensor::diagnostic("valve_feedback", "Valve position", "%"),
            ]),
        }
        for sensor in sensors {
            let state_topic = format!("{root}/{}", sensor.state_topic);
            let unique_id = sensor_unique_id(&sensor, &root);
            let payload = self.sensor_discovery(&sensor, &state_topic, &unique_id, &device);
            self.publish_discovery_payload(
                "sensor",
                &format!("{object_id}_{}", sensor.object),
                payload,
            )?;
        }
        let fault_binary = merge(
            common,
            json!({
                "name": "Fault latched",
                "unique_id": format!("plestev_{}_{}_fault_latched", config.installation_id, outlet.id),
                "entity_category": "diagnostic",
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
        sensor: &Sensor,
        state_topic: &str,
        unique_id: &str,
        device: &Value,
    ) -> Value {
        let mut payload = json!({
            "name": sensor.name,
            "unique_id": unique_id,
            "state_topic": state_topic,
            "availability_topic": self.availability_topic,
            "device": device
        });
        if !sensor.unit.is_empty() {
            payload["unit_of_measurement"] = json!(sensor.unit);
        }
        if let Some(device_class) = sensor.device_class {
            payload["device_class"] = json!(device_class);
        }
        if sensor.diagnostic {
            payload["entity_category"] = json!("diagnostic");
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

struct Sensor {
    object: &'static str,
    state_topic: &'static str,
    name: &'static str,
    unit: &'static str,
    device_class: Option<&'static str>,
    diagnostic: bool,
}

impl Sensor {
    fn main(object: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            object,
            state_topic: object,
            name,
            unit,
            device_class: None,
            diagnostic: false,
        }
    }

    fn main_with_topic(
        object: &'static str,
        state_topic: &'static str,
        name: &'static str,
        unit: &'static str,
    ) -> Self {
        Self {
            state_topic,
            ..Self::main(object, name, unit)
        }
    }

    fn diagnostic(object: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            diagnostic: true,
            ..Self::main(object, name, unit)
        }
    }
}

fn per_mille_as_percent(per_mille: u16) -> String {
    format!("{:.1}", f64::from(per_mille) / 10.0)
}

fn sensor_unique_id(sensor: &Sensor, outlet_topic: &str) -> String {
    format!(
        "plestev_{}_{}_{}",
        sensor.object,
        outlet_topic.replace('/', "_"),
        sensor.object
    )
}

fn home_assistant_state(state: &OutletState) -> &'static str {
    match state {
        OutletState::Off => "idle",
        OutletState::ProvingColdFlow => "starting",
        OutletState::Regulating => "running",
        OutletState::Stopping => "stopping",
        OutletState::Faulted { .. } => "fault",
    }
}

async fn run_event_loop(mut eventloop: EventLoop, sender: mpsc::Sender<ReceivedEvent>) {
    loop {
        let event = eventloop.poll().await;
        let received_at = time::Instant::now();
        let failed = event.is_err();
        // Outgoing packets and acks are not acted on; forwarding them lets a slow control
        // cycle fill this channel, which stalls the event loop and the publish queue.
        if !matches!(
            event,
            Err(_) | Ok(Event::Incoming(Incoming::ConnAck(_) | Incoming::Publish(_)))
        ) {
            continue;
        }
        if sender
            .send(ReceivedEvent { received_at, event })
            .await
            .is_err()
        {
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
                min_flow_lpm: 1.0,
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
    async fn ignores_retained_run_and_targets_but_always_honors_stop() {
        let mut config = config();
        config.mqtt.allow_retained_presence = true;
        let mut bridge = MqttBridge::new(&config).unwrap();
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/run/set", "ON", true))
                .unwrap(),
            None
        );
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/start/set", "ON", false))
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
                .handle_publish(&message("plestev/house/shower/run/set", "OFF", true))
                .unwrap(),
            Some(MqttCommand::Stop(0))
        );
        assert_eq!(
            bridge
                .handle_publish(&message("plestev/house/shower/run/set", "ON", false))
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
        assert!(
            bridge
                .routes
                .contains_key("plestev/house/shower/reset_fault/set")
        );
        assert!(!bridge.routes.contains_key("plestev/house/shower/reset/set"));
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
            .handle_publish(&message("plestev/house/shower/run/set", "OFF", true))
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

    #[test]
    fn coalesces_only_older_setpoints_and_preserves_command_order() {
        let commands = [
            MqttCommand::SetFlow(0, 5.0),
            MqttCommand::Start(0),
            MqttCommand::SetTemperature(0, 37.0),
            MqttCommand::SetFlow(0, 4.0),
            MqttCommand::Stop(0),
            MqttCommand::SetTemperature(0, 36.0),
            MqttCommand::SetFlow(1, 3.0),
            MqttCommand::SetFlow(0, 3.0),
        ]
        .into_iter()
        .collect();

        let (kept, superseded) = coalesce_setpoints(commands);

        assert_eq!(
            kept.into_iter().collect::<Vec<_>>(),
            [
                MqttCommand::Start(0),
                MqttCommand::Stop(0),
                MqttCommand::SetTemperature(0, 36.0),
                MqttCommand::SetFlow(1, 3.0),
                MqttCommand::SetFlow(0, 3.0),
            ]
        );
        assert_eq!(
            superseded.into_iter().collect::<Vec<_>>(),
            [
                (MqttCommand::SetFlow(0, 5.0), MqttCommand::SetFlow(0, 3.0)),
                (
                    MqttCommand::SetTemperature(0, 37.0),
                    MqttCommand::SetTemperature(0, 36.0)
                ),
                (MqttCommand::SetFlow(0, 4.0), MqttCommand::SetFlow(0, 3.0)),
            ]
        );
    }

    #[test]
    fn publishes_simple_controller_states_for_home_assistant() {
        let states = [
            (OutletState::Off, "idle"),
            (OutletState::ProvingColdFlow, "starting"),
            (OutletState::Regulating, "running"),
            (OutletState::Stopping, "stopping"),
            (
                OutletState::Faulted {
                    reason: "fault".to_owned(),
                    flowmeter_reports_stopped: false,
                },
                "fault",
            ),
        ];
        for (state, expected) in states {
            assert_eq!(home_assistant_state(&state), expected);
        }
    }

    #[test]
    fn keeps_existing_discovery_ids_when_a_sensor_topic_is_renamed() {
        let sensor = Sensor::main_with_topic("flow_total", "actual_flow", "Actual flow", "L/min");
        assert_eq!(
            sensor_unique_id(&sensor, "plestev/mac-dev/shower"),
            "plestev_flow_total_plestev_mac-dev_shower_flow_total"
        );
    }
}
