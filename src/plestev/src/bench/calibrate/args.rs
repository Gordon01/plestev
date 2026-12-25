use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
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
    /// Simulate the selected configured branch.
    #[arg(long, group = "mode", conflicts_with = "live", required = true)]
    simulate: bool,
    /// Authorize live valve motion. Verify the pair, drain, and independent shutoff first.
    #[arg(long, group = "mode", conflicts_with = "simulate", required = true)]
    live: bool,
    /// Branch ID from the configuration.
    #[arg(long, required = true)]
    branch: Option<String>,
    /// Live opening cap (positive multiple of 5%, at most 100). Uses the matched branch by default.
    #[arg(long)]
    max_percent: Option<u8>,
    /// Require measurable flow by this opening (default: 20% or the opening cap, if lower).
    #[arg(long = "flow-by")]
    flow_by_percent: Option<u8>,
    /// Abort at this flow in L/min (above 0.1, at most 50). Uses the matched branch by default.
    #[arg(long)]
    max_flow_lpm: Option<f64>,
    /// Live run cutoff in seconds, excluding emergency closure. Uses the matched branch by default.
    #[arg(long)]
    max_seconds: Option<u32>,
    /// Replace the saved calibration only after a successful run.
    #[arg(long)]
    pub(super) replace: bool,
}

/// Where a live run reaches its valve and flowmeter.
#[derive(Clone, Debug)]
pub(super) struct Endpoints {
    pub valve_gateway: String,
    pub valve: Endpoint,
    pub flowmeter_gateway: String,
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
    /// The run's settings and where to reach the selected branch's devices.
    pub(super) fn settings(&self, config_path: Option<&Path>) -> Result<(Settings, Endpoints)> {
        let branch_id = self.branch.as_deref().context("pass --branch")?;
        let flags = CalibrationLimits {
            max_percent: self.max_percent,
            max_flow_lpm: self.max_flow_lpm,
            max_seconds: self.max_seconds,
        };
        if self.live {
            flags.validate()?;
        }
        let config = load_config(config_path)?;
        let branch_inventory = config
            .branches
            .iter()
            .find(|branch| branch.id == branch_id)
            .context("validated branch disappeared")?;
        let meter_id = branch_inventory
            .flowmeter
            .as_ref()
            .with_context(|| format!("branch {branch_id} has no configured flowmeter"))?;
        let valve_inventory = config
            .valves
            .iter()
            .find(|valve| valve.id == branch_inventory.valve)
            .context("validated branch valve disappeared")?;
        let meter_inventory = config
            .flowmeters
            .iter()
            .find(|meter| meter.id == *meter_id)
            .context("validated branch flowmeter disappeared")?;
        let branch = config.locate_branch(branch_id)?;
        let flowmeter = branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("branch {branch_id} has no configured flowmeter"))?;
        let configured = branch.calibration_limits;
        let max_percent = if self.simulate {
            flags.max_percent.unwrap_or(100)
        } else {
            limit(flags.max_percent, configured.max_percent, "--max-percent")?
        };
        let flow_by_percent = self.flow_by_percent.unwrap_or(20.min(max_percent));
        ensure!(
            (STEP..=max_percent).contains(&flow_by_percent) && flow_by_percent.is_multiple_of(STEP),
            "--flow-by must be a positive multiple of {STEP} no greater than the {max_percent}% opening cap"
        );
        let settings = Settings {
            simulated: self.simulate,
            valve: branch.valve.unit,
            flowmeter: flowmeter.unit,
            max_percent,
            flow_by_percent,
            max_flow_lpm: if self.simulate {
                flags.max_flow_lpm.unwrap_or(50.0)
            } else {
                limit(
                    flags.max_flow_lpm,
                    configured.max_flow_lpm,
                    "--max-flow-lpm",
                )?
            },
            max_seconds: if self.simulate {
                flags.max_seconds.unwrap_or(600)
            } else {
                limit(flags.max_seconds, configured.max_seconds, "--max-seconds")?
            },
        };
        let endpoints = Endpoints {
            valve_gateway: valve_inventory.gateway.clone(),
            valve: branch.valve.endpoint,
            flowmeter_gateway: meter_inventory.gateway.clone(),
            flowmeter: flowmeter.endpoint.clone(),
        };
        Ok((settings, endpoints))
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
