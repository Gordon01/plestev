use std::{path::Path, time::Duration};

use crate::{
    config::ServiceConfig,
    controller::{OutletController, SupplyReading},
    modbus::ModbusAdapter,
};
use plestev_sim::Simulator;
use tokio::time::Instant;

#[tokio::test]
async fn configured_shower_reaches_its_temperature_and_flow_targets() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let mut config = ServiceConfig::load(&path).unwrap();
    let simulator = Simulator::start(config.simulated_installation().unwrap())
        .await
        .unwrap();
    config
        .use_simulated_endpoints(simulator.addresses())
        .unwrap();
    let supply_config = config.supply.unwrap();
    let supply = SupplyReading {
        hot_temperature_c: supply_config.hot_temperature_c,
        cold_temperature_c: supply_config.cold_temperature_c,
        hot_pressure_kpa: supply_config.pressure_kpa,
        cold_pressure_kpa: supply_config.pressure_kpa,
    };
    let mut adapter = ModbusAdapter::connect(&config).await.unwrap();
    let mut readings = adapter.read_all().await.unwrap();
    let now = Instant::now().into_std();
    let mut controller = OutletController::new(config.outlets[0].clone(), now, None);
    controller.start(now, true, supply, readings[0]).unwrap();

    // The probe lags the mix by about 11 s, as on the bench.
    let mut hottest_c = f64::MIN;
    for _ in 0..1800 {
        crate::advance_test_time(Duration::from_millis(50)).await;
        readings = adapter.read_all().await.unwrap();
        hottest_c = hottest_c.max(readings[0].mixed_temperature_c.unwrap());
        let now = Instant::now().into_std();
        controller.step(now, Some(supply), Some(readings[0]));
        adapter.write_valves(0, controller.demand()).await.unwrap();
    }

    assert!(hottest_c <= 38.5, "overshot to {hottest_c} °C");
    assert_eq!(
        controller.state_name(),
        "regulating",
        "{:?}",
        controller.state()
    );
    assert!(
        (readings[0].mixed_temperature_c.unwrap() - 38.0).abs() <= 0.5,
        "{:?}",
        readings[0]
    );
    assert!(
        (readings[0].total_flow_lpm() - 7.0).abs() <= 0.5,
        "{:?}",
        readings[0]
    );
}
