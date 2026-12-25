use std::{path::Path, time::Duration};

use crate::{
    config::{OutletKind, ServiceConfig},
    controller::{OutletController, SupplyReading, ValveDemand},
    modbus::{Bus, ModbusAdapter},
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
    let OutletKind::Mixing { probe, .. } = &config.outlets[0].kind else {
        unreachable!()
    };
    let probe = config.probes.iter().find(|item| item.id == *probe).unwrap();
    let modeled_probe = (probe.gateway.as_str(), probe.unit.get());
    let mut adapter = ModbusAdapter::connect_simulated(&config).await.unwrap();
    let mut reading = adapter.read_all().await[0].reading.unwrap();
    let now = Instant::now().into_std();
    let mut controller = OutletController::new(config.outlets[0].clone(), now, None);
    controller.start(now, true, supply, reading).unwrap();

    // The probe lags the mix by about 11 s, as on the bench.
    let mut hottest_c = f64::MIN;
    let mut max_hot_measured_liters = 0.0f64;
    let mut max_hot_command = 0;
    let mut max_hot_flow_lpm = 0.0f64;
    let mut max_modeled_water_c = f64::MIN;
    for _ in 0..1800 {
        crate::advance_test_time(Duration::from_millis(50)).await;
        reading = adapter.read_all().await[0].reading.unwrap();
        hottest_c = hottest_c.max(reading.mixed_temperature_c.unwrap());
        max_hot_measured_liters = max_hot_measured_liters.max(reading.hot_measured_liters.unwrap());
        max_hot_flow_lpm = max_hot_flow_lpm.max(reading.hot_flow_lpm);
        max_modeled_water_c = max_modeled_water_c.max(
            simulator
                .modeled_water_at_probe_c(modeled_probe.0, modeled_probe.1)
                .unwrap(),
        );
        let now = Instant::now().into_std();
        controller.step(now, Some(supply), Some(reading));
        max_hot_command = max_hot_command.max(controller.demand().hot_per_mille);
        adapter.write_valves(0, controller.demand()).await.unwrap();
    }

    assert!(hottest_c <= 38.5, "overshot to {hottest_c} °C");
    assert!(
        max_hot_measured_liters > 0.0,
        "hot meter did not count flow; max demand {max_hot_command}, flow {max_hot_flow_lpm}, water {max_modeled_water_c}"
    );
    assert_eq!(
        controller.state_name(),
        "regulating",
        "{:?}; latest reading {reading:?}",
        controller.state(),
    );
    assert!(
        (reading.mixed_temperature_c.unwrap() - 38.0).abs() <= 0.5,
        "{reading:?}"
    );
    assert!((reading.total_flow_lpm() - 7.0).abs() <= 0.5, "{reading:?}");
}

#[tokio::test]
async fn meterless_mixing_experiment_exposes_probe_lag_after_cold_loss() {
    const STEP: Duration = Duration::from_millis(50);

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let mut config = ServiceConfig::load(&path).unwrap();
    let simulator = Simulator::start(config.simulated_installation().unwrap())
        .await
        .unwrap();
    config
        .use_simulated_endpoints(simulator.addresses())
        .unwrap();
    let outlet = &config.outlets[0];
    let OutletKind::Mixing { probe, .. } = &outlet.kind else {
        panic!("expected a mixing outlet");
    };
    let probe = config.probes.iter().find(|item| &item.id == probe).unwrap();
    let unit = probe.unit.get();
    let mut probe_bus = Bus::new(
        simulator.address(&probe.gateway).unwrap(),
        Duration::from_millis(400),
    );
    let mut adapter = ModbusAdapter::connect_simulated(&config).await.unwrap();
    let supply = config.supply.unwrap();
    let (target_c, _, trip_c) = outlet.temperature_limits().unwrap();
    let hot_fraction = (target_c - supply.cold_temperature_c)
        / (supply.hot_temperature_c - supply.cold_temperature_c);
    let pressure_scale = (supply.pressure_kpa / 300.0).clamp(0.0, 1.0).sqrt();
    let demand_for_probe = |probe_c: f64| {
        let trim = ((target_c - probe_c) * 0.005).clamp(-0.01, 0.01);
        let hot_fraction = (hot_fraction + trim).clamp(0.02, 0.98);
        let nominal_flow = outlet.default_flow_lpm / pressure_scale;
        ValveDemand {
            hot_per_mille: outlet.flow_models[0]
                .target_per_mille(nominal_flow * hot_fraction, true),
            cold_per_mille: outlet.flow_models[1]
                .target_per_mille(nominal_flow * (1.0 - hot_fraction), true),
            ..ValveDemand::default()
        }
    };

    let mut probe_c = probe_bus.read_probe_temperature(unit).await.unwrap();
    for _ in 0..1200 {
        assert!(probe_c < trip_c, "unexpected nominal trip: {probe_c} °C");
        adapter
            .write_valves(0, demand_for_probe(probe_c))
            .await
            .unwrap();
        crate::advance_test_time(STEP).await;
        probe_c = probe_bus.read_probe_temperature(unit).await.unwrap();
    }
    let water_c = simulator
        .modeled_water_at_probe_c(&probe.gateway, unit)
        .unwrap();
    assert!((probe_c - target_c).abs() <= 1.0, "probe: {probe_c} °C");
    assert!((water_c - target_c).abs() <= 1.0, "water: {water_c} °C");

    // The probe-only algorithm is blind to the cold branch closing. Observe model
    // truth separately; only the Modbus probe reading feeds the experiment's demand.
    let mut water_trip = None;
    let mut probe_trip = None;
    let mut max_water_c = water_c;
    for tick in 1..=600 {
        adapter
            .write_valves(
                0,
                ValveDemand {
                    cold_per_mille: 0,
                    ..demand_for_probe(probe_c)
                },
            )
            .await
            .unwrap();
        crate::advance_test_time(STEP).await;
        probe_c = probe_bus.read_probe_temperature(unit).await.unwrap();
        let water_c = simulator
            .modeled_water_at_probe_c(&probe.gateway, unit)
            .unwrap();
        max_water_c = max_water_c.max(water_c);
        if water_c >= trip_c {
            water_trip.get_or_insert(STEP * tick);
        }
        if probe_c >= trip_c {
            probe_trip = Some(STEP * tick);
            adapter
                .write_valves(0, ValveDemand::default())
                .await
                .unwrap();
            break;
        }
    }
    let water_trip = water_trip.expect("model water crosses the trip threshold");
    let probe_trip = probe_trip.expect("lagging probe eventually crosses the trip threshold");
    assert!(
        probe_trip >= water_trip + Duration::from_secs(2),
        "water crossed at {water_trip:?}; probe crossed at {probe_trip:?}"
    );
    println!(
        "At the {trip_c} °C threshold: water crossed at {water_trip:?}, \
             probe at {probe_trip:?}; peak modeled water before the close command: {max_water_c:.1} °C"
    );
}
