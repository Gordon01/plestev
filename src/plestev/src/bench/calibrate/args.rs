use std::io;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::config::{CALIBRATION_STEP as STEP, CalibrationLimits, DEFAULT_CONFIG, ServiceConfig};
use crate::net::{self, Endpoint};

#[derive(Debug, clap::Parser)]
#[command(
    after_help = "Reports each stage and settled measurement, for example:\n  \
    Opening | target  15% | measured  15.04% | 0.76 L/min\n\n\
    Writes a unique CSV trace and, on success, a TOML calibration in \
    docs/a20/calibrations under the working directory. Recovered retries are \
    recorded in the trace; set RUST_LOG=plestev::bench=info to see diagnostic logs."
)]
pub struct Args {
    /// Run on the loopback simulator (cold pair: --valve 129 --flowmeter 3).
    #[arg(
        long,
        conflicts_with_all = ["live", "endpoint", "max_percent", "flow_by_percent", "max_flow_lpm", "max_seconds"],
        required_unless_present = "live"
    )]
    simulate: bool,
    /// Authorize live valve motion. Verify the pair, drain, and independent shutoff first.
    #[arg(long, requires = "endpoint")]
    live: bool,
    /// Modbus HOST[:PORT] for live runs (default port 502). Ignores PLESTEV_ENDPOINT.
    #[arg(long, requires = "live", value_parser = net::modbus_endpoint)]
    pub(super) endpoint: Option<Endpoint>,
    /// A20-485 valve unit ID.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=254))]
    pub(super) valve: u8,
    /// K24 flowmeter unit ID on the same branch.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=254))]
    pub(super) flowmeter: u8,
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
    pub(super) fn settings(&self, config_path: Option<&Path>) -> Result<Settings> {
        ensure!(
            self.valve != self.flowmeter,
            "valve and flowmeter IDs must differ"
        );
        if self.simulate {
            return Ok(Settings {
                simulated: true,
                valve: self.valve,
                flowmeter: self.flowmeter,
                max_percent: 100,
                flow_by_percent: STEP,
                max_flow_lpm: 50.0,
                max_seconds: 600,
            });
        }
        let endpoint = self
            .endpoint
            .as_ref()
            .context("live calibration needs --endpoint")?;
        let flags = CalibrationLimits {
            max_percent: self.max_percent,
            max_flow_lpm: self.max_flow_lpm,
            max_seconds: self.max_seconds,
        };
        flags.validate()?;
        let configured = match load_config(config_path)? {
            Some(config) => config.calibration_limits(endpoint, self.valve, self.flowmeter)?,
            None => CalibrationLimits::default(),
        };
        let max_percent = limit(flags.max_percent, configured.max_percent, "--max-percent")?;
        let flow_by_percent = self.flow_by_percent.unwrap_or(20.min(max_percent));
        ensure!(
            (STEP..=max_percent).contains(&flow_by_percent) && flow_by_percent.is_multiple_of(STEP),
            "--flow-by must be a positive multiple of {STEP} no greater than the {max_percent}% opening cap"
        );
        Ok(Settings {
            simulated: false,
            valve: self.valve,
            flowmeter: self.flowmeter,
            max_percent,
            flow_by_percent,
            max_flow_lpm: limit(
                flags.max_flow_lpm,
                configured.max_flow_lpm,
                "--max-flow-lpm",
            )?,
            max_seconds: limit(flags.max_seconds, configured.max_seconds, "--max-seconds")?,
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

fn load_config(explicit: Option<&Path>) -> Result<Option<ServiceConfig>> {
    let path = explicit.unwrap_or_else(|| Path::new(DEFAULT_CONFIG));
    match ServiceConfig::load(path) {
        Err(error)
            if explicit.is_none()
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|cause| cause.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        result => result.map(Some),
    }
}
