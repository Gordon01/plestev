use std::{path::Path, time::Duration};

use crate::{
    config::{OutletConfig, OutletKind, ProbeKind, ServiceConfig, SimulationValve},
    controller::{OutletController, OutletReading},
    modbus::ModbusAdapter,
};
use plestev_sim::{ChannelModel, PlantOptions, Simulator};
use tokio::time::Instant;

/// Allow valve travel and the simulated K24's measured instantaneous-flow lag to settle.
const SETTLE_TIME: Duration = Duration::from_secs(30);

fn outlet(id: &str, target: f64, flow: f64) -> OutletConfig {
    OutletConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        default_flow_lpm: flow,
        max_flow_lpm: flow + 1.0,
        max_run_seconds: 900,
        kind: OutletKind::Mixing {
            default_temperature_c: target,
            max_temperature_c: target + 2.0,
            trip_temperature_c: target + 4.0,
            probe: ProbeKind::Simulated,
            hot: SimulationValve::Linear,
            cold: SimulationValve::Linear,
        },
        simulation_flow_models: [
            plestev_devices::curve::ValveFlowModel::Linear,
            plestev_devices::curve::ValveFlowModel::Linear,
        ],
    }
}

async fn run_outlets(
    outlets: Vec<OutletConfig>,
    capacity_lpm: f64,
) -> (Vec<OutletController>, Vec<OutletReading>) {
    let channel_models = outlets
        .iter()
        .map(|outlet| match &outlet.kind {
            OutletKind::Mixing { .. } => ChannelModel {
                mixing: true,
                hot: outlet.simulation_flow_models[0].clone(),
                cold: outlet.simulation_flow_models[1].clone(),
            },
            OutletKind::Clean { .. } => ChannelModel {
                mixing: false,
                hot: outlet.simulation_flow_models[0].clone(),
                cold: outlet.simulation_flow_models[1].clone(),
            },
        })
        .collect();
    let simulator = Simulator::start(PlantOptions {
        channels: outlets.len(),
        capacity_lpm,
        channel_models,
    })
    .await
    .unwrap();
    let mut adapter = ModbusAdapter::for_outlets(simulator.address(), &outlets);
    let (supply, initial_readings) = adapter.read_all().await.unwrap();
    let now = Instant::now().into_std();
    let mut controllers: Vec<_> = outlets
        .into_iter()
        .map(|config| OutletController::new(config, now, None))
        .collect();
    for (controller, reading) in controllers.iter_mut().zip(&initial_readings) {
        controller
            .start(now, true, supply.unwrap_or_default(), *reading)
            .unwrap();
    }
    let settled = Instant::now() + SETTLE_TIME;
    while Instant::now() < settled {
        crate::advance_test_time(Duration::from_millis(50)).await;
        let (supply, readings) = adapter.read_all().await.unwrap();
        let now = Instant::now().into_std();
        for (controller, reading) in controllers.iter_mut().zip(&readings) {
            controller.step(now, supply, Some(*reading));
        }
        for (index, controller) in controllers.iter().enumerate() {
            adapter
                .write_valves(index, controller.demand())
                .await
                .unwrap();
        }
    }
    let (supply, readings) = adapter.read_all().await.unwrap();
    let now = Instant::now().into_std();
    for (controller, reading) in controllers.iter_mut().zip(&readings) {
        controller.step(now, supply, Some(*reading));
    }
    (controllers, readings)
}

#[tokio::test]
async fn simultaneous_outlets_meet_temperature_and_flow_targets_when_supply_allows() {
    let (controllers, readings) = run_outlets(
        vec![
            outlet("shower", 38.0, 7.0),
            outlet("bathroom-hand-faucet", 35.0, 4.0),
        ],
        16.0,
    )
    .await;
    assert_targets(&controllers, &readings);
}

#[tokio::test]
async fn constrained_shared_capacity_keeps_temperature_and_reports_each_shortfall() {
    let (controllers, readings) = run_outlets(
        vec![
            outlet("shower", 38.0, 7.0),
            outlet("bathroom-hand-faucet", 35.0, 4.0),
        ],
        8.0,
    )
    .await;
    assert!(
        readings
            .iter()
            .map(|reading| reading.total_flow_lpm())
            .sum::<f64>()
            <= 8.1
    );
    for (controller, reading) in controllers.iter().zip(&readings) {
        assert_temperature(controller, reading);
        assert!(controller.flow_shortfall_lpm() >= 0.3);
    }
}

#[tokio::test]
async fn three_outlets_in_the_installed_profile_run_simultaneously() {
    let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&config_path).unwrap();
    let (controllers, readings) = run_outlets(config.outlets, config.simulator.capacity_lpm).await;
    assert_targets(&controllers, &readings);
}

fn assert_targets(controllers: &[OutletController], readings: &[OutletReading]) {
    assert_eq!(controllers.len(), readings.len());
    for (controller, reading) in controllers.iter().zip(readings) {
        assert_temperature(controller, reading);
        assert!(
            (reading.total_flow_lpm() - controller.target_flow_lpm()).abs() <= 0.5,
            "{}: expected {} L/min, got {} L/min",
            controller.config().id,
            controller.target_flow_lpm(),
            reading.total_flow_lpm()
        );
    }
}

fn assert_temperature(controller: &OutletController, reading: &OutletReading) {
    assert_eq!(
        controller.state_name(),
        "regulating",
        "{:?}",
        controller.state()
    );
    let target = controller.target_temperature_c().unwrap();
    assert!(
        (reading.mixed_temperature_c.unwrap() - target).abs() <= 0.5,
        "{}: expected {target} C; reading {reading:?}, demand {:?}",
        controller.config().id,
        controller.demand()
    );
}
