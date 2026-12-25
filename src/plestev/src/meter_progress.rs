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
    reliability: Reliability,
}

#[derive(Default, PartialEq, Eq)]
enum Reliability {
    #[default]
    Unknown,
    Proven,
    Failed,
}

impl MeterProgress {
    pub(crate) fn invalidate(&mut self) {
        self.reliability = Reliability::Failed;
        self.previous = None;
        self.growth_due = None;
    }

    pub(crate) fn last_proven(&self) -> Option<k24::Snapshot> {
        self.previous.filter(|_| self.can_verify_stopped_flow())
    }

    pub(crate) fn previous(&self) -> Option<k24::Snapshot> {
        self.previous
    }

    pub(crate) fn can_verify_stopped_flow(&self) -> bool {
        self.reliability == Reliability::Proven
    }

    pub(crate) fn check(
        &mut self,
        unit: u8,
        opening_percent: u8,
        meter: k24::Snapshot,
        now: Instant,
    ) -> Result<()> {
        let grew = self
            .observe(meter, opening_percent >= FLOW_BY_PERCENT)
            .map_err(|()| MeterReset { unit })?;
        if opening_percent < FLOW_BY_PERCENT {
            self.growth_due = None;
        } else {
            let due = self.growth_due.get_or_insert(now + PROGRESS_TIMEOUT);
            if grew {
                *due = now + PROGRESS_TIMEOUT;
            } else if now >= *due {
                self.invalidate();
                bail!(MeterStopped(unit));
            }
        }
        Ok(())
    }

    pub(crate) fn observe(
        &mut self,
        meter: k24::Snapshot,
        commanded_open: bool,
    ) -> Result<bool, ()> {
        let previous = self.previous.replace(meter);
        if previous.is_some_and(|previous| {
            meter.measured_liters < previous.measured_liters
                || meter.total_liters < previous.total_liters
                || meter.timestamp < previous.timestamp
        }) {
            self.invalidate();
            return Err(());
        }
        let grew = previous.is_some_and(|before| meter.measured_liters > before.measured_liters);
        if grew && commanded_open {
            self.reliability = Reliability::Proven;
        }
        Ok(grew)
    }
}
