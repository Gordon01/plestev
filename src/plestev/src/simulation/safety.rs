use std::{path::Path, time::Duration};

use tokio::time::Instant;

use crate::{
    config::{OutletKind, ServiceConfig},
    installation::Mode,
    modbus::ModbusAdapter,
    runner::OutletRunner,
};

#[tokio::test]
async fn cold_supply_loss_at_bench_cadence_reaches_trip_temperature_before_zero_hot_demand() {
    const CYCLE: Duration = Duration::from_millis(1400);
    const PLANT_STEP: Duration = Duration::from_millis(50);

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&path).unwrap();
    let outlet = &config.outlets[0];
    let OutletKind::Mixing { probe, cold, .. } = &outlet.kind else {
        panic!("expected a mixing outlet");
    };
    let probe = config.probes.iter().find(|item| &item.id == probe).unwrap();
    let cold = config
        .branches
        .iter()
        .find(|branch| &branch.id == cold)
        .unwrap();
    let valve = config
        .valves
        .iter()
        .find(|valve| valve.id == cold.valve)
        .unwrap();
    let (_, _, trip_c) = outlet.temperature_limits().unwrap();
    let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
        .await
        .unwrap();
    let mut runner = OutletRunner::start(&config, adapter, &Default::default()).await;
    let supply = runner.supply().unwrap();
    let reading = runner.reading(0).unwrap();
    let controller = runner.controller(0).unwrap();
    controller.set_flow_target(6.0).unwrap();
    controller
        .start(Instant::now().into_std(), true, supply, reading)
        .unwrap();

    for _ in 0..60 {
        runner.cycle::<Vec<u8>>(None).await.unwrap();
        crate::advance_test_time(CYCLE).await;
    }
    // Lose cold supply just after a complete sample, with the valve still indicating open.
    runner.cycle::<Vec<u8>>(None).await.unwrap();
    assert_eq!(runner.controllers()[0].state_name(), "regulating");
    let reading = runner.reading(0).unwrap();
    let initial_probe_c = reading.mixed_temperature_c.unwrap();
    assert!((36.0..trip_c).contains(&initial_probe_c), "{reading:?}");
    assert!(
        reading.hot_flow_lpm > 1.0 && reading.cold_flow_lpm > 1.0,
        "{reading:?}"
    );
    runner
        .simulator()
        .unwrap()
        .cut_branch_supply(&valve.gateway, valve.unit)
        .unwrap();

    let mut water_trip = None;
    let mut hot_zero = None;
    let mut peak_c = f64::MIN;
    for tick in 1..=240 {
        crate::advance_test_time(PLANT_STEP).await;
        let elapsed = PLANT_STEP * tick;
        let water_c = runner
            .simulator()
            .unwrap()
            .modeled_water_at_probe_c(&probe.gateway, probe.unit.get())
            .unwrap();
        peak_c = peak_c.max(water_c);
        if water_c >= trip_c {
            water_trip.get_or_insert(elapsed);
        }
        if elapsed.as_millis().is_multiple_of(CYCLE.as_millis()) {
            runner.cycle::<Vec<u8>>(None).await.unwrap();
            if runner.controllers()[0].demand().hot_per_mille == 0 {
                hot_zero.get_or_insert(elapsed);
            }
        }
    }
    let water_trip =
        water_trip.expect("baseline controller permits modeled water to reach the trip threshold");
    let hot_zero = hot_zero.expect("controller eventually removes hot demand");
    assert!(
        water_trip < hot_zero,
        "water crossed at {water_trip:?}; zero hot demand at {hot_zero:?}"
    );
    assert!(runner.controllers()[0].has_fault());
    println!(
        "Cold supply loss at {CYCLE:?} sample cadence from probe {initial_probe_c:.1} C: water reached {trip_c} C at {water_trip:?}, hot demand reached zero at {hot_zero:?}, peak water {peak_c:.1} C"
    );
}
