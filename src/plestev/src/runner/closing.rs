use std::time::Duration;

use plestev_devices::a20;
use tokio::time::Instant;

use super::{BranchSample, branch_samples};
use crate::{
    controller::OutletState,
    device_io::{CLOSED_FEEDBACK_TOLERANCE, valve_at_rest},
    meter_progress::MeterProgress,
    modbus::OutletSample,
};

const FLAT_WINDOW: Duration = Duration::from_secs(5);
const MAX_SAMPLE_GAP: Duration = Duration::from_secs(2);
const FEEDBACK_NOISE: i16 = 40;
const CANDIDATE_MARGIN: u16 = 300;

#[derive(Default)]
pub(super) struct ClosingEdges {
    passes: Option<[ClosingPass; 2]>,
}

pub(super) struct Evidence {
    pub(super) valve: u16,
    pub(super) tail_feedback: i16,
    pub(super) candidate_per_mille: u16,
    pub(super) flat_for: Duration,
}

impl ClosingEdges {
    pub(super) fn observe(
        &mut self,
        was_stopping: bool,
        state: &OutletState,
        sample: Option<&OutletSample>,
        last_write: [Option<Instant>; 2],
        progress: &[MeterProgress; 2],
        rest: [u16; 2],
    ) -> [Option<Evidence>; 2] {
        let mut evidence = [None, None];
        let off = matches!(state, OutletState::Off);
        let stopping = matches!(state, OutletState::Stopping);
        if !off && !stopping {
            self.passes = None;
            return evidence;
        }
        let closing = was_stopping || stopping;
        if closing {
            self.passes.get_or_insert_with(Default::default);
        }
        let Some(passes) = &mut self.passes else {
            return evidence;
        };
        let Some(sample) = sample else {
            for pass in passes {
                pass.interrupt();
            }
            return evidence;
        };
        for (index, branch) in branch_samples(sample).enumerate() {
            let fresh = |branch: BranchSample| {
                last_write[index]
                    .is_none_or(|at| at <= branch.valve_at && at <= branch.meter.received_at)
            };
            let pass = &mut passes[index];
            if !fresh(branch) || !progress[index].can_verify_stopped_flow() {
                pass.interrupt();
                continue;
            }
            if pass.previous.is_some_and(|previous| !fresh(previous)) {
                pass.interrupt();
            }
            if closing || pass.previous.is_some() {
                evidence[index] = pass.observe(branch, off, rest[index]);
            }
        }
        evidence
    }
}

#[derive(Default)]
struct ClosingPass {
    previous: Option<BranchSample>,
    highest_feedback: i16,
    lowest_feedback: i16,
    tail: Option<FlatTail>,
    reported: bool,
}

struct FlatTail {
    since: Instant,
    clock: u32,
    feedback: Option<i16>,
}

impl ClosingPass {
    fn interrupt(&mut self) {
        if !self.reported {
            *self = Self::default();
        }
    }

    fn observe(&mut self, branch: BranchSample, off: bool, rest: u16) -> Option<Evidence> {
        if self.reported {
            return None;
        }
        let BranchSample {
            valve,
            valve_at,
            meter,
        } = branch;
        if u32::from(valve.target) != u32::from(rest) * u32::from(a20::FULL_SCALE / 1000)
            || valve.error != 0
            || !(-CLOSED_FEEDBACK_TOLERANCE..=a20::FULL_SCALE as i16).contains(&valve.feedback)
        {
            self.interrupt();
            return None;
        }
        let reading = meter.snapshot;
        let Some(previous) = self.previous.replace(branch) else {
            self.highest_feedback = valve.feedback;
            self.lowest_feedback = valve.feedback;
            return None;
        };
        let before = previous.meter.snapshot;
        let gap = meter
            .received_at
            .checked_duration_since(previous.meter.received_at);
        if gap.is_none_or(|gap| gap.is_zero() || gap > MAX_SAMPLE_GAP)
            || valve_at <= previous.valve_at
            || valve.feedback > self.lowest_feedback + FEEDBACK_NOISE
            || reading.timestamp < before.timestamp
            || reading.measured_liters < before.measured_liters
            || reading.total_liters < before.total_liters
        {
            self.interrupt();
            return None;
        }
        self.highest_feedback = self.highest_feedback.max(valve.feedback);
        self.lowest_feedback = self.lowest_feedback.min(valve.feedback);
        let closing = self.highest_feedback - self.lowest_feedback > FEEDBACK_NOISE;
        if reading.measured_liters > before.measured_liters
            || reading.total_liters > before.total_liters
        {
            self.tail = closing.then_some(FlatTail {
                since: meter.received_at,
                clock: reading.timestamp,
                feedback: None,
            });
        }
        let tail = self.tail.as_mut()?;
        // A position read before the last volume increment can overstate the opening.
        if valve_at >= tail.since {
            let feedback = tail.feedback.get_or_insert(valve.feedback);
            *feedback = (*feedback).max(valve.feedback);
        }
        let flat_for = meter.received_at.duration_since(tail.since);
        if off
            && valve_at_rest(valve, rest)
            && reading.flow_lpm == 0.0
            && flat_for >= FLAT_WINDOW
            && reading.timestamp - tail.clock >= 3
        {
            let tail_feedback = tail.feedback?;
            self.reported = true;
            return Some(Evidence {
                valve: valve.address,
                tail_feedback,
                candidate_per_mille: (tail_feedback.max(0) as u16).saturating_sub(CANDIDATE_MARGIN)
                    / (a20::FULL_SCALE / 1000),
                flat_for,
            });
        }
        None
    }
}
