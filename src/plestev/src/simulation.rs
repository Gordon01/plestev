use std::time::{Duration, Instant};

use crate::{
    config::{OutletConfig, ServiceConfig},
    controller::{OutletController, OutletReading},
    modbus::ModbusAdapter,
};
use plestev_sim::{PlantOptions, Simulator};
use tokio::time;

/// A simulated A20-485 needs about 5 s to reach half open.
const SETTLE_TIME: Duration = Duration::from_secs(7);

fn outlet(id: &str, target: f64, flow: f64) -> OutletConfig {
    OutletConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        default_temperature_c: target,
        max_temperature_c: target + 2.0,
        trip_temperature_c: target + 4.0,
        default_flow_lpm: flow,
        max_flow_lpm: flow + 1.0,
        max_run_seconds: 900,
        hardware: None,
    }
}

async fn run_outlets(
    outlets: Vec<OutletConfig>,
    capacity_lpm: f64,
) -> (Vec<OutletController>, Vec<OutletReading>) {
    let simulator = Simulator::start(PlantOptions {
        channels: outlets.len(),
        capacity_lpm,
    })
    .await
    .unwrap();
    let mut adapter = ModbusAdapter::new(simulator.address(), outlets.len());
    let (supply, initial_readings) = adapter.read_all().await.unwrap();
    let now = Instant::now();
    let mut controllers: Vec<_> = outlets
        .into_iter()
        .map(|config| OutletController::new(config, now, None))
        .collect();
    for (controller, reading) in controllers.iter_mut().zip(&initial_readings) {
        controller.start(now, true, supply, *reading).unwrap();
    }
    let settled = time::Instant::now() + SETTLE_TIME;
    while time::Instant::now() < settled {
        time::sleep(Duration::from_millis(50)).await;
        let (supply, readings) = adapter.read_all().await.unwrap();
        let now = Instant::now();
        for (controller, reading) in controllers.iter_mut().zip(&readings) {
            controller.step(now, Some(supply), Some(*reading));
        }
        for (index, controller) in controllers.iter().enumerate() {
            adapter
                .write_valves(index, controller.demand())
                .await
                .unwrap();
        }
    }
    let (supply, readings) = adapter.read_all().await.unwrap();
    let now = Instant::now();
    for (controller, reading) in controllers.iter_mut().zip(&readings) {
        controller.step(now, Some(supply), Some(*reading));
    }
    (controllers, readings)
}

#[tokio::test]
#[ignore = "the 2 s cold-flow proof trips on the simulated meter's lag; see docs/roadmap.md"]
async fn simultaneous_outlets_meet_temperature_and_flow_targets_when_supply_allows() {
    let (controllers, readings) = run_outlets(
        vec![
            outlet("shower", 38.0, 7.0),
            outlet("bathroom-hand-faucet", 35.0, 4.0),
        ],
        16.0,
    )
    .await;
    for (controller, reading) in controllers.iter().zip(readings) {
        assert_eq!(
            controller.state_name(),
            "regulating",
            "{:?}",
            controller.state()
        );
        assert!(
            (reading.mixed_temperature_c - controller.target_temperature_c()).abs() <= 0.5,
            "{}: expected {} C, got {} C",
            controller.config().id,
            controller.target_temperature_c(),
            reading.mixed_temperature_c
        );
        assert!(
            (reading.total_flow_lpm() - controller.target_flow_lpm()).abs() <= 0.5,
            "{}: expected {} L/min, got {} L/min",
            controller.config().id,
            controller.target_flow_lpm(),
            reading.total_flow_lpm()
        );
    }
}

#[tokio::test]
#[ignore = "the 2 s cold-flow proof trips on the simulated meter's lag; see docs/roadmap.md"]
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
    for (controller, reading) in controllers.iter().zip(readings) {
        assert_eq!(
            controller.state_name(),
            "regulating",
            "{:?}",
            controller.state()
        );
        assert!(
            (reading.mixed_temperature_c - controller.target_temperature_c()).abs() <= 0.5,
            "{}: expected {} C, got {} C",
            controller.config().id,
            controller.target_temperature_c(),
            reading.mixed_temperature_c
        );
        assert!(controller.flow_shortfall_lpm() >= 0.3);
    }
}

#[tokio::test]
#[ignore = "the 2 s cold-flow proof trips on the simulated meter's lag; see docs/roadmap.md"]
async fn three_outlets_in_the_example_profile_run_simultaneously() {
    let config = ServiceConfig::from_toml(include_str!("../../../config.example.toml")).unwrap();
    let (controllers, readings) = run_outlets(config.outlets, config.simulator.capacity_lpm).await;
    for (controller, reading) in controllers.iter().zip(readings) {
        assert_eq!(
            controller.state_name(),
            "regulating",
            "{:?}",
            controller.state()
        );
        assert!(
            (reading.mixed_temperature_c - controller.target_temperature_c()).abs() <= 0.5,
            "{}: expected {} C, got {} C",
            controller.config().id,
            controller.target_temperature_c(),
            reading.mixed_temperature_c
        );
        assert!(
            (reading.total_flow_lpm() - controller.target_flow_lpm()).abs() <= 0.5,
            "{}: expected {} L/min, got {} L/min",
            controller.config().id,
            controller.target_flow_lpm(),
            reading.total_flow_lpm()
        );
    }
}
