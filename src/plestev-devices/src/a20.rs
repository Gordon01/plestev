//! A20-485 proportional valve, Version C holding registers.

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
const FULL_TRAVEL_SECONDS: f64 = 7.0;

pub fn encode_per_mille(position: u16) -> Option<u16> {
    (position <= 1000).then(|| position * (FULL_SCALE / 1000))
}

pub fn encode_percent(percent: f64) -> Option<u16> {
    (0.0..=100.0)
        .contains(&percent)
        .then(|| (percent * f64::from(FULL_SCALE) / 100.0).round() as u16)
}

/// `None` for raw values outside the documented scale.
pub fn decode_percent(raw: u16) -> Option<f64> {
    (raw <= FULL_SCALE).then(|| f64::from(raw) * 100.0 / f64::from(FULL_SCALE))
}

/// A [`STATUS_RANGE`] read, raw so that out-of-spec values stay visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub address: u16,
    pub target: u16,
    pub error: u16,
    pub feedback: u16,
}

impl Status {
    pub fn decode(registers: &[u16]) -> Option<Self> {
        let [address, target, error, feedback] = <[u16; 4]>::try_from(registers).ok()?;
        Some(Self {
            address,
            target,
            error,
            feedback,
        })
    }
}

#[derive(Debug)]
pub struct Valve {
    unit: u8,
    target: u16,
    position: f64,
    stalled: bool,
    loss_delay: u16,
    loss_target: u16,
    idle_seconds: f64,
}

impl Valve {
    pub fn new(unit: u8) -> Option<Self> {
        (1..=254).contains(&unit).then_some(Self {
            unit,
            target: 0,
            position: 0.0,
            stalled: false,
            loss_delay: 0,
            loss_target: 0,
            idle_seconds: 0.0,
        })
    }

    pub fn unit(&self) -> u8 {
        self.unit
    }

    pub fn opening(&self) -> f64 {
        self.position / f64::from(FULL_SCALE)
    }

    pub fn mark_contact(&mut self) {
        self.idle_seconds = 0.0;
    }

    pub fn step(&mut self, elapsed_seconds: f64) {
        if self.loss_delay != 0 {
            let until_loss = (f64::from(self.loss_delay) - self.idle_seconds).max(0.0);
            if elapsed_seconds >= until_loss {
                self.move_for(until_loss);
                self.target = self.loss_target;
                self.idle_seconds = f64::from(self.loss_delay);
                self.move_for(elapsed_seconds - until_loss);
                return;
            }
            self.idle_seconds += elapsed_seconds;
        }
        self.move_for(elapsed_seconds);
    }

    fn move_for(&mut self, seconds: f64) {
        if !self.stalled {
            let limit = f64::from(FULL_SCALE) * (seconds / FULL_TRAVEL_SECONDS);
            self.position += (f64::from(self.target) - self.position).clamp(-limit, limit);
        }
    }

    fn register(&self, address: u16) -> Result<u16, Exception> {
        match address {
            ADDRESS => Ok(u16::from(self.unit)),
            POSITION_SETTING => Ok(self.target),
            ERROR_STATUS => Ok(u16::from(self.stalled)),
            POSITION_FEEDBACK => Ok(self.position.round() as u16),
            COMMUNICATION_LOSS_DELAY => Ok(self.loss_delay),
            COMMUNICATION_LOSS_ACTION => Ok(self.loss_target),
            _ => Err(Exception::IllegalDataAddress),
        }
    }
}

impl Device for Valve {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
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
        let writes = (address..end).zip(values.iter().copied());
        for (register, value) in writes.clone() {
            let valid = match register {
                ADDRESS => (1..=254).contains(&value),
                POSITION_SETTING | COMMUNICATION_LOSS_ACTION => value <= FULL_SCALE,
                ERROR_STATUS => value <= 1,
                COMMUNICATION_LOSS_DELAY => true,
                _ => return Err(Exception::IllegalDataAddress),
            };
            if !valid {
                return Err(Exception::IllegalDataValue);
            }
        }
        for (register, value) in writes {
            match register {
                ADDRESS => self.unit = value as u8,
                POSITION_SETTING => self.target = value,
                ERROR_STATUS => self.stalled = value == 1,
                COMMUNICATION_LOSS_DELAY => self.loss_delay = value,
                COMMUNICATION_LOSS_ACTION => self.loss_target = value,
                _ => unreachable!("write range validated above"),
            }
        }
        self.mark_contact();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_tracks_seven_second_travel_and_holds_during_stall() {
        let mut valve = Valve::new(254).unwrap();
        valve.write_registers(POSITION_SETTING, &[10_000]).unwrap();
        valve.step(3.5);
        assert_eq!(valve.read_holding(0, 4), Ok(vec![254, 10_000, 0, 5000]));
        valve.write_registers(ERROR_STATUS, &[1]).unwrap();
        valve.step(7.0);
        assert_eq!(valve.read_holding(2, 2), Ok(vec![1, 5000]));
        valve.write_registers(ERROR_STATUS, &[0]).unwrap();
        valve.step(3.5);
        assert_eq!(valve.read_holding(3, 1), Ok(vec![10_000]));
    }

    #[test]
    fn loss_action_respects_contact_and_only_moves_after_deadline() {
        let mut valve = Valve::new(128).unwrap();
        valve.write_registers(0x0010, &[2, 5000]).unwrap();
        assert_eq!(valve.read_holding(0x0010, 2), Ok(vec![2, 5000]));
        valve.step(1.5);
        valve.mark_contact();
        valve.step(1.5);
        assert_eq!(valve.read_holding(1, 1), Ok(vec![0]));
        valve.step(1.2);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![5000, 0, 1000]));
        valve.write_registers(0x0010, &[0]).unwrap();
        valve.write_registers(1, &[2000]).unwrap();
        valve.step(10.0);
        assert_eq!(valve.read_holding(1, 3), Ok(vec![2000, 0, 2000]));
    }

    #[test]
    fn percentages_use_the_full_scale_and_reject_out_of_range_values() {
        assert_eq!(encode_percent(37.5), Some(3750));
        assert_eq!(encode_percent(100.01), None);
        assert_eq!(decode_percent(2500), Some(25.0));
        assert_eq!(decode_percent(FULL_SCALE + 1), None);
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
        assert_eq!(valve.read_holding(0, 4), Ok(vec![128, 0, 0, 0]));
        assert_eq!(valve.read_holding(3, 2), Err(Exception::IllegalDataAddress));
    }
}
