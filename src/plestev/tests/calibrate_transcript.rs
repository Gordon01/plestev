use std::{
    fs,
    num::NonZeroU8,
    path::PathBuf,
    process::{Command, Output},
    time::Duration,
};

use plestev::modbus::Bus;
use plestev_devices::a20;
use plestev_sim::{PlantOptions, Simulator};
use tokio::time;

struct Bench {
    simulator: Simulator,
    root: PathBuf,
}

impl Bench {
    async fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("plestev-transcript-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let calibration_dir = root.join("docs/a20/calibrations");
        fs::create_dir_all(&calibration_dir).unwrap();
        fs::write(
            calibration_dir.join("valve-71.toml"),
            include_str!("../../../docs/a20/calibrations/valve-71.toml"),
        )
        .unwrap();
        let simulator = Simulator::start_with_valve_speed(
            PlantOptions {
                channels: 1,
                capacity_lpm: 20.0,
                channel_models: Vec::new(),
            },
            NonZeroU8::new(50).unwrap(),
        )
        .await
        .unwrap();
        Self { simulator, root }
    }

    async fn calibrate(&self, flowmeter: u8, flow_limit: &str, log: Option<&str>) -> Output {
        let address = self.simulator.address();
        fs::write(
            self.root.join("config.toml"),
            format!(
                "{}\n\
                [[gateways]]\nid = \"sim\"\nmodbus_endpoint = \"{address}\"\nmanage = false\n\
                [[valves]]\nid = \"valve-129\"\ngateway = \"sim\"\nunit = 129\n\
                nominal_diameter_mm = 20\nv_port_angle_degrees = 30\n\
                [[flowmeters]]\nid = \"flowmeter-sim\"\ngateway = \"sim\"\nunit = {flowmeter}\n\
                [[branches]]\nid = \"sim-cold\"\nvalve = \"valve-129\"\nflowmeter = \"flowmeter-sim\"\n",
                include_str!("../../../config.toml"),
            ),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_plestev"));
        command.current_dir(&self.root).args([
            "calibrate",
            "--live",
            "--config",
            "config.toml",
            "--branch",
            "sim-cold",
            "--max-percent",
            "5",
            "--flow-by",
            "5",
            "--max-flow-lpm",
            flow_limit,
            "--max-seconds",
            "60",
        ]);
        if let Some(log) = log {
            command.env("RUST_LOG", log);
        } else {
            command.env_remove("RUST_LOG");
        }
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    fn calibration(&self) -> PathBuf {
        self.root.join("docs/a20/calibrations/valve-129.toml")
    }

    fn trace(&self, transcript: &str) -> String {
        let name = transcript
            .lines()
            .find_map(|line| line.strip_prefix("Trace: "))
            .unwrap();
        fs::read_to_string(self.root.join(name)).unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.root) {
            eprintln!("could not clean up {}: {error}", self.root.display());
        }
    }
}

#[tokio::test]
async fn success_narrates_the_sweep_and_keeps_recovered_retries_in_the_trace() {
    let bench = Bench::new("success").await;
    bench.simulator.restart_valve_on_reversals(129, 1).unwrap();
    let output = bench.calibrate(3, "2", None).await;
    let transcript = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{transcript}");
    assert!(output.stdout.is_empty());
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
    let trace = bench.trace(&transcript);
    assert!(trace.contains(",resend,"));
    assert!(!transcript.contains("re-sending"));
    let points = transcript
        .lines()
        .filter(|line| line.starts_with("  "))
        .collect::<Vec<_>>();
    assert_eq!(points.len() + 2, trace.matches(",accepted,").count());
    for line in points {
        let (_, measured) = line.split_once(" | measured ").unwrap();
        let (position, flow) = measured.split_once("% | ").unwrap();
        let flow = flow.strip_suffix(" L/min").unwrap();
        for value in [position.trim(), flow] {
            assert_eq!(value.split_once('.').unwrap().1.len(), 2, "{line}");
            assert!(value.parse::<f64>().is_ok(), "{line}");
        }
    }
    assert!(bench.calibration().is_file());
}

#[tokio::test]
async fn diagnostics_are_opt_in_and_an_armed_abort_reports_verified_closure() {
    let bench = Bench::new("armed-abort").await;
    bench.simulator.restart_valve_on_reversals(129, 1).unwrap();
    let output = bench.calibrate(3, "0.4", Some("plestev::bench=info")).await;
    let transcript = String::from_utf8(output.stderr).unwrap();
    let logs = String::from_utf8(output.stdout).unwrap();
    assert!(!output.status.success());
    assert!(logs.contains("valve lost its target"), "{logs}");
    let (progress, outcome) = transcript.split_once("Error: ").unwrap();
    assert!(progress.contains("Closing the valve and checking that flow stops..."));
    assert!(outcome.starts_with("calibration aborted; valve closed and flow verified stopped"));
    assert!(outcome.contains("flow limit reached"));
    assert!(
        bench
            .trace(&transcript)
            .contains(",recovery,,0,,,,,,,,accepted,")
    );
    assert!(!bench.calibration().exists());
}

#[tokio::test]
async fn preflight_failure_does_not_announce_motion_or_claim_closure() {
    let bench = Bench::new("preflight").await;
    let output = bench.calibrate(4, "2", None).await;
    let transcript = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(transcript.contains("Preflight: "));
    assert!(!transcript.contains("Opening: "));
    assert!(!transcript.contains("Closing the valve"));
    assert!(!transcript.contains("verified stopped"));
    assert!(bench.trace(&transcript).contains(",aborted,"));
    assert!(!bench.calibration().exists());
}

#[tokio::test]
async fn unverified_closure_puts_the_manual_action_first() {
    let bench = Bench::new("unverified-closure").await;
    let mut bus = Bus::new(bench.simulator.address(), Duration::from_secs(1));
    let fail_valve = async {
        time::timeout(Duration::from_secs(15), async {
            while bus.read_flow_lpm(3).await.unwrap() == 0.0 {
                time::sleep(Duration::from_millis(20)).await;
            }
            bus.write_registers(129, a20::ERROR_STATUS, &[1])
                .await
                .unwrap();
        })
        .await
        .unwrap();
    };
    let (output, ()) = tokio::join!(bench.calibrate(3, "2", None), fail_valve);
    let transcript = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    let (progress, outcome) = transcript.split_once("Error: ").unwrap();
    assert!(progress.contains("Closing the valve and checking that flow stops..."));
    assert!(outcome.starts_with("CLOSURE UNVERIFIED: isolate the supply manually NOW;"));
    assert!(bench.trace(&transcript).contains(",closure_unverified,"));
    assert!(!bench.calibration().exists());
}
