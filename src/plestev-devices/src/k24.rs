//! K24 micro gear flowmeter (Modbus RTU registers, see `docs/k24/K24 Modbus Protocol.pdf`).
//!
//! Only the read side of the map is modelled: the simulated meter rejects writes, while real
//! meters accept them on the R/W registers. Where the bench meter disagrees with the protocol
//! document, the code follows the meter (see `docs/k24/README.md`):
//! - Its time-unit register reads 1, which the document calls hours, yet its display shows
//!   L/min and the flow registers count 0.01 L/min. Flow read under any other code is rejected
//!   until that code has been checked on a meter.
//! - The total counts 0.01 L, not 0.001 L. The measured value counts 0.001 L, as documented,
//!   and matches the display.
//! - The shift total stayed 0 while 73 L flowed, and the average flow has only been read at
//!   rest, so both are kept raw.
//!
//! Like the bench meter, the simulated one does not answer reads of more than [`MAX_READ`]
//! registers.

use std::cell::Cell;

use thiserror::Error;

use crate::{
    Device, Exception, RegisterRange, read_range,
    words::{read_u32, scaled_u32, write_u32},
};

/// Register addresses (16-bit words; 32-bit values take two).
pub mod reg {
    pub const ADDRESS: usize = 0x00;
    pub const BAUD_RATE: usize = 0x01;
    pub const PRODUCT_INFO: usize = 0x03;
    pub const HARDWARE_INFO: usize = 0x05;
    pub const SOFTWARE_INFO: usize = 0x07;
    pub const MEASURED_VALUE: usize = 0x09;
    pub const SHIFT_TOTAL: usize = 0x0b;
    pub const TOTAL: usize = 0x0d;
    pub const AVERAGE_FLOW: usize = 0x0f;
    pub const UNIT: usize = 0x12;
    pub const COEFFICIENT: usize = 0x13;
    pub const CORRECTION_PULSE: usize = 0x14;
    pub const TIMESTAMP: usize = 0x15;
    pub const INSTANTANEOUS_FLOW: usize = 0x17;
    /// The time unit of the flow rates; see [`super::TIME_UNIT_MINUTE`].
    pub const TIME_UNIT: usize = 0x19;
    pub const COUNT: usize = 0x1a;
}

/// The time-unit code under which the bench meter's display shows L/min and its flow registers
/// count 0.01 L/min. The protocol document assigns this code to hours.
pub const TIME_UNIT_MINUTE: u16 = 1;

/// Why registers read from a meter do not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("expected {expected} registers, got {got}")]
    WrongLength { expected: usize, got: usize },
    #[error(
        "flow in time unit {0} has not been checked on a meter; only {minute} has",
        minute = TIME_UNIT_MINUTE
    )]
    UnverifiedTimeUnit(u16),
}

fn expect_len<const N: usize>(registers: &[u16]) -> Result<[u16; N], DecodeError> {
    registers.try_into().map_err(|_| DecodeError::WrongLength {
        expected: N,
        got: registers.len(),
    })
}

/// The longest read a meter answers; a longer one gets no reply.
pub const MAX_READ: u16 = 25;

/// Instantaneous flow and its time unit, for [`decode_flow_lpm`].
pub const INSTANTANEOUS_FLOW_RANGE: RegisterRange = RegisterRange {
    address: reg::INSTANTANEOUS_FLOW as u16,
    count: (reg::COUNT - reg::INSTANTANEOUS_FLOW) as u16,
};

/// Everything before the instantaneous flow; the datasheet's own multi-register example.
pub const INFO_RANGE: RegisterRange = RegisterRange {
    address: 0,
    count: reg::INSTANTANEOUS_FLOW as u16,
};

/// Every modelled register of one meter, decoded. Volumes assume the litre unit (code 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub address: u16,
    pub baud_rate: u32,
    pub product_info: u32,
    pub hardware_info: u32,
    pub software_info: u32,
    /// The resettable volume the meter's display calls the single count.
    pub measured_liters: f64,
    /// Raw: its scale is unknown, as the bench meter has only ever read 0.
    pub shift_total: u32,
    pub total_liters: f64,
    /// Raw: its scale is unknown, as the bench meter has only been read at rest.
    pub average_flow: u32,
    pub unit: u16,
    pub coefficient: u16,
    pub correction_pulse: u16,
    pub timestamp: u32,
    pub flow_lpm: f64,
}

impl Snapshot {
    /// Decodes an [`INFO_RANGE`] read and an [`INSTANTANEOUS_FLOW_RANGE`] read.
    pub fn decode(info: &[u16], flow: &[u16]) -> Result<Self, DecodeError> {
        let info: [u16; reg::INSTANTANEOUS_FLOW] = expect_len(info)?;
        let flow_lpm = decode_flow_lpm(flow)?;
        let u32_at = |address: usize| read_u32([info[address], info[address + 1]]);
        Ok(Self {
            address: info[reg::ADDRESS],
            baud_rate: u32_at(reg::BAUD_RATE),
            product_info: u32_at(reg::PRODUCT_INFO),
            hardware_info: u32_at(reg::HARDWARE_INFO),
            software_info: u32_at(reg::SOFTWARE_INFO),
            measured_liters: f64::from(u32_at(reg::MEASURED_VALUE)) / MEASURED_SCALE,
            shift_total: u32_at(reg::SHIFT_TOTAL),
            total_liters: f64::from(u32_at(reg::TOTAL)) / TOTAL_SCALE,
            average_flow: u32_at(reg::AVERAGE_FLOW),
            unit: info[reg::UNIT],
            coefficient: info[reg::COEFFICIENT],
            correction_pulse: info[reg::CORRECTION_PULSE],
            timestamp: u32_at(reg::TIMESTAMP),
            flow_lpm,
        })
    }
}

/// The volume the bench meter's measured value advances by at a time, although it counts in
/// 0.001 L.
pub const PULSE_LITERS: f64 = 0.0031;

/// Counts per L/min under [`TIME_UNIT_MINUTE`].
const FLOW_SCALE: f64 = 100.0;
/// Counts per litre of the measured value.
const MEASURED_SCALE: f64 = 1000.0;
/// Counts per litre of the total.
const TOTAL_SCALE: f64 = 100.0;
const MAX_FLOW_VALUE: u32 = 999_999_999;
const MAX_TOTAL_VALUE: u32 = 999_999_999;
const AVERAGE_WINDOW_S: f64 = 60.0;
/// The time constant the simulated instantaneous flow follows the real flow with. The bench
/// meter sometimes caught up within a poll, but after an idle bench it crept up like this.
const FLOW_LAG_S: f64 = 6.0;
const BENCH_SLOW_FLOW_LPM: f64 = 11.3;

const BAUD_RATE: u32 = 9600;
const PRODUCT_INFO: u32 = 0x0114_2c01;
const HARDWARE_INFO: u32 = 0x0114_0304;
const SOFTWARE_INFO: u32 = 0x1c01_1500;
/// Unit code required to interpret the volume registers as litres.
pub const UNIT_LITERS: u16 = 3;
const COEFFICIENT: u16 = 1000;
const CORRECTION_PULSE: u16 = 10000;

/// Decodes an [`INSTANTANEOUS_FLOW_RANGE`] read into litres per minute.
pub fn decode_flow_lpm(registers: &[u16]) -> Result<f64, DecodeError> {
    let [high, low, time_unit] = expect_len(registers)?;
    match time_unit {
        TIME_UNIT_MINUTE => Ok(f64::from(read_u32([high, low])) / FLOW_SCALE),
        code => Err(DecodeError::UnverifiedTimeUnit(code)),
    }
}

/// A K24 set up and encoding like the bench meter. Its volumes count whole
/// [`PULSE_LITERS`] pulses, and its instantaneous flow lags the real flow, as the bench
/// meter's did after an idle bench, but reads 0 as soon as the flow stops. Its measured value is
/// never reset, so it equals the total, and its shift total stays 0. The average flow follows
/// the datasheet's one-minute window, encoded like the instantaneous flow; the bench meter has
/// not confirmed either.
#[derive(Clone, Debug)]
pub struct K24Meter {
    unit_id: u8,
    flow_lpm: f64,
    average_flow_lpm: f64,
    /// The counted volume, of which the registers show whole pulses.
    volume_liters: f64,
    unix_time: u32,
    /// Seconds left of a dropout, while the meter senses no flow.
    dropout_seconds: f64,
    /// Reads still to come that get no reply. Reading changes nothing else, so it counts them
    /// down through a `Cell`.
    unanswered_reads: Cell<u8>,
    calibration_flow_seconds: Option<f64>,
}

impl K24Meter {
    pub fn new(unit_id: u8) -> Self {
        Self {
            unit_id,
            flow_lpm: 0.0,
            average_flow_lpm: 0.0,
            volume_liters: 0.0,
            unix_time: 0,
            dropout_seconds: 0.0,
            unanswered_reads: Cell::new(0),
            calibration_flow_seconds: None,
        }
    }

    /// Senses no flow for `seconds`: the flow reads 0 and the volumes stop, while the clock
    /// ticks and reads are answered, as bench meter 50 did with water running.
    pub fn drop_out(&mut self, seconds: f64) {
        self.dropout_seconds = seconds;
    }

    /// Leaves the next `reads` reads unanswered, as bench meter 50 left one.
    pub fn leave_reads_unanswered(&mut self, reads: u8) {
        self.unanswered_reads.set(reads);
    }

    /// Approximate the variable instantaneous response seen during cold calibration.
    pub fn use_calibration_readout(&mut self) {
        self.calibration_flow_seconds = Some(0.0);
    }

    pub fn step(&mut self, flow_lpm: f64, elapsed_seconds: f64, unix_time: u32) {
        let flow_lpm = if self.dropout_seconds > 0.0 {
            self.dropout_seconds = (self.dropout_seconds - elapsed_seconds).max(0.0);
            0.0
        } else {
            flow_lpm
        };
        let blend = |window: f64| 1.0 - (-elapsed_seconds / window).exp();
        if flow_lpm == 0.0 {
            self.flow_lpm = 0.0;
            if let Some(active) = &mut self.calibration_flow_seconds {
                *active = 0.0;
            }
        } else {
            let lag = if let Some(active) = &mut self.calibration_flow_seconds {
                *active += elapsed_seconds;
                if flow_lpm >= BENCH_SLOW_FLOW_LPM {
                    10.0
                } else if *active >= 12.0 {
                    0.25
                } else {
                    FLOW_LAG_S
                }
            } else {
                FLOW_LAG_S
            };
            self.flow_lpm += (flow_lpm - self.flow_lpm) * blend(lag);
        }
        self.volume_liters += flow_lpm * elapsed_seconds / 60.0;
        self.average_flow_lpm += (flow_lpm - self.average_flow_lpm) * blend(AVERAGE_WINDOW_S);
        self.unix_time = unix_time;
    }

    fn registers(&self) -> [u16; reg::COUNT] {
        let mut registers = [0; reg::COUNT];
        registers[reg::ADDRESS] = u16::from(self.unit_id);
        write_u32(&mut registers, reg::BAUD_RATE, BAUD_RATE);
        write_u32(&mut registers, reg::PRODUCT_INFO, PRODUCT_INFO);
        write_u32(&mut registers, reg::HARDWARE_INFO, HARDWARE_INFO);
        write_u32(&mut registers, reg::SOFTWARE_INFO, SOFTWARE_INFO);
        let counted = (self.volume_liters / PULSE_LITERS).floor() * PULSE_LITERS;
        let volume = |scale| scaled_u32(counted, scale, MAX_TOTAL_VALUE);
        write_u32(&mut registers, reg::MEASURED_VALUE, volume(MEASURED_SCALE));
        write_u32(&mut registers, reg::TOTAL, volume(TOTAL_SCALE));
        let flow = |lpm| scaled_u32(lpm, FLOW_SCALE, MAX_FLOW_VALUE);
        write_u32(
            &mut registers,
            reg::AVERAGE_FLOW,
            flow(self.average_flow_lpm),
        );
        registers[reg::UNIT] = UNIT_LITERS;
        registers[reg::COEFFICIENT] = COEFFICIENT;
        registers[reg::CORRECTION_PULSE] = CORRECTION_PULSE;
        write_u32(&mut registers, reg::TIMESTAMP, self.unix_time);
        write_u32(&mut registers, reg::INSTANTANEOUS_FLOW, flow(self.flow_lpm));
        registers[reg::TIME_UNIT] = TIME_UNIT_MINUTE;
        registers
    }
}

impl Device for K24Meter {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        if let Some(left) = self.unanswered_reads.get().checked_sub(1) {
            self.unanswered_reads.set(left);
            return Err(Exception::NoReply);
        }
        if quantity > MAX_READ {
            return Err(Exception::NoReply);
        }
        read_range(&self.registers(), address, quantity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter() -> K24Meter {
        K24Meter::new(5)
    }

    fn read(meter: &K24Meter, address: usize, quantity: u16) -> Vec<u16> {
        meter.read_holding(address as u16, quantity).unwrap()
    }

    fn snapshot(meter: &K24Meter) -> Snapshot {
        let read = |range: RegisterRange| read(meter, range.address.into(), range.count);
        Snapshot::decode(&read(INFO_RANGE), &read(INSTANTANEOUS_FLOW_RANGE)).unwrap()
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-3, "{actual} != {expected}");
    }

    #[test]
    fn bench_display_lags_then_catches_up_without_changing_pulse_volume() {
        let mut bench = meter();
        bench.use_calibration_readout();
        let mut nominal = meter();
        for (flow, seconds) in [(12.0, 6), (12.0, 7), (8.0, 1), (0.0, 1)] {
            let before = nominal.unix_time;
            bench.step(flow, f64::from(seconds), before + seconds);
            nominal.step(flow, f64::from(seconds), before + seconds);
            let indicated = snapshot(&bench);
            let reference = snapshot(&nominal);
            assert_eq!(indicated.measured_liters, reference.measured_liters);
            if flow == 12.0 {
                assert!(indicated.flow_lpm < reference.flow_lpm);
            } else if flow > 0.0 {
                assert!((flow - indicated.flow_lpm).abs() < 0.05);
            } else {
                assert_eq!(indicated.flow_lpm, 0.0);
            }
        }
    }

    #[test]
    fn registers_use_the_bench_encodings() {
        let mut meter = meter();
        meter.step(2.27, 60.0, 1_700_000_000);
        assert_eq!(read(&meter, reg::ADDRESS, 1), [5]);
        assert_eq!(read(&meter, reg::BAUD_RATE, 2), [0, 9600]);
        assert_eq!(read(&meter, reg::UNIT, 1), [3]);
        // 2.27 L/min for a minute is 2.27 L, or 732 whole pulses: 2.269 L in the measured
        // value's three decimals, 2.27 L in the total's two, and nothing in the shift total.
        assert_eq!(read(&meter, reg::MEASURED_VALUE, 2), [0, 2269]);
        assert_eq!(read(&meter, reg::SHIFT_TOTAL, 2), [0, 0]);
        assert_eq!(read(&meter, reg::TOTAL, 2), [0, 227]);
        assert_eq!(
            read(&meter, reg::INSTANTANEOUS_FLOW, 3),
            [0, 227, TIME_UNIT_MINUTE]
        );
        assert_eq!(
            read(&meter, reg::TIMESTAMP, 2),
            [(1_700_000_000_u32 >> 16) as u16, 1_700_000_000_u32 as u16]
        );
    }

    #[test]
    fn flow_reads_decode_to_litres_per_minute_only_in_the_checked_time_unit() {
        // The bench meter with the valve fully open.
        assert_eq!(decode_flow_lpm(&[0, 1250, TIME_UNIT_MINUTE]), Ok(12.5));
        assert_eq!(
            decode_flow_lpm(&[0, 1250, 0]),
            Err(DecodeError::UnverifiedTimeUnit(0))
        );
        assert_eq!(
            decode_flow_lpm(&[0, 227]),
            Err(DecodeError::WrongLength {
                expected: 3,
                got: 2
            })
        );
        let mut meter = meter();
        meter.step(12.34, 60.0, 0);
        let range = INSTANTANEOUS_FLOW_RANGE;
        let registers = meter.read_holding(range.address, range.count).unwrap();
        assert_close(decode_flow_lpm(&registers).unwrap(), 12.34);
    }

    #[test]
    fn a_dropout_stops_the_counts_but_not_the_clock() {
        let mut meter = meter();
        meter.step(6.0, 60.0, 100);
        meter.drop_out(30.0);
        meter.step(6.0, 30.0, 130);
        let dropped = snapshot(&meter);
        assert_eq!((dropped.flow_lpm, dropped.timestamp), (0.0, 130));
        meter.step(6.0, 60.0, 190);
        let recovered = snapshot(&meter);
        assert!(recovered.flow_lpm > 0.0);
        assert_close(recovered.total_liters - dropped.total_liters, 6.0);
        assert_close(dropped.total_liters, 6.0);
    }

    #[test]
    fn snapshot_decodes_both_reads() {
        let mut meter = meter();
        meter.step(2.27, 60.0, 1_700_000_000);
        let snapshot = snapshot(&meter);
        assert_eq!(
            (snapshot.address, snapshot.baud_rate, snapshot.unit),
            (5, 9600, 3)
        );
        assert_eq!(snapshot.product_info, PRODUCT_INFO);
        assert_eq!(
            (snapshot.measured_liters, snapshot.total_liters),
            (2.269, 2.27)
        );
        assert_eq!(snapshot.shift_total, 0);
        assert_close(snapshot.flow_lpm, 2.27);
        assert_eq!(snapshot.timestamp, 1_700_000_000);
        assert_eq!(
            Snapshot::decode(&[0; 22], &[0, 0, 1]),
            Err(DecodeError::WrongLength {
                expected: 23,
                got: 22
            })
        );
        assert_eq!(
            Snapshot::decode(&[0; 23], &[0, 0, 0]),
            Err(DecodeError::UnverifiedTimeUnit(0))
        );
    }

    #[test]
    fn snapshot_decodes_the_bench_meter() {
        // Between an earlier read, with a measured value of 18 and a total of 1250, and this
        // one, the measured value and the total both rose by 21.11 L.
        let info = [
            51, 0, 9600, 276, 11265, 276, 772, 7169, 5376, 0, 21127, 0, 0, 0, 3361, 0, 0, 0, 3,
            1000, 10000, 27171, 6663,
        ];
        let snapshot = Snapshot::decode(&info, &[0, 0, 1]).unwrap();
        assert_eq!((snapshot.address, snapshot.baud_rate), (51, 9600));
        assert_eq!(
            [
                snapshot.product_info,
                snapshot.hardware_info,
                snapshot.software_info
            ],
            [PRODUCT_INFO, HARDWARE_INFO, SOFTWARE_INFO]
        );
        assert_eq!(
            (snapshot.measured_liters, snapshot.total_liters),
            (21.127, 33.61)
        );
        assert_eq!(snapshot.correction_pulse, 10000);
        assert_eq!(snapshot.timestamp, 1_780_685_319);
        assert_eq!(snapshot.flow_lpm, 0.0);
    }

    #[test]
    fn flow_lags_the_counted_volume_until_the_flow_stops() {
        let mut trickle = meter();
        // 0.06 L/min fills a pulse in 3.1 s.
        trickle.step(0.06, 3.0, 0);
        assert_eq!(snapshot(&trickle).measured_liters, 0.0);
        trickle.step(0.06, 1.0, 0);
        assert_eq!(snapshot(&trickle).measured_liters, 0.003);

        let mut meter = meter();
        meter.step(6.0, FLOW_LAG_S, 0);
        let opened = snapshot(&meter);
        // 0.6 L has passed, 193 whole pulses, while the reading has crept to 63 % of 6 L/min.
        assert_eq!(opened.measured_liters, 0.598);
        assert_eq!(opened.flow_lpm, 3.79);
        meter.step(6.0, 10.0 * FLOW_LAG_S, 0);
        assert_eq!(snapshot(&meter).flow_lpm, 6.0);
        meter.step(3.0, FLOW_LAG_S, 0);
        assert_eq!(snapshot(&meter).flow_lpm, 4.1);
        meter.step(0.0, 0.05, 0);
        assert_eq!(snapshot(&meter).flow_lpm, 0.0);
    }

    #[test]
    fn average_flow_follows_a_one_minute_window() {
        let mut meter = meter();
        for _ in 0..60 {
            meter.step(10.0, 1.0, 0);
        }
        let average = snapshot(&meter).average_flow;
        assert!((600..650).contains(&average), "average was {average}");
        for _ in 0..600 {
            meter.step(10.0, 1.0, 0);
        }
        assert_eq!(snapshot(&meter).average_flow, 1000);
    }

    #[test]
    fn long_reads_get_no_reply_and_out_of_range_requests_are_rejected() {
        let mut meter = meter();
        assert_eq!(meter.read_holding(0, MAX_READ).map(|r| r.len()), Ok(25));
        assert_eq!(meter.read_holding(0, MAX_READ + 1), Err(Exception::NoReply));
        assert_eq!(
            meter.read_holding(reg::COUNT as u16 - 1, 2),
            Err(Exception::IllegalDataAddress)
        );
        assert_eq!(
            meter.write_registers(reg::ADDRESS as u16, &[7]),
            Err(Exception::IllegalFunction)
        );
        assert_eq!(meter.read_input(0, 1), Err(Exception::IllegalFunction));
    }
}
