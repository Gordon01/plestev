use std::{path::Path, time::Duration};

use crate::{
    config::{OutletKind, ServiceConfig},
    controller::{OutletController, SupplyReading, ValveDemand},
    device_io::valve_reports_closed,
    installation::Mode,
    modbus::{ModbusAdapter, ValveFeedback},
    runner::OutletRunner,
};
use tokio::time::Instant;

#[tokio::test]
async fn configured_shower_reaches_its_temperature_and_flow_targets() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&path).unwrap();
    let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
        .await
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
    let mut reading = adapter.read_all().await[0].as_ref().unwrap().reading();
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
        reading = adapter.read_all().await[0].as_ref().unwrap().reading();
        hottest_c = hottest_c.max(reading.mixed_temperature_c.unwrap());
        max_hot_measured_liters = max_hot_measured_liters.max(reading.hot_measured_liters.unwrap());
        max_hot_flow_lpm = max_hot_flow_lpm.max(reading.hot_flow_lpm);
        max_modeled_water_c = max_modeled_water_c.max(
            adapter
                .simulator()
                .unwrap()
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
async fn paired_stop_hot_only_exposure_is_bounded_against_sequential_close() {
    let (sequential_liters, sequential_fraction) = simulated_hot_only_volume(true).await;
    let (paired_liters, paired_fraction) = simulated_hot_only_volume(false).await;

    assert!(paired_liters > sequential_liters);
    assert!(paired_fraction > sequential_fraction);
    assert!(
        paired_liters <= plestev_devices::k24::PULSE_LITERS,
        "paired stop passed {paired_liters:.3} L of hot-only water; \
         sequential close passed {sequential_liters:.3} L"
    );
}

async fn simulated_hot_only_volume(sequential: bool) -> (f64, f64) {
    const STEP: Duration = Duration::from_millis(50);
    const FLOW_STOPPED_LPM: f64 = 0.1;

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&path).unwrap();
    let OutletKind::Mixing { hot, cold, .. } = &config.outlets[0].kind else {
        panic!("expected a mixing outlet");
    };
    let hot = config
        .branches
        .iter()
        .find(|branch| &branch.id == hot)
        .unwrap();
    let cold = config
        .branches
        .iter()
        .find(|branch| &branch.id == cold)
        .unwrap();
    let hot_valve = config
        .valves
        .iter()
        .find(|valve| valve.id == hot.valve)
        .unwrap();
    let cold_valve = config
        .valves
        .iter()
        .find(|valve| valve.id == cold.valve)
        .unwrap();
    let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
        .await
        .unwrap();
    let simulator = adapter.simulator().unwrap();
    let outlet = &config.outlets[0];
    let open = ValveDemand {
        hot_per_mille: outlet.flow_models[0].target_per_mille(3.8, true),
        cold_per_mille: outlet.flow_models[1].target_per_mille(3.2, true),
        ..ValveDemand::default()
    };
    adapter.write_valves(0, open).await.unwrap();

    let mut flowing = false;
    for _ in 0..300 {
        crate::advance_test_time(STEP).await;
        let hot_flow = simulator
            .modeled_branch_flow_lpm(&hot_valve.gateway, hot_valve.unit)
            .unwrap();
        let cold_flow = simulator
            .modeled_branch_flow_lpm(&cold_valve.gateway, cold_valve.unit)
            .unwrap();
        if hot_flow > 1.0 && cold_flow > 1.0 {
            flowing = true;
            break;
        }
    }
    assert!(flowing, "simulated valves did not both reach flow");
    for _ in 0..200 {
        crate::advance_test_time(STEP).await;
    }

    let mut cold_close_sent = !sequential;
    adapter
        .write_valves(
            0,
            if sequential {
                ValveDemand {
                    cold_per_mille: open.cold_per_mille,
                    ..ValveDemand::default()
                }
            } else {
                ValveDemand::default()
            },
        )
        .await
        .unwrap();

    let mut hot_only_liters = 0.0;
    let mut max_hot_fraction: f64 = 0.0;
    let mut both_stopped = false;
    for _ in 0..400 {
        crate::advance_test_time(STEP).await;
        let samples = adapter.read_all().await;
        let sample = samples[0].as_ref().unwrap();
        let ValveFeedback::Mixing { hot, .. } = sample.valves() else {
            panic!("expected mixing-valve feedback");
        };
        if sequential
            && !cold_close_sent
            && valve_reports_closed(hot)
            && sample.reading().hot_flow_lpm <= FLOW_STOPPED_LPM
        {
            adapter
                .write_valves(0, ValveDemand::default())
                .await
                .unwrap();
            cold_close_sent = true;
        }

        let hot_flow = simulator
            .modeled_branch_flow_lpm(&hot_valve.gateway, hot_valve.unit)
            .unwrap();
        let cold_flow = simulator
            .modeled_branch_flow_lpm(&cold_valve.gateway, cold_valve.unit)
            .unwrap();
        let total_flow = hot_flow + cold_flow;
        if total_flow > FLOW_STOPPED_LPM {
            max_hot_fraction = max_hot_fraction.max(hot_flow / total_flow);
        }
        if cold_flow <= FLOW_STOPPED_LPM && hot_flow > FLOW_STOPPED_LPM {
            hot_only_liters += hot_flow * STEP.as_secs_f64() / 60.0;
        }
        if hot_flow <= FLOW_STOPPED_LPM && cold_flow <= FLOW_STOPPED_LPM {
            both_stopped = true;
            break;
        }
    }
    assert!(
        cold_close_sent,
        "sequential close did not confirm the hot valve"
    );
    assert!(both_stopped, "simulated branches did not both stop flowing");
    (hot_only_liters, max_hot_fraction)
}

#[tokio::test]
#[ignore = "known bench-cadence tracking and overshoot failures; run explicitly to evaluate tuning"]
async fn bench_cadence_regulation_tracks_targets_with_a_warmer_hot_supply() {
    use plestev_devices::a20::BenchFeedback;

    const CYCLE: Duration = Duration::from_millis(1400);
    const PLANT_STEP: Duration = Duration::from_millis(50);
    const MAX_TEMPERATURE_C: f64 = 40.0;
    const WINDOW_CYCLES: u32 = 15;

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&path).unwrap();
    let OutletKind::Mixing { probe, .. } = &config.outlets[0].kind else {
        panic!("expected a mixing outlet");
    };
    let probe = config.probes.iter().find(|item| &item.id == probe).unwrap();
    let mut failures = Vec::new();
    let supply_c = config.supply.unwrap().hot_temperature_c;
    let models = [
        ("nominal", None),
        ("fitted", Some(("valve 71 hold 1", 18.4, None))),
        ("held-out", Some(("valve 71 hold 3", 17.8, None))),
        (
            "held-out with wet restarts",
            Some(("valve 71 hold 3", 17.8, Some(71))),
        ),
    ];
    let cases = models.into_iter().flat_map(|(model, fit)| {
        [("offset", supply_c + 3.0), ("ramp", supply_c)]
            .map(|(change, initial_c)| (model, fit, change, initial_c))
    });
    'cases: for (model, fit, change, initial_c) in cases {
        let label = format!("{model} {change}");
        let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
            .await
            .unwrap();
        let simulator = adapter.simulator().unwrap();
        if let Some((cold_run, cold_c, seed)) = fit {
            simulator.set_warming_supply(initial_c, cold_c).unwrap();
            for (unit, profile) in [
                (70, BenchFeedback::Valve70Wet),
                (71, BenchFeedback::Valve71),
            ] {
                let valve = config
                    .valves
                    .iter()
                    .find(|valve| valve.unit == unit)
                    .unwrap();
                simulator
                    .use_bench_valve_feedback(&valve.gateway, unit, profile)
                    .unwrap();
                if unit == 71 {
                    let strength = trace_replay::fitted_cold_supply(cold_run).unwrap().unwrap();
                    simulator
                        .set_supply_strength(&valve.gateway, unit, strength)
                        .unwrap();
                }
                if let Some(seed) = seed {
                    simulator
                        .use_wet_valve_restarts(&valve.gateway, unit, seed + u64::from(unit))
                        .unwrap();
                }
            }
        } else {
            simulator.set_hot_supply_temperature_c(initial_c).unwrap();
        }
        let mut runner = OutletRunner::start(&config, adapter, &Default::default()).await;
        let supply = runner.supply().unwrap();
        for (index, (target_c, target_flow, cycles)) in
            [(36.0, 6.0, 90), (38.0, 6.0, 140), (38.0, 5.0, 90)]
                .into_iter()
                .enumerate()
        {
            let controller = runner.controller(0).unwrap();
            controller.set_temperature_target(target_c, supply).unwrap();
            controller.set_flow_target(target_flow).unwrap();
            if index == 0 {
                runner
                    .start_outlet(0, Instant::now().into_std(), true)
                    .unwrap();
            }
            let mut peak_water = f64::MIN;
            let mut peak_probe = f64::MIN;
            let mut temperature_error: f64 = 0.0;
            let mut flow_error: f64 = 0.0;
            let mut settled_regulating = true;
            for cycle in 0..cycles {
                runner.cycle::<Vec<u8>>(None).await.unwrap();
                let reading = runner.reading(0).unwrap();
                let probe_c = reading.mixed_temperature_c.unwrap();
                peak_probe = peak_probe.max(probe_c);
                if let crate::controller::OutletState::Faulted { reason, .. } =
                    runner.controllers()[0].state()
                {
                    let report = format!(
                        "{label}, {target_c} C/{target_flow} L/min: faulted before completing the hold: {reason}"
                    );
                    println!("{report}");
                    failures.push(report);
                    continue 'cases;
                }
                if cycle >= cycles - WINDOW_CYCLES {
                    settled_regulating &= runner.controllers()[0].state_name() == "regulating";
                    temperature_error = temperature_error.max((probe_c - target_c).abs());
                    flow_error = flow_error.max((reading.total_flow_lpm() - target_flow).abs());
                }
                let simulator = runner.simulator().unwrap();
                let mut elapsed = Duration::ZERO;
                while elapsed < CYCLE {
                    if change == "ramp" && index == 1 {
                        let seconds = (CYCLE * cycle + elapsed).as_secs_f64();
                        simulator
                            .set_hot_supply_temperature_c(initial_c + (seconds / 60.0).min(3.0))
                            .unwrap();
                    }
                    crate::advance_test_time(PLANT_STEP).await;
                    elapsed += PLANT_STEP;
                    let water_c = simulator
                        .modeled_water_at_probe_c(&probe.gateway, probe.unit.get())
                        .unwrap();
                    peak_water = peak_water.max(water_c);
                }
            }
            let report = format!(
                "{label}, {target_c} C/{target_flow} L/min: peak water {peak_water:.2} C, peak probe {peak_probe:.2} C, settling-window errors {temperature_error:.2} C/{flow_error:.2} L/min"
            );
            println!("{report}");
            if peak_water > MAX_TEMPERATURE_C
                || peak_probe > MAX_TEMPERATURE_C
                || temperature_error > 0.5
                || flow_error > 0.5
                || !settled_regulating
            {
                failures.push(report);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn meterless_mixing_experiment_exposes_probe_lag_after_cold_loss() {
    const STEP: Duration = Duration::from_millis(50);

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let config = ServiceConfig::load(&path).unwrap();
    let outlet = &config.outlets[0];
    let OutletKind::Mixing { probe, .. } = &outlet.kind else {
        panic!("expected a mixing outlet");
    };
    let probe = config.probes.iter().find(|item| &item.id == probe).unwrap();
    let unit = probe.unit.get();
    let adapter = ModbusAdapter::connect(&config, Mode::Simulate)
        .await
        .unwrap();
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

    let mut probe_c = adapter.read_all().await[0]
        .as_ref()
        .unwrap()
        .reading()
        .mixed_temperature_c
        .unwrap();
    for _ in 0..1200 {
        assert!(probe_c < trip_c, "unexpected nominal trip: {probe_c} °C");
        adapter
            .write_valves(0, demand_for_probe(probe_c))
            .await
            .unwrap();
        crate::advance_test_time(STEP).await;
        probe_c = adapter.read_all().await[0]
            .as_ref()
            .unwrap()
            .reading()
            .mixed_temperature_c
            .unwrap();
    }
    let water_c = adapter
        .simulator()
        .unwrap()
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
        probe_c = adapter.read_all().await[0]
            .as_ref()
            .unwrap()
            .reading()
            .mixed_temperature_c
            .unwrap();
        let water_c = adapter
            .simulator()
            .unwrap()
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

mod safety;
mod trace_replay;
