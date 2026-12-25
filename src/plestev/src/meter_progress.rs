use std::time::Duration;

use anyhow::{Result, bail};
use plestev_devices::k24;
use thiserror::Error;
use tokio::time::Instant;

pub(crate) const FLOW_BY_PERCENT: u8 = 25;
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Error)]
#[error("K24 unit {0} measured volume stopped rising while its valve was open")]
pub(crate) struct MeterStopped(pub u8);

#[derive(Debug, Error)]
#[error("K24 unit {unit} reported a reversed clock or decreasing volume")]
pub(crate) struct MeterReset {
    pub(crate) unit: u8,
}

#[derive(Default)]
pub(crate) struct MeterProgress {
    previous: Option<k24::Snapshot>,
    growth_due: Option<Instant>,
}

impl MeterProgress {
    pub(crate) fn check(
        &mut self,
        unit: u8,
        opening_percent: u8,
        meter: k24::Snapshot,
        now: Instant,
    ) -> Result<()> {
        let previous = self.previous.replace(meter);
        if previous.is_some_and(|previous| {
            meter.measured_liters < previous.measured_liters
                || meter.total_liters < previous.total_liters
                || meter.timestamp < previous.timestamp
        }) {
            bail!(MeterReset { unit });
        }
        if opening_percent < FLOW_BY_PERCENT {
            self.growth_due = None;
        } else {
            let due = self.growth_due.get_or_insert(now + PROGRESS_TIMEOUT);
            if previous.is_some_and(|previous| meter.measured_liters > previous.measured_liters) {
                *due = now + PROGRESS_TIMEOUT;
            } else if now >= *due {
                bail!(MeterStopped(unit));
            }
        }
        Ok(())
    }
}
