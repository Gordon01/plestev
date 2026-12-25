use std::time::Duration;

use tokio::time::Instant;

use super::BranchSample;
use crate::device_io::valve_at_rest;

/// A parked valve stops its flow once it reaches the position; meter readings for a moment
/// after that can still show the last of the closing flow.
const SETTLE: Duration = Duration::from_secs(2);
/// The bench buses drop an isolated reply about once a minute.
const MAX_MISSED_SAMPLES: u8 = 3;
const VOLUME_ROUNDING_L: f64 = 1e-9;
/// Flat time is credited while parking lasts, so a service stop loses at most this much.
const CREDIT_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    /// The meter counted volume or flow while the valve sat at its parking position.
    Leak {
        parked_per_mille: u16,
        grew_liters: f64,
        flow_lpm: f64,
    },
    /// The meter can no longer vouch for the parked valve.
    Unverified,
    /// The meter stayed flat for `flat_for` since the last credit while the valve sat at
    /// `parked_per_mille`.
    Held {
        parked_per_mille: u16,
        flat_for: Duration,
    },
}

/// Watches one channel's meter while its valve is parked above zero.
#[derive(Default)]
pub(super) struct ParkWatch {
    parked_per_mille: u16,
    rest: Option<Rest>,
    flat_since: Option<Instant>,
    missed: u8,
}

struct Rest {
    since: Instant,
    baseline_liters: f64,
}

impl ParkWatch {
    /// `branch` is `None` when the outlet's read failed; `fresh` says whether its valve
    /// feedback postdates the latest write.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        parked_per_mille: u16,
        branch: Option<BranchSample>,
        fresh: bool,
        meter_proven: bool,
    ) -> Option<Verdict> {
        if parked_per_mille != self.parked_per_mille {
            let held = self.flat_since.map(|since| Verdict::Held {
                parked_per_mille: self.parked_per_mille,
                flat_for: now.saturating_duration_since(since),
            });
            *self = Self {
                parked_per_mille,
                ..Self::default()
            };
            if parked_per_mille == 0 || held.is_some() {
                return held;
            }
        }
        if parked_per_mille == 0 {
            return None;
        }
        let Some(branch) = branch else {
            self.missed = self.missed.saturating_add(1);
            return (self.missed >= MAX_MISSED_SAMPLES).then_some(Verdict::Unverified);
        };
        self.missed = 0;
        if !meter_proven {
            return Some(Verdict::Unverified);
        }
        if !fresh || !valve_at_rest(branch.valve, parked_per_mille) {
            self.rest = None;
            return None;
        }
        let meter = branch.meter.snapshot;
        let rest = self.rest.get_or_insert(Rest {
            since: now,
            baseline_liters: meter.measured_liters,
        });
        if now.saturating_duration_since(rest.since) < SETTLE {
            rest.baseline_liters = meter.measured_liters;
            return None;
        }
        let grew_liters = meter.measured_liters - rest.baseline_liters;
        if grew_liters > VOLUME_ROUNDING_L || meter.flow_lpm > 0.0 {
            self.flat_since = None;
            return Some(Verdict::Leak {
                parked_per_mille,
                grew_liters,
                flow_lpm: meter.flow_lpm,
            });
        }
        let since = *self.flat_since.get_or_insert(rest.since + SETTLE);
        let flat_for = now.saturating_duration_since(since);
        if flat_for < CREDIT_EVERY {
            return None;
        }
        self.flat_since = Some(now);
        Some(Verdict::Held {
            parked_per_mille,
            flat_for,
        })
    }
}

#[cfg(test)]
mod tests {
    use plestev_devices::{a20, k24};

    use super::*;
    use crate::modbus::TimedMeterReading;

    fn branch(now: Instant, target_per_mille: u16, liters: f64, flow_lpm: f64) -> BranchSample {
        let target = target_per_mille * 10;
        BranchSample {
            valve: a20::Status {
                address: 71,
                target,
                feedback: target as i16 - 30,
                error: 0,
            },
            valve_at: now,
            meter: TimedMeterReading {
                snapshot: k24::Snapshot {
                    address: 51,
                    baud_rate: 9_600,
                    product_info: 0,
                    hardware_info: 0,
                    software_info: 0,
                    measured_liters: liters,
                    shift_total: 0,
                    total_liters: liters,
                    average_flow: 0,
                    unit: k24::UNIT_LITERS,
                    coefficient: 0,
                    correction_pulse: 0,
                    timestamp: 0,
                    flow_lpm,
                },
                received_at: now,
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn volume_after_settling_is_a_leak_but_closing_flow_is_not() {
        let mut watch = ParkWatch::default();
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(
            watch.observe(at(0), 50, Some(branch(at(0), 50, 1.0, 0.2)), true, true),
            None
        );
        assert_eq!(
            watch.observe(at(1), 50, Some(branch(at(1), 50, 1.0031, 0.0)), true, true),
            None
        );
        assert_eq!(
            watch.observe(at(3), 50, Some(branch(at(3), 50, 1.0031, 0.0)), true, true),
            None
        );
        assert_eq!(
            watch.observe(
                at(60),
                50,
                Some(branch(at(60), 50, 1.0062, 0.0)),
                true,
                true
            ),
            Some(Verdict::Leak {
                parked_per_mille: 50,
                grew_liters: 1.0062 - 1.0031,
                flow_lpm: 0.0,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn flat_parking_is_credited_while_it_lasts_and_lost_meters_release_it() {
        let mut watch = ParkWatch::default();
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        for seconds in [0, 3, 600] {
            let sample = Some(branch(at(seconds), 50, 1.0, 0.0));
            assert_eq!(watch.observe(at(seconds), 50, sample, true, true), None);
        }
        let sample = Some(branch(at(602), 50, 1.0, 0.0));
        assert_eq!(
            watch.observe(at(602), 50, sample, true, true),
            Some(Verdict::Held {
                parked_per_mille: 50,
                flat_for: Duration::from_secs(600)
            })
        );
        assert_eq!(
            watch.observe(at(700), 0, None, true, true),
            Some(Verdict::Held {
                parked_per_mille: 50,
                flat_for: Duration::from_secs(98)
            })
        );

        let mut watch = ParkWatch::default();
        assert_eq!(watch.observe(at(0), 50, None, true, true), None);
        assert_eq!(watch.observe(at(1), 50, None, true, true), None);
        assert_eq!(
            watch.observe(at(2), 50, None, true, true),
            Some(Verdict::Unverified)
        );
        let sample = Some(branch(at(3), 50, 1.0, 0.0));
        assert_eq!(
            watch.observe(at(3), 50, sample, true, false),
            Some(Verdict::Unverified)
        );
    }
}
