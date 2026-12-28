//! A20-485 proportional valve, Version C holding registers (see `docs/a20/`).
//!
//! Behaviour seen on real valves that the register map does not mention:
//! - Writes work only through function 16; function 6 gets no reply on any register.
//! - The target reads [`UNSET_TARGET`] until it is first written (observed at first contact
//!   and again after a gateway reboot).
//! - Feedback is signed: a closed valve reads a few counts below zero.
//! - A target in the drive's last direction of travel takes effect at once, even after a long
//!   rest and even mid-stroke. A reversal pauses first, and a moving drive keeps going the old
//!   way during the pause.
//! - The drive speeds up over about a second, then runs at about 13 % per second and stops at
//!   the target: about nine seconds for a full stroke.
//! - From rest it ignores a target within about 1.1 % of its position.
//! - It acknowledges writes to the communication-loss registers but keeps them at 0 and never
//!   acts on them.
//! - The bench valve's controller restarted at more than half of the moves that reversed both
//!   the drive's last motion and the controller's last move, and almost never at others. The
//!   target then read [`UNSET_TARGET`], the drive stopped, and the feedback could read 0 for a
//!   moment. The restarted controller acted as if it had last closed, but the drive kept its
//!   last direction: the reversal pause follows the drive. Re-sending the target moved it on.
//!   At a few restarts, one read went unanswered.

use std::cell::Cell;

use crate::{Device, Exception, RegisterRange};

pub const ADDRESS: u16 = 0x0000;
pub const POSITION_SETTING: u16 = 0x0001;
pub const ERROR_STATUS: u16 = 0x0002;
pub const POSITION_FEEDBACK: u16 = 0x0003;
pub const COMMUNICATION_LOSS_DELAY: u16 = 0x0010;
pub const COMMUNICATION_LOSS_ACTION: u16 = 0x0011;

/// Address, target, error status and feedback in one read.
pub const STATUS_RANGE: RegisterRange = RegisterRange {
    address: ADDRESS,
    count: 4,
};

/// Communication-loss delay and action in one read.
pub const LOSS_RANGE: RegisterRange = RegisterRange {
    address: COMMUNICATION_LOSS_DELAY,
    count: 2,
};

/// Position registers span 0-10,000 for 0-100 %.
pub const FULL_SCALE: u16 = 10_000;
/// What the target register holds before the first write.
pub const UNSET_TARGET: u16 = 0x8000;
/// Seconds the drive waits before acting on a target against its last direction of travel.
const REVERSAL_SECONDS: f64 = 0.3;
/// Top speed in position units per second.
const TOP_SPEED: f64 = 1275.0;
/// Time constant of the drive's approach to top speed.
const SPEED_UP_SECONDS: f64 = 0.85;
/// A drive at rest does not start for a target this close to its position. On the bench,
/// 110 never started at once, 105-114 sometimes started seconds later, and 120 always did.
pub const DEAD_BAND: u16 = 110;
/// How long the feedback reads 0 after a restart. Read about every 0.23 s, 18 of 50 bench
/// restarts showed one read of 0 and none showed two, which suggests about 0.1 s.
const BOOT_SECONDS: f64 = 0.1;
const STEP_SECONDS: f64 = 0.01;

pub fn encode_per_mille(position: u16) -> Option<u16> {
    (position <= 1000).then(|| position * (FULL_SCALE / 1000))
}

pub fn encode_percent(percent: f64) -> Option<u16> {
    (0.0..=100.0)
        .contains(&percent)
        .then(|| (percent * f64::from(FULL_SCALE) / 100.0).round() as u16)
}

/// Decodes a target; `None` for raw values outside the documented scale.
pub fn decode_percent(raw: u16) -> Option<f64> {
    (raw <= FULL_SCALE).then(|| f64::from(raw) * 100.0 / f64::from(FULL_SCALE))
}

/// Decodes the signed feedback register.
pub fn feedback_percent(feedback: i16) -> f64 {
    f64::from(feedback) * 100.0 / f64::from(FULL_SCALE)
}

/// A [`STATUS_RANGE`] read, raw so that out-of-spec values stay visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub address: u16,
    pub target: u16,
    pub error: u16,
    pub feedback: i16,
}

impl Status {
    pub fn decode(registers: &[u16]) -> Option<Self> {
        let [address, target, error, feedback] = <[u16; 4]>::try_from(registers).ok()?;
        Some(Self {
            address,
            target,
            error,
            feedback: feedback as i16,
        })
    }
}

/// Landing and readback behavior measured on the two bench valves.
#[derive(Clone, Copy, Debug)]
pub enum BenchFeedback {
    Valve70Dry,
    Valve70Wet,
    Valve71,
}

#[derive(Debug)]
struct WetRestarts {
    rng: fastrand::Rng,
    previous_opening: Option<bool>,
    lost_target: Option<u16>,
    repeat_losses: u8,
    pending: bool,
}

impl WetRestarts {
    fn write_target(&mut self, target: u16) {
        self.pending = true;
        if self.lost_target != Some(target) {
            self.lost_target = None;
            self.repeat_losses = 0;
        }
    }

    fn loses_move(&mut self, unit: u8, target: u16, opening: bool) -> bool {
        if !std::mem::take(&mut self.pending) {
            return false;
        }
        let lost = if self.lost_target == Some(target) {
            let lost = unit == 71 && self.repeat_losses < 4 && self.rng.u32(..3) == 0;
            self.repeat_losses += u8::from(lost);
            lost
        } else {
            let reverses = self
                .previous_opening
                .replace(opening)
                .is_some_and(|last| last != opening);
            if reverses {
                self.rng.u32(..31) < 18
            } else {
                self.rng.u32(..27) < 9
            }
        };
        self.lost_target = lost.then_some(target);
        lost
    }
}

#[derive(Debug)]
pub struct Valve {
    unit: u8,
    target: Option<u16>,
    /// Seconds until the drive acts on the latest `target`, while it pauses to reverse.
    reversing_seconds: Option<f64>,
    /// Where the drive is heading, while it moves.
    goal: Option<f64>,
    position: f64,
    /// Signed, in position units per second.
    velocity: f64,
    /// Sign of the last motion; 0 before the first, so that the first move pauses too. A
    /// controller restart keeps it.
    heading: f64,
    /// Sign of the controller's last move; a fresh controller acts as if it last closed.
    commanded: f64,
    stalled: bool,
    /// Reversals of both the drive and the controller still to come that restart the controller.
    failing_reversals: u8,
    wet_restarts: Option<WetRestarts>,
    /// Seconds left of the controller's start-up, while the feedback reads 0.
    booting_seconds: Option<f64>,
    /// Reads still to come that get no reply. Reading changes nothing else, so it counts them
    /// down through a `Cell`.
    unanswered_reads: Cell<u8>,
    bench_feedback: Option<BenchFeedback>,
    moving_reads: Cell<u8>,
}

impl Valve {
    pub fn new(unit: u8) -> Option<Self> {
        (1..=254).contains(&unit).then_some(Self {
            unit,
            target: None,
            reversing_seconds: None,
            goal: None,
            position: 0.0,
            velocity: 0.0,
            heading: 0.0,
            commanded: -1.0,
            stalled: false,
            failing_reversals: 0,
            wet_restarts: None,
            booting_seconds: None,
            unanswered_reads: Cell::new(0),
            bench_feedback: None,
            moving_reads: Cell::new(0),
        })
    }

    pub fn unit(&self) -> u8 {
        self.unit
    }

    /// Restarts the controller at each of the next `reversals` moves against both the drive's
    /// last motion and the controller's last move, as the bench valve did at more than half.
    pub fn restart_on_reversals(&mut self, reversals: u8) {
        self.failing_reversals = reversals;
    }

    /// Simulate target loss on the wet bench, with repeat losses on unit 71.
    pub fn use_wet_restarts(&mut self, seed: u64) {
        self.wet_restarts = Some(WetRestarts {
            rng: fastrand::Rng::with_seed(seed),
            previous_opening: None,
            lost_target: None,
            repeat_losses: 0,
            pending: false,
        });
    }

    /// Leaves the next `reads` reads unanswered, as the bench valve left one at a few of its
    /// restarts.
    pub fn leave_reads_unanswered(&mut self, reads: u8) {
        self.unanswered_reads.set(reads);
    }

    pub fn use_bench_feedback(&mut self, profile: BenchFeedback) {
        self.bench_feedback = Some(profile);
        self.moving_reads.set(0);
    }

    pub fn opening(&self) -> f64 {
        self.position / f64::from(FULL_SCALE)
    }

    pub fn step(&mut self, elapsed_seconds: f64) {
        let mut left = elapsed_seconds;
        while left > 0.0 {
            let seconds = left.min(STEP_SECONDS);
            self.advance(seconds);
            left -= seconds;
        }
    }

    fn command(&mut self, target: u16) {
        if self.reversing_seconds.is_some() {
            return;
        }
        let target = f64::from(target);
        let error = target - self.position;
        if self.goal.is_none() && error.abs() <= f64::from(DEAD_BAND) {
            return;
        }
        if error.signum() == self.heading {
            self.goal = Some(self.landing(target));
        } else {
            self.reversing_seconds = Some(REVERSAL_SECONDS);
        }
    }

    fn advance(&mut self, seconds: f64) {
        self.booting_seconds = self
            .booting_seconds
            .map(|left| left - seconds)
            .filter(|left| *left > 0.0);
        if let Some(left) = self.reversing_seconds.as_mut() {
            *left -= seconds;
            if *left <= 0.0 {
                self.reversing_seconds = None;
                let target = f64::from(self.target.expect("a target write starts a reversal"));
                if self.goal.is_some() || (target - self.position).abs() > f64::from(DEAD_BAND) {
                    self.goal = Some(self.landing(target));
                }
            }
        }
        let Some(goal) = self.goal.filter(|_| !self.stalled) else {
            self.velocity = 0.0;
            return;
        };
        let travel = goal - self.position;
        let direction = travel.signum();
        if direction != self.heading && direction != self.commanded && self.failing_reversals > 0 {
            self.failing_reversals -= 1;
            self.restart();
            return;
        }
        if travel != 0.0
            && self.reversing_seconds.is_none()
            && let Some(wet) = &mut self.wet_restarts
            && let Some(target) = self.target
            && wet.loses_move(self.unit, target, travel > 0.0)
        {
            self.restart();
            return;
        }
        let starting = self.velocity * direction <= 0.0;
        let speed = if starting { 0.0 } else { self.velocity.abs() };
        let speed = speed + (TOP_SPEED - speed) * (seconds / SPEED_UP_SECONDS);
        if (goal - self.position).abs() <= speed * seconds {
            self.position = goal;
            self.velocity = 0.0;
            self.goal = None;
        } else {
            self.velocity = speed * direction;
            self.position += self.velocity * seconds;
        }
        self.heading = direction;
        self.commanded = direction;
    }

    /// The controller forgets the target and acts as if it last closed; the drive stops where
    /// it is and keeps its last direction.
    fn restart(&mut self) {
        self.target = None;
        self.reversing_seconds = None;
        self.goal = None;
        self.velocity = 0.0;
        self.commanded = -1.0;
        self.booting_seconds = Some(BOOT_SECONDS);
    }

    fn landing(&self, target: f64) -> f64 {
        let Some(profile) = self.bench_feedback else {
            return target;
        };
        let travel = target - self.position;
        let direction = travel.signum();
        let at_end = target == 0.0 || target == f64::from(FULL_SCALE);
        let offset = match profile {
            _ if at_end && travel.abs() <= 200.0 => -direction * 20.0,
            _ if at_end => 0.0,
            BenchFeedback::Valve70Dry if travel > 0.0 => -70.0,
            BenchFeedback::Valve70Dry => 40.0,
            BenchFeedback::Valve70Wet if (0.0..=350.0).contains(&travel) => -12.0,
            BenchFeedback::Valve70Wet if travel > 0.0 && self.position <= 100.0 => 16.0,
            BenchFeedback::Valve70Wet => 0.0,
            BenchFeedback::Valve71 if travel > 0.0 => 10.0,
            BenchFeedback::Valve71 => -12.0,
        };
        if travel > 0.0 {
            (target + offset).clamp(self.position, f64::from(FULL_SCALE))
        } else {
            (target + offset).clamp(0.0, self.position)
        }
    }

    fn feedback(&self) -> i16 {
        let counts = self.position.round() as i16;
        if self.bench_feedback.is_none() {
            return counts;
        }
        if self.velocity == 0.0 {
            self.moving_reads.set(0);
            return match counts {
                0 => -12,
                value if value == FULL_SCALE as i16 => value + 24,
                _ => counts,
            };
        }
        if matches!(
            self.bench_feedback,
            Some(BenchFeedback::Valve70Dry | BenchFeedback::Valve70Wet)
        ) {
            // A transient readback jump does not move the actuator or change its target.
            let reads = (self.moving_reads.get() + 1) % 8;
            self.moving_reads.set(reads);
            if reads == 0 {
                return (counts - self.velocity.signum() as i16 * 270).clamp(0, FULL_SCALE as i16);
            }
        }
        counts
    }

    fn register(&self, address: u16) -> Result<u16, Exception> {
        match address {
            ADDRESS => Ok(u16::from(self.unit)),
            POSITION_SETTING => Ok(self.target.unwrap_or(UNSET_TARGET)),
            ERROR_STATUS => Ok(u16::from(self.stalled)),
            POSITION_FEEDBACK if self.booting_seconds.is_some() => Ok(0),
            POSITION_FEEDBACK => Ok(self.feedback() as u16),
            COMMUNICATION_LOSS_DELAY | COMMUNICATION_LOSS_ACTION => Ok(0),
            _ => Err(Exception::IllegalDataAddress),
        }
    }
}

/// One register of a write, checked so that a rejected request changes nothing.
enum Write {
    Address(u8),
    Target(u16),
    Stalled(bool),
    /// Acknowledged and dropped, like the communication-loss registers on hardware.
    Ignored,
}

impl Write {
    fn parse(register: u16, value: u16) -> Result<Self, Exception> {
        match register {
            ADDRESS => u8::try_from(value)
                .ok()
                .filter(|unit| (1..=254).contains(unit))
                .map(Self::Address)
                .ok_or(Exception::IllegalDataValue),
            POSITION_SETTING => (value <= FULL_SCALE)
                .then_some(Self::Target(value))
                .ok_or(Exception::IllegalDataValue),
            ERROR_STATUS => match value {
                0 => Ok(Self::Stalled(false)),
                1 => Ok(Self::Stalled(true)),
                _ => Err(Exception::IllegalDataValue),
            },
            COMMUNICATION_LOSS_DELAY | COMMUNICATION_LOSS_ACTION => Ok(Self::Ignored),
            _ => Err(Exception::IllegalDataAddress),
        }
    }
}

impl Device for Valve {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        if let Some(left) = self.unanswered_reads.get().checked_sub(1) {
            self.unanswered_reads.set(left);
            return Err(Exception::NoReply);
        }
        let end = address
            .checked_add(quantity)
            .ok_or(Exception::IllegalDataAddress)?;
        if quantity == 0 {
            return Err(Exception::IllegalDataAddress);
        }
        (address..end)
            .map(|register| self.register(register))
            .collect()
    }

    fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<(), Exception> {
        if values.is_empty() || values.len() > 3 {
            return Err(Exception::IllegalDataAddress);
        }
        let end = address
            .checked_add(values.len() as u16)
            .ok_or(Exception::IllegalDataAddress)?;
        let writes = (address..end)
            .zip(values)
            .map(|(register, &value)| Write::parse(register, value))
            .collect::<Result<Vec<_>, _>>()?;
        for write in writes {
            match write {
                Write::Address(unit) => self.unit = unit,
                Write::Target(target) => {
                    if self.target != Some(target)
                        && let Some(wet) = &mut self.wet_restarts
                    {
                        wet.write_target(target);
                    }
                    self.target = Some(target);
                    self.command(target);
                }
                Write::Stalled(stalled) => self.stalled = stalled,
                Write::Ignored => {}
            }
        }
        Ok(())
    }

    fn write_register(&mut self, _address: u16, _value: u16) -> Result<(), Exception> {
        Err(Exception::NoReply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feedback(valve: &Valve) -> u16 {
        valve.read_holding(POSITION_FEEDBACK, 1).unwrap()[0]
    }

    fn try_move(valve: &mut Valve, target: u16) -> bool {
        valve.write_registers(POSITION_SETTING, &[target]).unwrap();
        valve.step(5.0);
        valve.read_holding(POSITION_SETTING, 1).unwrap()[0] == UNSET_TARGET
    }

    #[test]
    fn wet_restart_rates_distinguish_reversals_and_bound_repeat_losses() {
        const SEEDS: u32 = 2048;
        let mut losses = [0; 2];
        let mut repeat_losses = 0;
        for seed in 0..SEEDS {
            for (bucket, target) in [1200, 3200].into_iter().enumerate() {
                let mut valve = Valve::new(71).unwrap();
                valve.use_wet_restarts(u64::from(seed));
                let mut retries = 0;
                while try_move(&mut valve, 2400) {
                    retries += 1;
                    assert!(retries <= 5);
                }
                assert_eq!(feedback(&valve), 2400);
                if try_move(&mut valve, target) {
                    losses[bucket] += 1;
                    assert_eq!(feedback(&valve), 2400);
                    let mut retries = 0;
                    while try_move(&mut valve, target) {
                        retries += 1;
                        assert!(retries <= 4);
                    }
                    repeat_losses += u32::from(retries > 0);
                }
                assert_eq!(feedback(&valve), target);
            }
        }
        for (observed, expected) in losses.into_iter().zip([18.0 / 31.0, 9.0 / 27.0]) {
            let rate = f64::from(observed) / f64::from(SEEDS);
            assert!((rate - expected).abs() < 0.035, "{rate}");
        }
        let rate = f64::from(repeat_losses) / f64::from(losses.iter().sum::<u32>());
        assert!((rate - 1.0 / 3.0).abs() < 0.045, "{rate}");
    }

    #[test]
    fn ignored_and_duplicate_writes_do_not_advance_the_wet_restart_sequence() {
        for seed in 0..32 {
            let mut plain = Valve::new(70).unwrap();
            let mut noisy = Valve::new(70).unwrap();
            plain.use_wet_restarts(seed);
            noisy.use_wet_restarts(seed);
            assert!(!try_move(&mut noisy, 80));
            for target in [2400, 3200, 1800, 0] {
                let lost = try_move(&mut plain, target);
                noisy.write_registers(POSITION_SETTING, &[target]).unwrap();
                assert_eq!(lost, try_move(&mut noisy, target));
                if lost {
                    assert!(!try_move(&mut plain, target));
                    assert!(!try_move(&mut noisy, target));
                }
                assert_eq!(feedback(&noisy), feedback(&plain));
            }
        }
    }

    #[test]
    fn bench_feedback_jumps_without_moving_the_valve_and_updates_landing() {
        let mut valve = Valve::new(70).unwrap();
        valve.use_bench_feedback(BenchFeedback::Valve70Dry);
        assert_eq!(feedback(&valve) as i16, -12);
        valve.write_registers(POSITION_SETTING, &[5000]).unwrap();
        valve.step(1.0);
        let opening = valve.opening();
        let steady_read = feedback(&valve);
        for _ in 0..6 {
            assert_eq!(feedback(&valve), steady_read);
        }
        assert_eq!(feedback(&valve), steady_read - 270);
        assert_eq!(feedback(&valve), steady_read);
        assert_eq!(valve.opening(), opening);
        valve.step(8.0);
        assert_eq!(feedback(&valve), 4930);
        valve.write_registers(POSITION_SETTING, &[2500]).unwrap();
        valve.step(8.0);
        assert_eq!(feedback(&valve), 2540);
    }

    #[test]
    fn full_stroke_takes_about_nine_seconds_and_holds_during_stall() {
        let mut valve = Valve::new(254).unwrap();
        valve.write_registers(POSITION_SETTING, &[10_000]).unwrap();
        valve.step(0.25);
        assert_eq!(feedback(&valve), 0);
        valve.step(4.0);
        let stalled_at = feedback(&valve);
        assert!((3000..6000).contains(&stalled_at), "{stalled_at}");
        valve.write_registers(ERROR_STATUS, &[1]).unwrap();
        valve.step(7.0);
        assert_eq!(valve.read_holding(2, 2), Ok(vec![1, stalled_at]));
        valve.write_registers(ERROR_STATUS, &[0]).unwrap();
        valve.step(10.0);
        assert_eq!(feedback(&valve), 10_000);

        valve.write_registers(POSITION_SETTING, &[0]).unwrap();
        valve.step(8.8);
        assert!(feedback(&valve) > 0);
        valve.step(0.3);
        assert_eq!(feedback(&valve), 0);
    }

    #[test]
    fn valve_at_rest_ignores_targets_within_its_dead_band() {
        let mut valve = Valve::new(71).unwrap();
        valve.write_registers(POSITION_SETTING, &[5000]).unwrap();
        valve.step(10.0);
        valve.write_registers(POSITION_SETTING, &[5110]).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![5110, 0, 5000]));
        valve.write_registers(POSITION_SETTING, &[5111]).unwrap();
        valve.step(10.0);
        assert_eq!(feedback(&valve), 5111);
    }

    #[test]
    fn same_direction_moves_start_at_once_and_reversals_pause() {
        let mut valve = Valve::new(71).unwrap();
        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(10.0);
        valve.write_registers(POSITION_SETTING, &[4000]).unwrap();
        valve.step(0.1);
        assert!(feedback(&valve) > 2000);
        valve.step(10.0);

        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(0.25);
        assert_eq!(feedback(&valve), 4000);
        valve.step(0.15);
        assert!(feedback(&valve) < 4000);
    }

    #[test]
    fn mid_stroke_retarget_takes_over_ahead_and_overruns_behind() {
        let mut valve = Valve::new(71).unwrap();
        valve.write_registers(POSITION_SETTING, &[8000]).unwrap();
        valve.step(3.0);
        assert!(feedback(&valve) < 3500);
        valve.write_registers(POSITION_SETTING, &[4000]).unwrap();
        for _ in 0..50 {
            valve.step(0.1);
            assert!(feedback(&valve) <= 4000);
        }
        assert_eq!(feedback(&valve), 4000);

        valve.write_registers(POSITION_SETTING, &[10_000]).unwrap();
        valve.step(3.0);
        let reversed_at = feedback(&valve);
        valve.write_registers(POSITION_SETTING, &[0]).unwrap();
        valve.step(0.3);
        assert!(feedback(&valve) > reversed_at + 300);
        valve.step(10.0);
        assert_eq!(feedback(&valve), 0);
    }

    #[test]
    fn a_restart_needs_both_the_drive_and_the_controller_to_reverse() {
        let mut valve = Valve::new(71).unwrap();
        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(10.0);
        valve.restart_on_reversals(2);
        valve.write_registers(POSITION_SETTING, &[4000]).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![4000, 0, 4000]));

        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(0.35);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![UNSET_TARGET, 0, 0]));
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![UNSET_TARGET, 0, 4000]));

        // The controller reverses from closing, but the drive goes on opening, without a pause.
        valve.write_registers(POSITION_SETTING, &[6000]).unwrap();
        valve.step(0.1);
        assert!(feedback(&valve) > 4000);
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![6000, 0, 6000]));
    }

    #[test]
    fn a_restarted_controller_acts_as_if_it_last_closed() {
        let mut valve = Valve::new(71).unwrap();
        valve.write_registers(POSITION_SETTING, &[4000]).unwrap();
        valve.step(10.0);
        valve.restart_on_reversals(2);
        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![UNSET_TARGET, 0, 4000]));

        // The re-sent close reverses the drive, which pauses, but not the controller.
        valve.write_registers(POSITION_SETTING, &[2000]).unwrap();
        valve.step(0.25);
        assert_eq!(feedback(&valve), 4000);
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![2000, 0, 2000]));
    }

    #[test]
    fn communication_loss_writes_are_acknowledged_and_ignored() {
        let mut valve = Valve::new(71).unwrap();
        valve
            .write_registers(COMMUNICATION_LOSS_DELAY, &[5, 0])
            .unwrap();
        valve.write_registers(POSITION_SETTING, &[3000]).unwrap();
        valve.step(30.0);
        assert_eq!(
            valve.read_holding(COMMUNICATION_LOSS_DELAY, 2),
            Ok(vec![0, 0])
        );
        assert_eq!(feedback(&valve), 3000);
    }

    #[test]
    fn percentages_use_the_full_scale_and_reject_out_of_range_values() {
        assert_eq!(encode_percent(37.5), Some(3750));
        assert_eq!(encode_percent(100.01), None);
        assert_eq!(decode_percent(2500), Some(25.0));
        assert_eq!(decode_percent(FULL_SCALE + 1), None);
    }

    #[test]
    fn feedback_is_signed_like_a_closed_valve_on_hardware() {
        let status = Status::decode(&[71, 0, 0, 65520]).unwrap();
        assert_eq!(status.feedback, -16);
        assert_eq!(feedback_percent(status.feedback), -0.16);
    }

    #[test]
    fn unset_target_holds_position_and_function_6_gets_no_reply() {
        let mut valve = Valve::new(71).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![UNSET_TARGET, 0, 0]));
        assert_eq!(
            valve.write_register(POSITION_SETTING, 5000),
            Err(Exception::NoReply)
        );
        valve.write_registers(POSITION_SETTING, &[5000]).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![5000, 0, 5000]));
    }

    #[test]
    fn invalid_writes_do_not_modify_the_valve() {
        let mut valve = Valve::new(128).unwrap();
        assert_eq!(
            valve.write_registers(0, &[254, 10_001]),
            Err(Exception::IllegalDataValue)
        );
        assert_eq!(
            valve.write_registers(1, &[5000, 0, 5000]),
            Err(Exception::IllegalDataAddress)
        );
        assert_eq!(
            valve.write_registers(0, &[255]),
            Err(Exception::IllegalDataValue)
        );
        assert_eq!(valve.read_holding(0, 4), Ok(vec![128, UNSET_TARGET, 0, 0]));
        assert_eq!(valve.read_holding(3, 2), Err(Exception::IllegalDataAddress));
    }
}
