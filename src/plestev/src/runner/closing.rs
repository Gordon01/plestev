use std::time::Duration;

use plestev_devices::{a20, k24};
use tokio::time::Instant;

use super::{BranchSample, branch_samples};
use crate::{
    controller::{OutletState, StopRequest},
    device_io::{CLOSED_FEEDBACK_TOLERANCE, CLOSED_FLOW_LPM, Confirmation, valve_at_rest},
    meter_progress::MeterProgress,
    modbus::OutletSample,
};

const FLAT_WINDOW: Duration = Duration::from_secs(5);
const MAX_SAMPLE_GAP: Duration = Duration::from_secs(2);
const FEEDBACK_NOISE: i16 = 40;
const CANDIDATE_MARGIN: u16 = 300;
const STOP_CONFIRMATION_WINDOW: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum StopEvidence {
    #[default]
    Unverified,
    ValveAtRest,
    MeterReportsStopped,
    VolumeSupported,
}

impl StopEvidence {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::ValveAtRest => "valve readback at stop target",
            Self::MeterReportsStopped => "meter reports stopped",
            Self::VolumeSupported => "meter volume supports stopped flow",
        }
    }
}

#[derive(Default)]
pub(super) struct StopTracker {
    request: Option<StopRequest>,
    proven_at_request: [bool; 2],
    confirmation: [Confirmation; 2],
    meter_at: [Option<Instant>; 2],
    pub(super) evidence: StopEvidence,
}

impl StopTracker {
    pub(super) fn sync_request(
        &mut self,
        request: Option<StopRequest>,
        progress: &[MeterProgress; 2],
    ) {
        if self.request != request {
            *self = Self {
                request,
                proven_at_request: std::array::from_fn(|index| {
                    progress[index].can_verify_stopped_flow()
                }),
                ..Self::default()
            };
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.confirmation = Default::default();
        self.meter_at = [None; 2];
        self.evidence = StopEvidence::Unverified;
    }

    pub(super) fn current(&self, now: Instant) -> StopEvidence {
        if self
            .meter_at
            .iter()
            .flatten()
            .any(|at| now.saturating_duration_since(*at) > MAX_SAMPLE_GAP)
        {
            StopEvidence::Unverified
        } else {
            self.evidence
        }
    }

    pub(super) fn observe(
        &mut self,
        sample: Option<&OutletSample>,
        last_write: [Option<Instant>; 2],
        progress: &[MeterProgress; 2],
        rest: [u16; 2],
    ) {
        let (Some(request), Some(sample)) = (self.request, sample) else {
            self.invalidate();
            return;
        };
        let mut evidence = StopEvidence::VolumeSupported;
        for (
            index,
            BranchSample {
                valve,
                valve_at,
                meter,
            },
        ) in branch_samples(sample).enumerate()
        {
            let requested_at = Instant::from_std(request.at);
            let after = last_write[index].map_or(requested_at, |write| write.max(requested_at));
            let at = meter.received_at;
            let previous = self.meter_at[index];
            if previous.is_none_or(|previous| at > previous) {
                self.meter_at[index] = Some(at);
            }
            let confirm = &mut self.confirmation[index];
            if previous.is_some_and(|previous| at <= previous || at - previous > MAX_SAMPLE_GAP) {
                *confirm = Confirmation::default();
            }
            let branch = if valve_at <= after || !valve_at_rest(valve, rest[index]) {
                *confirm = Confirmation::default();
                StopEvidence::Unverified
            } else if at <= after
                || previous.is_some_and(|previous| at <= previous)
                || meter.snapshot.unit != k24::UNIT_LITERS
                || meter.snapshot.flow_lpm > CLOSED_FLOW_LPM
            {
                *confirm = Confirmation::default();
                StopEvidence::ValveAtRest
            } else if confirm.observe(meter.snapshot, at)
                && confirm.flat_for(at) >= STOP_CONFIRMATION_WINDOW
                && self.proven_at_request[index]
                && progress[index].can_verify_stopped_flow()
                && !request.meter_fault
            {
                StopEvidence::VolumeSupported
            } else {
                StopEvidence::MeterReportsStopped
            };
            evidence = evidence.min(branch);
        }
        self.evidence = evidence;
    }
}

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
