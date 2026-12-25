use std::{
    fs,
    num::NonZeroU8,
    path::PathBuf,
    process::{Command, Output},
};

use plestev_devices::curve::ValveFlowModel;
use plestev_sim::{Branch, Gateway, Installation, MeterConfig, Outlet, Simulator, ValveConfig};

struct Bench {
    simulator: Simulator,
    root: PathBuf,
}

impl Bench {
    async fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("plestev-transcript-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let simulator = Simulator::start_with_valve_speed(
            Installation {
                gateways: vec![Gateway {
                    id: "sim".to_owned(),
                }],
                valves: vec![ValveConfig {
                    gateway: "sim".to_owned(),
                    unit: 129,
                    flow_model: ValveFlowModel::Linear,
                }],
                meters: vec![MeterConfig {
                    gateway: "sim".to_owned(),
                    unit: 3,
                }],
                branches: vec![Branch {
                    id: "sim-cold".to_owned(),
                    valve_gateway: "sim".to_owned(),
                    valve_unit: 129,
                    meter_gateway: Some("sim".to_owned()),
                    meter_unit: Some(3),
                }],
                outlets: vec![Outlet::Clean {
                    branch: "sim-cold".to_owned(),
                }],
                ..Installation::default()
            },
            NonZeroU8::new(50).unwrap(),
        )
        .await
        .unwrap();
        Self { simulator, root }
    }

    async fn calibrate(&self, flowmeter: u8, flow_limit: &str, log: Option<&str>) -> Output {
        let address = self.simulator.address("sim").unwrap();
        fs::write(
            self.root.join("config.toml"),
            format!(
                "[[outlets]]\nid = \"test-tap\"\nname = \"Test tap\"\ntype = \"clean\"\n\
                branch = \"sim-cold\"\ndefault_flow_lpm = 4.0\n\
                max_flow_lpm = 6.0\nmax_run_seconds = 60\n\
                [[gateways]]\nid = \"sim\"\nmodbus_endpoint = \"{address}\"\n\
                [[valves]]\nid = \"valve-129\"\ngateway = \"sim\"\nunit = 129\n\
                nominal_diameter_mm = 20\nv_port_angle_degrees = 30\n\
                [[flowmeters]]\nid = \"flowmeter-sim\"\ngateway = \"sim\"\nunit = {flowmeter}\n\
                [[branches]]\nid = \"sim-cold\"\nvalve = \"valve-129\"\nflowmeter = \"flowmeter-sim\"\n",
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
async fn diagnostics_are_opt_in_and_an_armed_abort_reports_verified_closure() {
    let bench = Bench::new("armed-abort").await;
    bench
        .simulator
        .restart_valve_on_reversals("sim", 129, 1)
        .unwrap();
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
    assert!(output.stdout.is_empty());
    let transcript = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(transcript.contains("Preflight: "));
    assert!(!transcript.contains("Opening: "));
    assert!(!transcript.contains("Closing the valve"));
    assert!(!transcript.contains("verified stopped"));
    assert!(bench.trace(&transcript).contains(",aborted,"));
    assert!(!bench.calibration().exists());
}
