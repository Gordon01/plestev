use std::path::Path;

use anyhow::{Result, bail, ensure};
use plestev_devices::bus::{Branch, FlowmeterId, default_valve_unit};
use serde::Serialize;

use crate::bench::load_config;
use crate::config::{CALIBRATION_STEP as STEP, CalibrationLimits};
use crate::net::Endpoint;

#[derive(Debug, clap::Parser)]
#[command(
    after_help = "Reports each stage and settled measurement, for example:\n  \
    Opening | target  15% | measured  15.04% | 0.76 L/min\n\n\
    Writes a unique CSV trace and, on success, a TOML calibration in \
    docs/a20/calibrations under the working directory. Recovered retries are \
    recorded in the trace; set RUST_LOG=plestev::bench=info to see diagnostic logs."
)]
pub struct Args {
    /// Run on the loopback simulator's cold valve and flowmeter.
    #[arg(
        long,
        conflicts_with_all = ["live", "branch", "max_percent", "flow_by_percent", "max_flow_lpm", "max_seconds"],
        required_unless_present = "live"
    )]
    simulate: bool,
    /// Authorize live valve motion. Verify the pair, drain, and independent shutoff first.
    #[arg(long, requires = "branch")]
    live: bool,
    /// Branch ID from the configuration. Its valve and flowmeter are reached through their own
    /// gateways, and its calibration limits apply.
    #[arg(long, requires = "live")]
    branch: Option<String>,
    /// Live opening cap (positive multiple of 5%, at most 100). Uses the matched branch by default.
    #[arg(long, requires = "live")]
    max_percent: Option<u8>,
    /// Require measurable flow by this opening (default: 20% or the opening cap, if lower).
    #[arg(long = "flow-by", requires = "live")]
    flow_by_percent: Option<u8>,
    /// Abort at this flow in L/min (above 0.1, at most 50). Uses the matched branch by default.
    #[arg(long, requires = "live")]
    max_flow_lpm: Option<f64>,
    /// Live run cutoff in seconds, excluding emergency closure. Uses the matched branch by default.
    #[arg(long, requires = "live")]
    max_seconds: Option<u32>,
    /// Replace the saved calibration only after a successful run.
    #[arg(long)]
    pub(super) replace: bool,
}

/// Where a live run reaches its valve and flowmeter.
#[derive(Clone, Debug)]
pub(super) struct Endpoints {
    pub valve: Endpoint,
    pub flowmeter: Endpoint,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Settings {
    pub simulated: bool,
    pub valve: u8,
    pub flowmeter: u8,
    pub max_percent: u8,
    pub flow_by_percent: u8,
    pub max_flow_lpm: f64,
    pub max_seconds: u32,
}

impl Args {
    /// The run's settings and, for a live run, where to reach the branch's devices.
    pub(super) fn settings(
        &self,
        config_path: Option<&Path>,
    ) -> Result<(Settings, Option<Endpoints>)> {
        let Some(branch) = &self.branch else {
            let settings = Settings {
                simulated: true,
                valve: default_valve_unit(0, Branch::Cold).expect("channel 0 has valves"),
                flowmeter: FlowmeterId::new(0, Branch::Cold)
                    .expect("channel 0 has meters")
                    .unit_id(),
                max_percent: 100,
                flow_by_percent: STEP,
                max_flow_lpm: 50.0,
                max_seconds: 600,
            };
            return Ok((settings, None));
        };
        let flags = CalibrationLimits {
            max_percent: self.max_percent,
            max_flow_lpm: self.max_flow_lpm,
            max_seconds: self.max_seconds,
        };
        flags.validate()?;
        let branch = load_config(config_path)?.locate_branch(branch)?;
        let configured = branch.calibration_limits;
        let max_percent = limit(flags.max_percent, configured.max_percent, "--max-percent")?;
        let flow_by_percent = self.flow_by_percent.unwrap_or(20.min(max_percent));
        ensure!(
            (STEP..=max_percent).contains(&flow_by_percent) && flow_by_percent.is_multiple_of(STEP),
            "--flow-by must be a positive multiple of {STEP} no greater than the {max_percent}% opening cap"
        );
        let settings = Settings {
            simulated: false,
            valve: branch.valve.unit,
            flowmeter: branch.flowmeter.unit,
            max_percent,
            flow_by_percent,
            max_flow_lpm: limit(
                flags.max_flow_lpm,
                configured.max_flow_lpm,
                "--max-flow-lpm",
            )?,
            max_seconds: limit(flags.max_seconds, configured.max_seconds, "--max-seconds")?,
        };
        let endpoints = Endpoints {
            valve: branch.valve.endpoint,
            flowmeter: branch.flowmeter.endpoint,
        };
        Ok((settings, Some(endpoints)))
    }
}

fn limit<T: PartialOrd + std::fmt::Display>(
    explicit: Option<T>,
    configured: Option<T>,
    flag: &str,
) -> Result<T> {
    match (explicit, configured) {
        (Some(value), Some(maximum)) if value > maximum => {
            bail!("{flag} {value} exceeds the configured limit of {maximum}")
        }
        (Some(value), _) | (None, Some(value)) => Ok(value),
        (None, None) => bail!("pass {flag}; the selected branch has no configured limit for it"),
    }
}
