use anyhow::{Context, Result};
use plestev_devices::{a20, k24};
use thiserror::Error;
use tokio::time::{Duration, Instant, sleep, timeout};

use super::{CLOSED_FEEDBACK_TOLERANCE, CLOSED_FLOW_LPM, DeviceHandle};
use crate::{installation::Installation, modbus::Bus};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub(crate) enum CloseError {
    #[error("CLOSURE UNVERIFIED: closure was not confirmed within {0:?}")]
    Timeout(Duration),
    #[error("valves are closed, but K24 unit {0} cannot verify stopped flow; check the drain")]
    FlowUnverified(u8),
}

#[derive(Clone, Copy)]
pub(crate) struct CloseBranch {
    pub valve: DeviceHandle,
    pub meter: Option<DeviceHandle>,
    pub last_proven: Option<k24::Snapshot>,
}

pub(crate) fn valve_reports_closed(status: a20::Status) -> bool {
    valve_at_rest(status, 0)
}

/// Whether a valve holds `per_mille` as its target, sits there and reports no error.
pub(crate) fn valve_at_rest(status: a20::Status, per_mille: u16) -> bool {
    let target = i32::from(per_mille) * i32::from(a20::FULL_SCALE / 1000);
    i32::from(status.target) == target
        && status.error == 0
        && (i32::from(status.feedback) - target).abs() <= i32::from(CLOSED_FEEDBACK_TOLERANCE)
}

#[derive(Default)]
pub(crate) struct Confirmation {
    first_stopped: Option<(k24::Snapshot, Instant)>,
    samples: u8,
}

impl Confirmation {
    pub(crate) fn observe(&mut self, meter: k24::Snapshot, at: Instant) -> bool {
        if meter.flow_lpm > CLOSED_FLOW_LPM {
            *self = Self::default();
        } else if let Some((first, _)) = self.first_stopped
            && first.total_liters == meter.total_liters
            && first.measured_liters == meter.measured_liters
            && first.timestamp <= meter.timestamp
        {
            self.samples = self.samples.saturating_add(1);
            return self.samples >= 4 && first.timestamp < meter.timestamp;
        } else {
            self.first_stopped = Some((meter, at));
            self.samples = 1;
        }
        false
    }

    pub(crate) fn flat_for(&self, at: Instant) -> Duration {
        self.first_stopped.map_or(Duration::ZERO, |(_, first)| {
            at.saturating_duration_since(first)
        })
    }
}

/// Write zero in branch order, even if an acknowledgement fails. Confirm the target and
/// feedback independently of the write result and never treat idle meter readings as proof.
pub(crate) async fn close_and_verify<const N: usize>(
    installation: &Installation,
    branches: [CloseBranch; N],
    limit: Duration,
) -> Result<()> {
    timeout(limit, close(installation, branches))
        .await
        .map_err(|_| CloseError::Timeout(limit))?
}

async fn close<const N: usize>(
    installation: &Installation,
    branches: [CloseBranch; N],
) -> Result<()> {
    for branch in branches {
        send_zero(installation, branch.valve).await;
    }
    let mut confirmation: [Confirmation; N] = std::array::from_fn(|_| Confirmation::default());
    let mut last = branches.map(|branch| branch.last_proven);
    let mut reliable = last.map(|sample| sample.is_some());
    loop {
        let mut valves_closed = true;
        for branch in branches {
            let unit = branch.valve.unit();
            match branch.valve.read_valve(installation).await {
                Ok(status) if status.target != 0 => {
                    valves_closed = false;
                    tracing::warn!(
                        unit,
                        target = status.target,
                        "valve target was not zero; re-sending"
                    );
                    send_zero(installation, branch.valve).await;
                }
                Ok(status) => {
                    valves_closed &=
                        status.address == u16::from(unit) && valve_reports_closed(status);
                }
                Err(error) => {
                    valves_closed = false;
                    tracing::warn!(
                        unit,
                        error = format_args!("{error:#}"),
                        "could not verify valve closure; retrying"
                    );
                }
            }
        }
        if valves_closed {
            let mut all_stopped = true;
            for (index, branch) in branches.iter().enumerate() {
                let device = branch.meter.with_context(|| {
                    format!(
                        "valve {} has no meter to verify stopped flow",
                        branch.valve.unit()
                    )
                })?;
                let unit = device.unit();
                let (meter, at) = device
                    .read(installation, true, Bus::read_flowmeter_timed)
                    .await
                    .with_context(|| format!("could not verify stopped flow on K24 unit {unit}"))?;
                anyhow::ensure!(
                    meter.address == u16::from(unit) && meter.unit == k24::UNIT_LITERS,
                    "unexpected identity or volume unit while verifying K24 unit {unit}"
                );
                if let Some(before) = last[index].replace(meter) {
                    reliable[index] &= meter.timestamp >= before.timestamp
                        && meter.total_liters >= before.total_liters
                        && meter.measured_liters >= before.measured_liters;
                }
                all_stopped &= confirmation[index].observe(meter, at);
            }
            if all_stopped {
                for (branch, proven) in branches.iter().zip(reliable) {
                    if !proven && let Some(meter) = branch.meter {
                        return Err(CloseError::FlowUnverified(meter.unit()).into());
                    }
                }
                return Ok(());
            }
        } else {
            confirmation.fill_with(Confirmation::default);
        }
        sleep(SAMPLE_INTERVAL).await;
    }
}

async fn send_zero(installation: &Installation, valve: DeviceHandle) {
    if let Err(error) = valve.set_target(installation, 0).await {
        tracing::warn!(
            unit = valve.unit(),
            error = format_args!("{error:#}"),
            "zero write was not acknowledged; checking valve position and target"
        );
    }
}
