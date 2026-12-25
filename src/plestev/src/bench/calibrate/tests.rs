use std::fs;
use std::future::{Future, pending};
use std::io::{self, Write, sink};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use plestev_devices::{a20, k24};
use plestev_sim::{
    Branch as SimBranch, Gateway, Installation as SimInstallation, MeterConfig, Outlet, Simulator,
    ValveConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{self, Instant};

use crate::config::ServiceConfig;
use crate::device_io::{BranchHandle, CloseError};
use crate::installation::{Installation, Mode};
use crate::modbus::{Bus, DeviceException, IO_TIMEOUT, NoReply};

use super::args::{Args, Settings};
use super::curve::{Calibration, Point};
use super::output::{Output, PublishMode};
use super::{
    Acquisition, COARSE, SHORT_WINDOW, STEP, Sample, Stop, Sweep, WindowFlow, acquire_until,
    load_config, rate_lpm, resolution_lpm, run_in, sampling, skips_opening_change, steady_halves,
};

fn parse(options: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(std::iter::once("calibrate").chain(options.iter().copied()))
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("plestev-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("could not clean up {}: {error}", self.0.display());
        }
    }
}

const TEST_CONFIG: &str = r#"
installation_id = "test"

[[outlets]]
id = "test-outlet"
name = "Test outlet"
type = "clean"
branch = "bench-branch"
min_flow_lpm = 1.0
default_flow_lpm = 4.0
max_flow_lpm = 6.0
max_run_seconds = 180
"#;

/// A branch whose valve and flowmeter sit behind gateways at these endpoints.
fn configured_pair(
    (valve_endpoint, meter_endpoint): (&str, &str),
    valve: u8,
    meter: u8,
    limits: &str,
) -> String {
    format!(
        "{TEST_CONFIG}\n\
        [[gateways]]\nid = \"valves\"\nmodbus_endpoint = \"{valve_endpoint}\"\n\
        [[gateways]]\nid = \"meters\"\nmodbus_endpoint = \"{meter_endpoint}\"\n\
        [[valves]]\nid = \"valve-{valve}\"\ngateway = \"valves\"\nunit = {valve}\n\
        nominal_diameter_mm = 20\nv_port_angle_degrees = 30\n\
        [[flowmeters]]\nid = \"flowmeter-{meter}\"\ngateway = \"meters\"\nunit = {meter}\n\
        [[branches]]\nid = \"bench-branch\"\nvalve = \"valve-{valve}\"\nflowmeter = \"flowmeter-{meter}\"\n\
        [branches.calibration_limits]\n{limits}"
    )
}

#[test]
fn live_requires_explicit_authorization_and_bounded_limits() {
    let dir = TestDir::new("limits");
    let config = dir.0.join("config.toml");
    let bench = ("127.0.0.1", "127.0.0.1");
    fs::write(&config, configured_pair(bench, 129, 3, "")).unwrap();
    let settings = |flags: &[&str]| parse(flags).unwrap().settings(&load_config(Some(&config))?);
    let live = ["--live", "--branch", "bench-branch"];
    assert!(parse(&[]).is_err());
    assert!(parse(&live[1..]).is_err());
    assert!(settings(&live).is_err());
    assert!(
        settings(
            &[
                live.as_slice(),
                &["--max-percent", "15", "--max-flow-lpm", "3"]
            ]
            .concat()
        )
        .is_err()
    );
    assert!(parse(&["--simulate", "--live"]).is_err());
    assert!(parse(&["--simulate", "--branch", "bench-branch"]).is_ok());
    assert!(parse(&["--simulate", "--flow-by", "20"]).is_err());
    for (opening, flow_by, flow_limit, seconds, expected_flow_by) in [
        ("15", "10", "3", "60", Some(10)),
        ("12", "10", "3", "60", None),
        ("105", "10", "3", "60", None),
        ("15", "20", "3", "60", None),
        ("15", "10", "NaN", "60", None),
        ("15", "10", "3", "0", None),
    ] {
        let flags = [
            live.as_slice(),
            &[
                "--max-percent",
                opening,
                "--flow-by",
                flow_by,
                "--max-flow-lpm",
                flow_limit,
                "--max-seconds",
                seconds,
            ],
        ]
        .concat();
        let actual = settings(&flags)
            .ok()
            .map(|settings| settings.flow_by_percent);
        assert_eq!(actual, expected_flow_by, "unexpected result for {flags:?}");
    }
}

#[test]
fn live_takes_the_branch_limits_and_device_units() {
    let dir = TestDir::new("configured-limits");
    let config = dir.0.join("config.toml");
    let flags = ["--live", "--branch", "bench-branch"];
    let settings = |options: &[&str]| {
        parse(options)
            .unwrap()
            .settings(&load_config(Some(&config))?)
    };
    assert_eq!(
        settings(&flags)
            .unwrap_err()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind(),
        io::ErrorKind::NotFound
    );
    fs::write(
        &config,
        configured_pair(
            ("VALVES.LOCAL", "meters.local:503"),
            70,
            50,
            "max_percent = 15\nmax_flow_lpm = 8.0\nmax_seconds = 60\n",
        ),
    )
    .unwrap();
    let selected = settings(&flags).unwrap();
    assert_eq!(
        (
            selected.valve,
            selected.flowmeter,
            selected.max_percent,
            selected.flow_by_percent,
            selected.max_flow_lpm,
            selected.max_seconds
        ),
        (70, 50, 15, 15, 8.0, 60)
    );
    let mut tightened = flags.to_vec();
    tightened.extend(["--max-flow-lpm", "6", "--flow-by", "10"]);
    let selected = settings(&tightened).unwrap();
    assert_eq!((selected.max_flow_lpm, selected.flow_by_percent), (6.0, 10));
    assert!(settings(&[flags.as_slice(), &["--max-seconds", "61"]].concat()).is_err());
    assert!(settings(&["--live", "--branch", "other-branch"]).is_err());
}

async fn test_installation(address: SocketAddr) -> Installation {
    let address = address.to_string();
    let config =
        ServiceConfig::from_toml(&configured_pair((&address, &address), 129, 3, "")).unwrap();
    Installation::open(config, Mode::Live).await.unwrap()
}

async fn bench() -> (Simulator, Installation, Settings) {
    let simulator = Simulator::start_with_valve_speed(
        SimInstallation {
            gateways: vec![Gateway {
                id: "sim".to_owned(),
            }],
            valves: vec![ValveConfig {
                gateway: "sim".to_owned(),
                unit: 129,
                flow_model: plestev_devices::curve::ValveFlowModel::Linear,
            }],
            meters: [2, 3]
                .into_iter()
                .map(|unit| MeterConfig {
                    gateway: "sim".to_owned(),
                    unit,
                })
                .collect(),
            branches: vec![SimBranch {
                id: "bench-branch".to_owned(),
                valve_gateway: "sim".to_owned(),
                valve_unit: 129,
                meter_gateway: Some("sim".to_owned()),
                meter_unit: Some(3),
            }],
            outlets: vec![Outlet::Clean {
                branch: "bench-branch".to_owned(),
            }],
            ..SimInstallation::default()
        },
        std::num::NonZeroU8::new(50).unwrap(),
    )
    .await
    .unwrap();
    let installation = test_installation(simulator.address("sim").unwrap()).await;
    let settings = Settings {
        simulated: true,
        valve: 129,
        flowmeter: 3,
        max_percent: STEP,
        flow_by_percent: STEP,
        max_flow_lpm: 50.0,
        max_seconds: 600,
    };
    (simulator, installation, settings)
}

fn observer(simulator: &Simulator) -> Bus {
    Bus::new(simulator.address("sim").unwrap(), IO_TIMEOUT)
}

async fn acquire(
    installation: &Installation,
    settings: Settings,
    csv: &mut dyn Write,
    out: &mut dyn Write,
    interrupt: impl Future<Output = io::Result<()>>,
) -> Result<Vec<Point>> {
    let branch = BranchHandle::new(installation, "bench-branch")?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(settings.max_seconds.into());
    let sweep = Sweep::new(installation, branch, settings, csv, out, started)?;
    let Acquisition::Calibration(points) = acquire_until(sweep, deadline, interrupt, false).await?
    else {
        unreachable!("test requested a calibration")
    };
    Ok(points)
}

#[tokio::test(start_paused = true)]
async fn shut_experiment_learns_both_configured_branches_without_saving_a_calibration() {
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
    let dir = TestDir::new("learn-shut");
    for (branch, unit, bounds) in [("shower-hot", 70, 8..=14), ("shower-cold", 71, 5..=11)] {
        let args = parse(&["--simulate", "--learn-shut", "--branch", branch]).unwrap();
        run_in(args, Some(&config), &dir.0, &mut sink())
            .await
            .unwrap();
        let prefix = format!("sim-shut-{unit}-");
        let trace = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(&prefix)
            })
            .unwrap();
        let csv = fs::read_to_string(trace).unwrap();
        let verified = csv
            .lines()
            .find(|line| line.contains(",shut_verified_in_simulation,"))
            .unwrap();
        let target: u8 = verified
            .split_once("learned_target_percent=")
            .unwrap()
            .1
            .split_once(';')
            .unwrap()
            .0
            .parse()
            .unwrap();
        assert!(bounds.contains(&target), "{branch}: {target}");
        let last_ack = csv
            .lines()
            .rfind(|line| line.contains(",write_acknowledged,"))
            .unwrap();
        assert!(last_ack.ends_with(",\"0\""), "{last_ack}");
    }
    assert_eq!(fs::read_dir(dir.0.as_path()).unwrap().count(), 2);
}

#[test]
fn shut_experiment_cannot_be_armed_live() {
    assert!(parse(&["--live", "--learn-shut", "--branch", "shower-hot"]).is_err());
}

#[tokio::test(start_paused = true)]
async fn shut_experiment_returns_to_zero_if_no_positive_target_is_available() {
    let (simulator, installation, settings) = bench().await;
    let branch = BranchHandle::new(&installation, "bench-branch").unwrap();
    let mut csv = Vec::new();
    let mut out = sink();
    let started = Instant::now();
    let sweep = Sweep::new(&installation, branch, settings, &mut csv, &mut out, started).unwrap();
    let result = acquire_until(
        sweep,
        started + Duration::from_secs(settings.max_seconds.into()),
        pending(),
        true,
    )
    .await;
    assert!(
        matches!(result, Err(error) if matches!(error.downcast_ref::<Stop>(), Some(Stop::NoShutTarget)))
    );
    assert_stopped(&simulator).await;
}

async fn assert_stopped(simulator: &Simulator) {
    let mut bus = observer(simulator);
    let status = bus.read_valve(129).await.unwrap();
    assert_eq!((status.target, status.feedback, status.error), (0, 0, 0));
    assert_eq!(bus.read_flow_lpm(3).await.unwrap(), 0.0);
}

#[tokio::test]
async fn a_zero_meter_is_not_proof_of_a_closed_valve() {
    let (simulator, installation, settings) = bench().await;
    let mut bus = observer(&simulator);
    bus.set_valve_target(129, 467).await.unwrap();
    let error = acquire(
        &installation,
        settings,
        &mut Vec::new(),
        &mut sink(),
        pending(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::NotClosed)
    ));
    assert_eq!(bus.read_valve(129).await.unwrap().target, 467);
}

#[tokio::test]
async fn minimal_configured_live_command_reaches_read_only_preflight() {
    let (simulator, _, _) = bench().await;
    let mut observer = observer(&simulator);
    let endpoint = simulator.address("sim").unwrap().to_string();
    let dir = TestDir::new("live-preflight");
    let config = dir.0.join("bench.toml");
    fs::write(
        &config,
        configured_pair(
            (&endpoint, &endpoint),
            129,
            4,
            "max_percent = 50\nmax_flow_lpm = 8.0\nmax_seconds = 60\n",
        ),
    )
    .unwrap();
    let args = parse(&["--live", "--branch", "bench-branch"]).unwrap();
    let root = dir.0.join("docs/a20/calibrations");
    let error = run_in(args, Some(&config), &root, &mut sink())
        .await
        .unwrap_err();
    assert_eq!(error.downcast_ref::<DeviceException>().unwrap().unit, 4);
    assert_eq!(
        observer.read_valve(129).await.unwrap().target,
        a20::UNSET_TARGET
    );
    assert!(!root.join("valve-129.toml").exists());
    let trace = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    assert_eq!(trace.extension().unwrap(), "csv");
    let trace = fs::read_to_string(trace).unwrap();
    assert!(
        trace.contains("max_percent: 50, flow_by_percent: 20, max_flow_lpm: 8.0, max_seconds: 60")
    );
}

#[tokio::test]
async fn run_deadline_includes_read_only_preflight_without_writing() {
    let (simulator, _, _) = bench().await;
    let mut observer = observer(&simulator);
    let endpoint = simulator.address("sim").unwrap().to_string();
    let dir = TestDir::new("preflight-deadline");
    let config = dir.0.join("bench.toml");
    fs::write(
        &config,
        configured_pair(
            (&endpoint, &endpoint),
            129,
            3,
            "max_percent = 10\nmax_flow_lpm = 8.0\nmax_seconds = 1\n",
        ),
    )
    .unwrap();
    let args = parse(&["--live", "--branch", "bench-branch"]).unwrap();
    let root = dir.0.join("docs/a20/calibrations");

    let error = run_in(args, Some(&config), &root, &mut sink())
        .await
        .unwrap_err();

    assert!(matches!(error.downcast_ref::<Stop>(), Some(Stop::Deadline)));
    assert_eq!(
        observer.read_valve(129).await.unwrap().target,
        a20::UNSET_TARGET
    );
}

#[tokio::test]
async fn preflight_rejects_stale_zero_and_unset_but_open_feedback() {
    let (simulator, installation, settings) = bench().await;
    let mut bus = observer(&simulator);
    let meter = bus.read_flowmeter(3).await.unwrap();
    let valve = bus.read_valve(129).await.unwrap();
    let mut csv = Vec::new();
    let mut out = sink();
    let mut sweep = Sweep::new(
        &installation,
        BranchHandle::new(&installation, "bench-branch").unwrap(),
        settings,
        &mut csv,
        &mut out,
        Instant::now(),
    )
    .unwrap();
    sweep.meter_progress.observe(meter, false).unwrap();
    sweep.last_tick = Instant::now() - Duration::from_secs(4);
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

#[tokio::test(start_paused = true)]
async fn capped_sweep_returns_to_zero_and_keeps_the_turn_only_once() {
    let (simulator, installation, mut settings) = bench().await;
    settings.max_percent = 10;
    let mut csv = Vec::new();
    let points = acquire(&installation, settings, &mut csv, &mut sink(), pending())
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
    assert_stopped(&simulator).await;

    let fit = Calibration::fit(settings, &points).unwrap();
    let dir = TestDir::new("capped");
    let root = dir.0.join("docs/a20/calibrations");
    let (output, _) = Output::prepare(&root, settings, PublishMode::CreateNew).unwrap();
    assert_eq!(output.toml, root.join("sim-valve-129.toml"));
    let (live, _) = Output::prepare(
        &root,
        Settings {
            simulated: false,
            ..settings
        },
        PublishMode::CreateNew,
    )
    .unwrap();
    assert_eq!(live.toml, root.join("valve-129.toml"));
    fs::write(&output.toml, "existing calibration").unwrap();
    assert_eq!(
        output
            .publish(&fit)
            .unwrap_err()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs::read_to_string(&output.toml).unwrap(),
        "existing calibration"
    );
    assert!(Output::prepare(&root, settings, PublishMode::CreateNew).is_err());
    let (replacement, _) = Output::prepare(&root, settings, PublishMode::Replace).unwrap();
    assert_ne!(replacement.csv, output.csv);
    replacement.publish(&fit).unwrap();
    let saved = fs::read_to_string(&output.toml).unwrap();
    assert!(!output.csv.with_extension("toml.tmp").exists());
    assert!(!replacement.csv.with_extension("toml.tmp").exists());
    let saved: toml::Table = toml::from_str(&saved).expect("published calibration is valid TOML");
    assert!(!saved.contains_key("version"));
    assert_eq!(saved["settings"]["flow_by_percent"].as_integer(), Some(5));
    let targets = saved["linear_flow"]["target_counts_by_percent"]
        .as_array()
        .expect("published calibration contains the percent-to-target table");
    assert_eq!(targets.len(), 101);
    assert_eq!(targets[0].as_integer(), Some(0));
    assert_eq!(targets[100].as_integer(), Some(1000));
}

#[tokio::test(start_paused = true)]
async fn restarts_and_an_unanswered_read_do_not_stop_the_sweep() {
    let (simulator, installation, settings) = bench().await;
    // More restarts in a row at the first opening than the bench valve ever showed.
    simulator.restart_valve_on_reversals("sim", 129, 6).unwrap();
    let mut observer = observer(&simulator);
    let mut csv = Vec::new();
    let points = acquire(&installation, settings, &mut csv, &mut sink(), async {
        wait_for_flow(&mut observer).await;
        simulator.restart_valve_on_reversals("sim", 129, 1).unwrap();
        simulator
            .leave_valve_reads_unanswered("sim", 129, 1)
            .unwrap();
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
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_read_before_arming_stops_without_a_write() {
    let (simulator, installation, settings) = bench().await;
    simulator
        .leave_valve_reads_unanswered("sim", 129, 1)
        .unwrap();
    let error = acquire(
        &installation,
        settings,
        &mut Vec::new(),
        &mut sink(),
        pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<NoReply>().map(|missing| missing.unit),
        Some(129)
    );
    assert_eq!(
        observer(&simulator).read_valve(129).await.unwrap().target,
        a20::UNSET_TARGET
    );
}

#[tokio::test(start_paused = true)]
async fn a_flow_limit_during_motion_forces_a_verified_close() {
    let (simulator, installation, mut settings) = bench().await;
    settings.max_flow_lpm = 0.4;
    let mut csv = Vec::new();
    let error = acquire(&installation, settings, &mut csv, &mut sink(), pending())
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::FlowLimit(_))
    ));
    assert!(
        String::from_utf8(csv)
            .unwrap()
            .contains(",closure_verified,")
    );
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn expired_run_deadline_does_not_cancel_closure() {
    let (simulator, installation, mut settings) = bench().await;
    settings.max_percent = 10;
    // Past the closed baseline, which takes a short window.
    settings.max_seconds = 8;
    let error = acquire(
        &installation,
        settings,
        &mut Vec::new(),
        &mut sink(),
        pending(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error.downcast_ref::<Stop>(), Some(Stop::Deadline)));
    assert!(
        observer(&simulator)
            .read_flowmeter(3)
            .await
            .unwrap()
            .total_liters
            > 0.0
    );
    assert_stopped(&simulator).await;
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

async fn wait_for_target(observer: &mut Bus, target: u16) {
    time::timeout(Duration::from_secs(60), async {
        while observer.read_valve(129).await.unwrap().target != target {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn unanswered_meter_reads_do_not_stop_the_sweep_until_a_third_in_a_row() {
    for (reads, completes) in [(2, true), (3, false)] {
        let (simulator, installation, settings) = bench().await;
        let mut observer = observer(&simulator);
        let mut csv = Vec::new();
        let result = acquire(&installation, settings, &mut csv, &mut sink(), async {
            wait_for_flow(&mut observer).await;
            simulator
                .leave_flowmeter_reads_unanswered("sim", 3, reads)
                .unwrap();
            pending().await
        })
        .await;
        let trace = String::from_utf8(csv).unwrap();
        assert_eq!(
            trace.matches(",meter_unanswered,").count(),
            usize::from(reads),
            "{trace}"
        );
        match result {
            Ok(_) => assert!(completes),
            Err(error) => {
                assert!(!completes, "{error:#}");
                assert!(matches!(
                    error.downcast_ref::<CloseError>(),
                    Some(CloseError::FlowUnverified(3))
                ));
                assert_eq!(error.downcast_ref::<NoReply>().map(|m| m.unit), Some(3));
                assert!(trace.contains(",closure_flow_unverified,"), "{trace}");
            }
        }
        assert_stopped(&simulator).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_meter_dropout_while_opening_is_measured_again() {
    let (simulator, installation, mut settings) = bench().await;
    settings.max_percent = 10;
    let mut observer = observer(&simulator);
    let mut csv = Vec::new();
    // Longer than the 7 s window at 8 %, so one window reads no flow at all.
    let points = acquire(&installation, settings, &mut csv, &mut sink(), async {
        wait_for_target(&mut observer, 800).await;
        simulator.drop_out_flowmeter("sim", 3, 9.0).unwrap();
        pending().await
    })
    .await
    .unwrap();
    let opening = points.iter().find(|p| p.target_percent == 8).unwrap();
    assert!((0.6..1.0).contains(&opening.mean_lpm), "{opening:?}");
    let trace = String::from_utf8(csv).unwrap();
    assert_eq!(
        trace
            .matches(",opening,,8,,,,,,,,remeasure,\"0.00 L/min after ")
            .count(),
        1,
        "{trace}"
    );
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn a_lasting_meter_dropout_stops_after_measuring_again() {
    let (simulator, installation, mut settings) = bench().await;
    settings.max_percent = 10;
    let mut observer = observer(&simulator);
    let mut csv = Vec::new();
    let error = acquire(&installation, settings, &mut csv, &mut sink(), async {
        wait_for_target(&mut observer, 800).await;
        simulator.drop_out_flowmeter("sim", 3, 1000.0).unwrap();
        pending().await
    })
    .await
    .unwrap_err();
    // A dead meter reads 0 like stopped water, so the close cannot prove the flow stopped.
    assert!(matches!(
        error.downcast_ref::<CloseError>(),
        Some(CloseError::FlowUnverified(3))
    ));
    assert!(matches!(
        error.root_cause().downcast_ref::<Stop>(),
        Some(Stop::FlowDrop { percent: 8, .. })
    ));
    let trace = String::from_utf8(csv).unwrap();
    assert_eq!(trace.matches(",remeasure,").count(), 5, "{trace}");
    assert!(trace.contains(",closure_flow_unverified,"), "{trace}");
    assert!(!trace.contains(",10,1000,"));
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn mismatched_close_reply_reconnects_and_verifies_stopped() {
    let (simulator, _, mut settings) = bench().await;
    let mut observer = observer(&simulator);
    settings.max_percent = 10;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let installation = test_installation(listener.local_addr().unwrap()).await;
    let endpoint = simulator.address("sim").unwrap();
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
    let mut out = sink();
    let calibration = acquire(&installation, settings, &mut trace, &mut out, async {
        wait_for_target(&mut observer, 800).await;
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
    assert!(trace.contains(",preflight,"));
    assert!(trace.contains(",closure_verified,"));
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn a_rising_total_prevents_verified_emergency_closure() {
    let (simulator, _, settings) = bench().await;
    let mut observer = observer(&simulator);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let installation = test_installation(listener.local_addr().unwrap()).await;
    let relay = async {
        let mut closing = false;
        let mut total = 100_u32;
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut device = TcpStream::connect(simulator.address("sim").unwrap())
                .await
                .unwrap();
            while let Some(request) = read_frame(&mut client).await {
                device.write_all(&request).await.unwrap();
                let mut reply = read_frame(&mut device).await.unwrap();
                closing |= request[7] == 16 && request[8..10] == [0, 1] && request[13..] == [0, 0];
                if closing && request[6] == settings.flowmeter && request[8..10] == [0, 0] {
                    total += 1;
                    let offset = 9 + k24::reg::TOTAL * 2;
                    reply[offset..offset + 4].copy_from_slice(&total.to_be_bytes());
                }
                if client.write_all(&reply).await.is_err() {
                    break;
                }
            }
        }
    };
    let mut trace = Vec::new();
    let mut out = sink();
    let calibration = acquire(&installation, settings, &mut trace, &mut out, async {
        wait_for_flow(&mut observer).await;
        Ok(())
    });
    let error = tokio::select! {
        () = relay => unreachable!(),
        result = calibration => result.unwrap_err(),
    };
    let Some(Stop::Unverified(close)) = error.downcast_ref::<Stop>() else {
        panic!("expected unverified closure, got {error:#}");
    };
    assert!(matches!(
        close.downcast_ref::<CloseError>(),
        Some(CloseError::Timeout(_))
    ));
    assert_stopped(&simulator).await;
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

#[tokio::test(start_paused = true)]
async fn a_stalled_valve_reports_unverified_closure_after_attempting_zero() {
    let (simulator, _, _) = bench().await;
    let mut observer = observer(&simulator);
    let dir = TestDir::new("stalled-transcript");
    let mut out = Vec::new();
    let stall = async {
        wait_for_flow(&mut observer).await;
        observer
            .write_registers(129, a20::ERROR_STATUS, &[1])
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(transcript_run(&dir, &simulator, &mut out), stall);
    let error = result.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::Unverified(_))
    ));
    assert!(
        format!("{error:#}").starts_with("CLOSURE UNVERIFIED: isolate the supply manually NOW;")
    );
    let transcript = String::from_utf8(out).unwrap();
    assert!(transcript.contains("Closing the valve"));
    assert!(transcript_trace(&transcript).contains(",closure_unverified,"));
    assert!(!dir.0.join("valve-129.toml").exists());
    let status = observer.read_valve(129).await.unwrap();
    assert_eq!((status.target, status.error), (0, 1));
    assert!(status.feedback > 0);
}

async fn transcript_run(dir: &TestDir, simulator: &Simulator, out: &mut Vec<u8>) -> Result<()> {
    let endpoint = simulator.address("sim").unwrap().to_string();
    let config = dir.0.join("bench.toml");
    fs::write(
        &config,
        configured_pair(
            (&endpoint, &endpoint),
            129,
            3,
            "max_percent = 5\nmax_flow_lpm = 2.0\nmax_seconds = 60\n",
        ),
    )?;
    let args = parse(&["--live", "--branch", "bench-branch", "--flow-by", "5"])?;
    run_in(args, Some(&config), &dir.0, out).await
}

fn transcript_trace(transcript: &str) -> String {
    let path = transcript
        .lines()
        .find_map(|line| line.strip_prefix("Trace: "))
        .unwrap();
    fs::read_to_string(path).unwrap()
}

#[tokio::test(start_paused = true)]
async fn success_narrates_the_sweep_and_keeps_recovered_retries_in_the_trace() {
    let (simulator, _, _) = bench().await;
    simulator.restart_valve_on_reversals("sim", 129, 1).unwrap();
    let dir = TestDir::new("success-transcript");
    let mut out = Vec::new();
    transcript_run(&dir, &simulator, &mut out).await.unwrap();
    let transcript = String::from_utf8(out).unwrap();
    let mut lines = transcript.lines();
    for prefix in [
        "Live calibration: valve 129, flowmeter 3",
        "Trace: ",
        "Limits: ",
        "Preflight: ",
        "Opening: ",
        "  Opening | target   5% | measured ",
        "Closing: ",
        "  Closing | target ",
        "Verifying closure: ",
        "Valve closed and flow stopped. Fitting ",
        "Calibration saved: ",
    ] {
        assert!(
            lines.any(|line| line.starts_with(prefix)),
            "missing {prefix:?} in order:\n{transcript}"
        );
    }
    let trace = transcript_trace(&transcript);
    assert!(trace.contains(",resend,"));
    assert!(!transcript.contains("re-sending"));
    let points: Vec<_> = transcript
        .lines()
        .filter(|line| line.starts_with("  "))
        .collect();
    assert_eq!(points.len() + 2, trace.matches(",accepted,").count());
    for line in points {
        let (_, measured) = line.split_once(" | measured ").unwrap();
        let (position, flow) = measured
            .strip_suffix(" L/min")
            .unwrap()
            .split_once("% | ")
            .unwrap();
        for value in [position.trim(), flow] {
            assert_eq!(value.split_once('.').unwrap().1.len(), 2, "{line}");
            assert!(value.parse::<f64>().is_ok(), "{line}");
        }
    }
    assert!(dir.0.join("valve-129.toml").is_file());
}

#[tokio::test(start_paused = true)]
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
    let (simulator, installation, settings) = bench().await;
    let error = acquire(
        &installation,
        settings,
        &mut Broken::default(),
        &mut sink(),
        pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert_stopped(&simulator).await;
}

#[tokio::test(start_paused = true)]
async fn wrong_branch_aborts_at_flow_by_without_replacing_calibration() {
    let (simulator, _, _) = bench().await;
    let endpoint = simulator.address("sim").unwrap().to_string();
    let dir = TestDir::new("wrong-branch");
    let config = dir.0.join("bench.toml");
    // Valve 129 is the simulator's cold valve; meter 2 measures the hot branch.
    fs::write(
        &config,
        configured_pair(
            (&endpoint, &endpoint),
            129,
            2,
            "max_percent = 10\nmax_flow_lpm = 8.0\nmax_seconds = 120\n",
        ),
    )
    .unwrap();
    let args = parse(&[
        "--live",
        "--branch",
        "bench-branch",
        "--flow-by",
        "5",
        "--replace",
    ])
    .unwrap();
    let output = dir.0.join("valve-129.toml");
    fs::write(&output, "previous calibration").unwrap();
    let error = run_in(args, Some(&config), &dir.0, &mut sink())
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Stop>(),
        Some(Stop::NoFlow(5))
    ));
    assert!(matches!(
        error.downcast_ref::<CloseError>(),
        Some(CloseError::FlowUnverified(2))
    ));
    assert_eq!(fs::read_to_string(output).unwrap(), "previous calibration");
    let trace = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "csv"))
        .unwrap();
    let trace = fs::read_to_string(trace).unwrap();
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
