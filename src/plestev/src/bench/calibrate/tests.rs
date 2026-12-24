use std::{fs, future::pending, io, num::NonZeroU8};

use clap::Parser;
use plestev_sim::{PlantOptions, Simulator};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::*;

fn parse(options: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(
        [
            "calibrate",
            "--valve",
            "129",
            "--flowmeter",
            "3",
            "--csv",
            "data.csv",
            "--output",
            "result.toml",
        ]
        .into_iter()
        .chain(options.iter().copied()),
    )
}

#[test]
fn live_requires_explicit_authorization_and_bounded_limits() {
    let mut flags = [
        "--live",
        "--endpoint",
        "127.0.0.1",
        "--max-percent",
        "15",
        "--prove-by-percent",
        "10",
        "--max-flow-lpm",
        "3",
        "--max-seconds",
        "60",
    ];
    assert!(parse(&[]).is_err());
    assert!(parse(&flags[1..]).is_err());
    assert!(parse(&flags[..9]).is_err());
    assert!(parse(&["--simulate", "--live"]).is_err());
    assert!(parse(&["--simulate", "--endpoint", "127.0.0.1"]).is_err());
    assert!(!parse(&flags).unwrap().settings().unwrap().simulated);
    for (index, invalid) in [(4, "12"), (4, "105"), (6, "20"), (8, "NaN"), (10, "0")] {
        let saved = flags[index];
        flags[index] = invalid;
        assert!(parse(&flags).unwrap().settings().is_err());
        flags[index] = saved;
    }
}

async fn bench() -> (Simulator, Bus, Settings) {
    let simulator = Simulator::start_with_valve_speed(
        PlantOptions {
            channels: 1,
            capacity_lpm: 20.0,
        },
        NonZeroU8::new(50).unwrap(),
    )
    .await
    .unwrap();
    let bus = Bus::new(simulator.address(), IO_TIMEOUT);
    let mut settings = parse(&["--simulate"]).unwrap().settings().unwrap();
    settings.max_percent = STEP;
    (simulator, bus, settings)
}

async fn assert_stopped(bus: &mut Bus) {
    let status = bus.read_valve(129).await.unwrap();
    assert_eq!((status.target, status.feedback, status.error), (0, 0, 0));
    assert_eq!(bus.read_flow_lpm(3).await.unwrap(), 0.0);
}

#[tokio::test]
async fn a_zero_meter_is_not_proof_of_a_closed_valve() {
    let (_simulator, mut bus, mut settings) = bench().await;
    bus.set_valve_target(129, 467).await.unwrap();
    settings.flowmeter = 2;
    let error = acquire(&mut bus, settings, &mut Vec::new(), pending())
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::NotClosed)
    ));
    assert_eq!(bus.read_valve(129).await.unwrap().target, 467);
}

#[tokio::test]
async fn missing_meter_leaves_the_target_unset() {
    let (_simulator, mut bus, mut settings) = bench().await;
    settings.flowmeter = 4;
    let error = acquire(&mut bus, settings, &mut Vec::new(), pending())
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<crate::modbus::DeviceException>()
            .unwrap()
            .unit,
        4
    );
    assert_eq!(bus.read_valve(129).await.unwrap().target, a20::UNSET_TARGET);
}

#[tokio::test]
async fn preflight_rejects_stale_zero_and_unset_but_open_feedback() {
    let (_simulator, mut bus, settings) = bench().await;
    let meter = bus.read_flowmeter(3).await.unwrap();
    let valve = bus.read_valve(129).await.unwrap();
    let mut sweep = Sweep {
        bus: &mut bus,
        settings,
        csv: &mut Vec::new(),
        started: Instant::now(),
        armed: false,
        previous: Some(meter),
        last_tick: Instant::now() - Duration::from_secs(4),
        last_lpm: None,
    };
    let error = sweep.check(Some(valve), meter, 0).unwrap_err();
    assert!(matches!(error.downcast_ref::<Stop>(), Some(Stop::Stale)));
    let error = sweep
        .check(
            Some(a20::Status {
                feedback: 467,
                ..valve
            }),
            meter,
            0,
        )
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::NotClosed)
    ));
}

#[tokio::test]
async fn capped_sweep_returns_to_zero_and_keeps_the_turn_only_once() {
    let (_simulator, mut bus, mut settings) = bench().await;
    settings.max_percent = 10;
    let mut csv = Vec::new();
    let points = acquire(&mut bus, settings, &mut csv, pending())
        .await
        .unwrap();
    assert_eq!(
        points.iter().map(|p| p.target_percent).collect::<Vec<_>>(),
        [0, 5, 8, 10, 7, 4, 0]
    );
    for point in &points {
        let flow = f64::from(point.target_percent) / 10.0;
        let resolution = resolution_lpm(flow, SHORT_WINDOW.as_secs_f64());
        assert!((point.mean_lpm - flow).abs() <= resolution, "{point:?}");
    }
    let trace = String::from_utf8(csv).unwrap();
    let windows = trace
        .split("window_s=")
        .skip(1)
        .map(|rest| rest.split(';').next().unwrap().parse::<f64>().unwrap());
    assert_eq!(windows.clone().count(), points.len());
    assert!(windows.into_iter().all(|s| s >= SHORT_WINDOW.as_secs_f64()));
    assert_stopped(&mut bus).await;

    let fit = Calibration::fit(settings, &points).unwrap();
    let output = std::env::temp_dir().join(format!("plestev-capped-{}.toml", std::process::id()));
    let temporary = output.with_added_extension("tmp");
    fit.publish(&temporary, &output).unwrap();
    let saved = fs::read_to_string(&output).unwrap();
    fs::remove_file(output).unwrap();
    assert!(!temporary.exists());
    assert_eq!(toml::from_str::<Calibration>(&saved).unwrap(), fit);
}

#[tokio::test]
async fn restarts_and_an_unanswered_read_do_not_stop_the_sweep() {
    let (simulator, mut bus, settings) = bench().await;
    // More restarts in a row at the first opening than the bench valve ever showed.
    simulator.restart_valve_on_reversals(129, 6).unwrap();
    let mut observer = Bus::new(bus.endpoint(), IO_TIMEOUT);
    let mut csv = Vec::new();
    let points = acquire(&mut bus, settings, &mut csv, async {
        wait_for_flow(&mut observer).await;
        simulator.restart_valve_on_reversals(129, 1).unwrap();
        simulator.leave_valve_reads_unanswered(129, 1).unwrap();
        pending().await
    })
    .await
    .unwrap();
    assert_eq!(
        points.iter().map(|p| p.target_percent).collect::<Vec<_>>(),
        [0, 5, 2, 0]
    );
    let trace = String::from_utf8(csv).unwrap();
    for (row, count) in [
        (",turn,restart,5,32768,", 6),
        (",turn,unanswered,5,,,,", 1),
        (",closing,restart,2,32768,", 1),
    ] {
        assert_eq!(trace.matches(row).count(), count, "{row} in {trace}");
    }
    assert_stopped(&mut bus).await;
}

#[tokio::test]
async fn an_unanswered_read_before_arming_stops_without_a_write() {
    let (simulator, mut bus, settings) = bench().await;
    simulator.leave_valve_reads_unanswered(129, 1).unwrap();
    let error = acquire(&mut bus, settings, &mut Vec::new(), pending())
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<crate::modbus::NoReply>()
            .map(|missing| missing.unit),
        Some(129)
    );
    assert_eq!(bus.read_valve(129).await.unwrap().target, a20::UNSET_TARGET);
}

#[tokio::test]
async fn a_flow_limit_during_motion_forces_a_verified_close() {
    let (_simulator, mut bus, mut settings) = bench().await;
    settings.max_flow_lpm = 0.4;
    let error = acquire(&mut bus, settings, &mut Vec::new(), pending())
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::FlowLimit(_))
    ));
    assert_stopped(&mut bus).await;
}

#[tokio::test]
async fn expired_run_deadline_does_not_cancel_closure() {
    let (_simulator, mut bus, mut settings) = bench().await;
    settings.max_percent = 10;
    // Past the closed baseline, which takes a short window.
    settings.max_seconds = 8;
    let error = acquire(&mut bus, settings, &mut Vec::new(), pending())
        .await
        .unwrap_err();
    assert!(matches!(error.downcast_ref::<Stop>(), Some(Stop::Deadline)));
    assert!(bus.read_flowmeter(3).await.unwrap().total_liters > 0.0);
    assert_stopped(&mut bus).await;
}

async fn wait_for_flow(observer: &mut Bus) {
    time::timeout(Duration::from_secs(10), async {
        while observer.read_flow_lpm(3).await.unwrap() == 0.0 {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interrupt_while_open_closes_even_with_a_partial_trace() {
    let (_simulator, mut bus, settings) = bench().await;
    let mut observer = Bus::new(bus.endpoint(), IO_TIMEOUT);
    let mut trace = Vec::new();
    let error = acquire(&mut bus, settings, &mut trace, async {
        wait_for_flow(&mut observer).await;
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::Interrupted)
    ));
    assert!(String::from_utf8(trace).unwrap().contains(",preflight,"));
    assert_stopped(&mut observer).await;
}

#[tokio::test]
async fn mismatched_close_reply_reconnects_and_verifies_stopped() {
    let (simulator, mut observer, settings) = bench().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut bus = Bus::new(listener.local_addr().unwrap(), IO_TIMEOUT);
    let endpoint = simulator.address();
    let relay = async move {
        let mut inject = true;
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut device = TcpStream::connect(endpoint).await.unwrap();
            while let Some(request) = read_frame(&mut client).await {
                device.write_all(&request).await.unwrap();
                let mut reply = read_frame(&mut device).await.unwrap();
                let zero_write =
                    request[7] == 16 && request[8..10] == [0, 1] && request[13..] == [0, 0];
                if zero_write && inject {
                    reply[0] ^= 1;
                    inject = false;
                }
                if client.write_all(&reply).await.is_err() {
                    break;
                }
            }
        }
    };
    let mut trace = Vec::new();
    let calibration = acquire(&mut bus, settings, &mut trace, async {
        wait_for_flow(&mut observer).await;
        Ok(())
    });
    let error = tokio::select! {
        () = relay => unreachable!(),
        result = calibration => result.unwrap_err(),
    };
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::Interrupted)
    ));
    let trace = String::from_utf8(trace).unwrap();
    assert!(trace.contains(",close_retry,\"write registers"));
    assert!(trace.contains(",recovery,,0,,,,,,,,accepted,"));
    assert_stopped(&mut observer).await;
}

async fn read_frame(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut frame = vec![0; 6];
    if let Err(error) = stream.read_exact(&mut frame).await {
        assert!(matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        ));
        return None;
    }
    let payload = u16::from_be_bytes([frame[4], frame[5]]);
    frame.resize(6 + usize::from(payload), 0);
    stream.read_exact(&mut frame[6..]).await.unwrap();
    Some(frame)
}

/// A window polled like the bench, 0.8 s a pair, with the meter's instantaneous flow still
/// creeping up towards the 4.08 L/min its measured value rises at.
fn creeping_window() -> [Sample; 6] {
    [2009, 1992, 1992, 2009, 2017, 2009]
        .into_iter()
        .zip(0..)
        .map(|(feedback, index)| {
            let at = 100.0 + 0.8 * f64::from(index);
            Sample {
                feedback,
                meter: k24::Snapshot {
                    address: 51,
                    baud_rate: 9600,
                    product_info: 0,
                    hardware_info: 0,
                    software_info: 0,
                    measured_liters: 20.0 + 4.08 / 60.0 * (at - 100.0),
                    shift_total: 0,
                    total_liters: 0.0,
                    average_flow: 0,
                    unit: k24::UNIT_LITERS,
                    coefficient: 0,
                    correction_pulse: 0,
                    timestamp: 1_000 + at as u32,
                    flow_lpm: 3.3 + 0.1 * f64::from(index),
                },
                at,
            }
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

#[test]
fn feedback_jitter_and_a_lagging_flow_reading_do_not_hide_steady_volume_flow() {
    let mut window = creeping_window();
    let (early, late) = steady_halves(&window).unwrap();
    assert!((early - 4.08).abs() < 1e-9 && (late - 4.08).abs() < 1e-9);
    assert!((rate_lpm(window[0], window[5]) - 4.08).abs() < 1e-9);
    assert!((WindowFlow::of(&window).lpm() - 4.08).abs() < 1e-9);

    window[5].feedback = 2050;
    assert_eq!(steady_halves(&window), None);

    let mut window = creeping_window();
    window[5].meter.measured_liters += 0.08;
    window[4].meter.measured_liters += 0.04;
    assert_eq!(steady_halves(&window), None);

    let mut window = creeping_window();
    for sample in &mut window {
        sample.meter.timestamp = 1_000;
    }
    assert_eq!(steady_halves(&window), None);
}

#[test]
fn spends_more_measurements_on_the_onset_than_the_plateau() {
    let points = [
        (0, 0.0),
        (5, 0.0),
        (10, 0.0),
        (15, 0.7),
        (18, 2.4),
        (55, 11.9),
        (60, 12.0),
        (65, 12.1),
    ]
    .map(|(target_percent, mean_lpm)| Point {
        target_percent,
        mean_lpm,
        feedback_percent: f64::from(target_percent),
    });
    let (dry_step, dry_window, _) = sampling(&points[..3]);
    let (onset_step, onset_window, _) = sampling(&points[2..5]);
    let (flat_step, flat_window, _) = sampling(&points[5..]);
    assert!(onset_step < dry_step && dry_step < flat_step);
    assert!(onset_window > dry_window && onset_window > flat_window);
}

#[test]
fn closing_steps_do_not_skip_a_change_on_the_opening_curve() {
    // The opening pass of bench run 6 on valve 71's cold branch.
    let opening = [
        (0, 0.0),
        (5, 0.0),
        (10, 0.0),
        (15, 0.69),
        (18, 2.23),
        (20, 3.36),
        (23, 5.22),
        (26, 7.17),
        (29, 8.57),
        (32, 9.64),
        (35, 11.02),
        (38, 10.97),
        (43, 11.06),
        (51, 11.25),
        (56, 11.57),
        (61, 11.86),
        (66, 12.08),
        (71, 12.18),
        (76, 12.21),
        (84, 12.23),
        (92, 12.26),
        (100, 12.3),
    ]
    .map(|(target_percent, mean_lpm)| Point {
        target_percent,
        mean_lpm,
        feedback_percent: f64::from(target_percent),
    });
    // Run 6 closed 55, 47, 39, 31 % across the shoulder, and 13 % is the onset.
    for (percent, increment) in [(55, COARSE), (39, COARSE), (13, STEP)] {
        assert!(
            skips_opening_change(&opening, percent, increment),
            "{percent}%"
        );
    }
    for (percent, increment) in [(100, COARSE), (84, COARSE), (7, STEP)] {
        assert!(
            !skips_opening_change(&opening, percent, increment),
            "{percent}%"
        );
    }
}

#[tokio::test]
async fn a_stalled_valve_reports_unverified_closure_after_attempting_zero() {
    let (_simulator, mut bus, settings) = bench().await;
    let mut observer = Bus::new(bus.endpoint(), IO_TIMEOUT);
    let error = acquire(&mut bus, settings, &mut Vec::new(), async {
        wait_for_flow(&mut observer).await;
        observer
            .write_registers(129, a20::ERROR_STATUS, &[1])
            .await
            .unwrap();
        pending().await
    })
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::Unverified(_))
    ));
    let status = observer.read_valve(129).await.unwrap();
    assert_eq!((status.target, status.error), (0, 1));
    assert!(status.feedback > 0);
}

#[tokio::test]
async fn recording_failure_cannot_prevent_closing() {
    #[derive(Default)]
    struct Broken(Vec<u8>);
    impl Write for Broken {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Write::write(&mut self.0, buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.0.windows(6).any(|w| w == b",turn,") {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        }
    }
    let (_simulator, mut bus, settings) = bench().await;
    let error = acquire(&mut bus, settings, &mut Broken::default(), pending())
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert_stopped(&mut bus).await;
}

#[tokio::test]
async fn wrong_branch_aborts_at_proof_point_with_only_raw_data() {
    let mut args = parse(&["--simulate"]).unwrap();
    args.flowmeter = 2;
    let base = std::env::temp_dir().join(format!("plestev-wrong-branch-{}", std::process::id()));
    args.csv = base.with_extension("csv");
    args.output = base.with_extension("toml");
    let error = run(args).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::NoFlow(5))
    ));
    assert!(!base.with_extension("toml").exists());
    let trace = fs::read_to_string(base.with_extension("csv")).unwrap();
    fs::remove_file(base.with_extension("csv")).unwrap();
    assert!(trace.contains(",opening,settled,5,"));
    assert!(!trace.contains(",10,1000,"));
}

#[test]
fn a_window_reports_the_flow_reading_only_once_it_holds_still_and_the_volume_confirms_it() {
    let mut window = creeping_window();
    for sample in &mut window {
        sample.meter.flow_lpm = 4.08;
    }
    window[5].at += 0.2;
    let flow = WindowFlow::of(&window);
    assert!((flow.volume_lpm - 3.886).abs() < 0.001);
    assert!((flow.lpm() - 4.08).abs() < 1e-9);

    for (sample, index) in window.iter_mut().zip(0..) {
        sample.meter.flow_lpm = 4.0 + 0.04 * f64::from(index);
    }
    let flow = WindowFlow::of(&window);
    assert!((flow.reading_lpm - flow.volume_lpm).abs() <= resolution_lpm(3.886, 4.2));
    assert_eq!(flow.lpm(), flow.volume_lpm);
}
