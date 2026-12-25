use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::config::{CALIBRATION_STEP as STEP, CalibrationLimits, ServiceConfig};

#[derive(Debug, clap::Parser)]
#[command(
    after_help = "Reports each stage and settled measurement, for example:\n  \
    Opening | target  15% | measured  15.04% | 0.76 L/min\n\n\
    Writes a unique CSV trace and, on success, a TOML calibration in \
    docs/a20/calibrations under the working directory. Recovered retries are \
    recorded in the trace; set RUST_LOG=plestev=info to see diagnostic logs."
)]
pub struct Args {
    /// Simulate the selected configured branch.
    #[arg(long, group = "mode", conflicts_with = "live", required = true)]
    simulate: bool,
    /// Authorize live valve motion. Verify the pair, drain, and independent shutoff first.
    #[arg(long, group = "mode", conflicts_with = "simulate", required = true)]
    live: bool,
    /// Branch ID from the configuration.
    #[arg(long)]
    pub(super) branch: String,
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
    /// Learn and verify a shut position in simulation; write a trace, not a calibration.
    #[arg(long, requires = "simulate", conflicts_with_all = ["live", "replace"])]
    pub(super) learn_shut: bool,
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
    pub(super) fn settings(&self, config: &ServiceConfig) -> Result<Settings> {
        let flags = CalibrationLimits {
            max_percent: self.max_percent,
            max_flow_lpm: self.max_flow_lpm,
            max_seconds: self.max_seconds,
        };
        if self.live {
            flags.validate()?;
        }
        let branch = config.locate_branch(&self.branch)?;
        let flowmeter = branch
            .flowmeter
            .as_ref()
            .with_context(|| format!("branch {} has no configured flowmeter", self.branch))?;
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
        Ok(Settings {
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
        })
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
