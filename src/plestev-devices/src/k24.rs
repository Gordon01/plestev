//! K24 micro gear flowmeter (Modbus RTU registers, see `docs/k24/K24 Modbus Protocol.pdf`).
//!
//! Only the read side of the map is modelled: the simulated meter rejects writes, while real
//! meters accept them on the R/W registers. Like the meter on the bench, it reports flow per
//! hour and does not answer reads of more than [`MAX_READ`] registers.

use thiserror::Error;

use crate::{
    Device, Exception, RegisterRange,
    bus::FlowmeterId,
    read_range,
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
    /// A [`super::TimeUnit`] code for both flow rates.
    pub const TIME_UNIT: usize = 0x19;
    pub const COUNT: usize = 0x1a;
}

/// What both flow rates are per.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeUnit {
    Minute,
    Hour,
}

impl TimeUnit {
    pub fn code(self) -> u16 {
        match self {
            Self::Minute => 0,
            Self::Hour => 1,
        }
    }

    pub fn from_code(code: u16) -> Result<Self, DecodeError> {
        match code {
            0 => Ok(Self::Minute),
            1 => Ok(Self::Hour),
            _ => Err(DecodeError::UndocumentedTimeUnit(code)),
        }
    }

    fn minutes(self) -> f64 {
        match self {
            Self::Minute => 1.0,
            Self::Hour => 60.0,
        }
    }
}

/// Why registers read from a meter do not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("expected {expected} registers, got {got}")]
    WrongLength { expected: usize, got: usize },
    #[error("undocumented time unit {0}")]
    UndocumentedTimeUnit(u16),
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

/// Every modelled register of one meter, decoded. Totals assume the litre unit (code 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub address: u16,
    pub baud_rate: u32,
    pub product_info: u32,
    pub hardware_info: u32,
    pub software_info: u32,
    pub measured_liters: f64,
    pub shift_total_liters: f64,
    pub total_liters: f64,
    pub average_flow_lpm: f64,
    pub unit: u16,
    pub coefficient: u16,
    pub correction_pulse: u16,
    pub timestamp: u32,
    pub flow_lpm: f64,
    pub time_unit: TimeUnit,
}

impl Snapshot {
    /// Decodes an [`INFO_RANGE`] read and an [`INSTANTANEOUS_FLOW_RANGE`] read.
    pub fn decode(info: &[u16], flow: &[u16]) -> Result<Self, DecodeError> {
        let info: [u16; reg::INSTANTANEOUS_FLOW] = expect_len(info)?;
        let flow: [u16; reg::COUNT - reg::INSTANTANEOUS_FLOW] = expect_len(flow)?;
        let registers = [&info[..], &flow[..]].concat();
        let time_unit = TimeUnit::from_code(registers[reg::TIME_UNIT])?;
        let minutes_per_unit = time_unit.minutes();
        let u32_at = |address: usize| read_u32([registers[address], registers[address + 1]]);
        let liters = |address| f64::from(u32_at(address)) / TOTAL_SCALE;
        let lpm = |address| f64::from(u32_at(address)) / FLOW_SCALE / minutes_per_unit;
        Ok(Self {
            address: registers[reg::ADDRESS],
            baud_rate: u32_at(reg::BAUD_RATE),
            product_info: u32_at(reg::PRODUCT_INFO),
            hardware_info: u32_at(reg::HARDWARE_INFO),
            software_info: u32_at(reg::SOFTWARE_INFO),
            measured_liters: liters(reg::MEASURED_VALUE),
            shift_total_liters: liters(reg::SHIFT_TOTAL),
            total_liters: liters(reg::TOTAL),
            average_flow_lpm: lpm(reg::AVERAGE_FLOW),
            unit: registers[reg::UNIT],
            coefficient: registers[reg::COEFFICIENT],
            correction_pulse: registers[reg::CORRECTION_PULSE],
            timestamp: u32_at(reg::TIMESTAMP),
            flow_lpm: lpm(reg::INSTANTANEOUS_FLOW),
            time_unit,
        })
    }
}

const FLOW_SCALE: f64 = 100.0;
const TOTAL_SCALE: f64 = 1000.0;
const MAX_FLOW_VALUE: u32 = 999_999_999;
const MAX_TOTAL_VALUE: u32 = 999_999_999;
const AVERAGE_WINDOW_S: f64 = 60.0;

const BAUD_RATE: u32 = 9600;
const PRODUCT_INFO: u32 = 0x0114_2c01;
const HARDWARE_INFO: u32 = 0x0114_0304;
const SOFTWARE_INFO: u32 = 0x1c01_1500;
/// Unit code required to interpret the volume registers as litres.
pub const UNIT_LITERS: u16 = 3;
const COEFFICIENT: u16 = 1000;
const CORRECTION_PULSE: u16 = 5000;
const TIME_UNIT: TimeUnit = TimeUnit::Hour;

/// Decodes an [`INSTANTANEOUS_FLOW_RANGE`] read into litres per minute.
pub fn decode_flow_lpm(registers: &[u16]) -> Result<f64, DecodeError> {
    let [high, low, time_unit] = expect_len(registers)?;
    let minutes = TimeUnit::from_code(time_unit)?.minutes();
    Ok(f64::from(read_u32([high, low])) / FLOW_SCALE / minutes)
}

/// An ideal K24: no sensor error, and no shift reset, so shift accumulation and the measured
/// value equal the total.
#[derive(Clone, Copy, Debug)]
pub struct K24Meter {
    unit_id: u8,
    flow_lpm: f64,
    average_flow_lpm: f64,
    total_liters: f64,
    unix_time: u32,
}

impl K24Meter {
    pub fn new(id: FlowmeterId) -> Self {
        Self {
            unit_id: id.unit_id(),
            flow_lpm: 0.0,
            average_flow_lpm: 0.0,
            total_liters: 0.0,
            unix_time: 0,
        }
    }

    pub fn step(&mut self, flow_lpm: f64, elapsed_seconds: f64, unix_time: u32) {
        self.flow_lpm = flow_lpm;
        self.total_liters += flow_lpm * elapsed_seconds / 60.0;
        let blend = 1.0 - (-elapsed_seconds / AVERAGE_WINDOW_S).exp();
        self.average_flow_lpm += (flow_lpm - self.average_flow_lpm) * blend;
        self.unix_time = unix_time;
    }

    pub fn flow_lpm(&self) -> f64 {
        self.flow_lpm
    }

    fn registers(&self) -> [u16; reg::COUNT] {
        let mut registers = [0; reg::COUNT];
        registers[reg::ADDRESS] = u16::from(self.unit_id);
        write_u32(&mut registers, reg::BAUD_RATE, BAUD_RATE);
        write_u32(&mut registers, reg::PRODUCT_INFO, PRODUCT_INFO);
        write_u32(&mut registers, reg::HARDWARE_INFO, HARDWARE_INFO);
        write_u32(&mut registers, reg::SOFTWARE_INFO, SOFTWARE_INFO);
        let total = scaled_u32(self.total_liters, TOTAL_SCALE, MAX_TOTAL_VALUE);
        for address in [reg::MEASURED_VALUE, reg::SHIFT_TOTAL, reg::TOTAL] {
            write_u32(&mut registers, address, total);
        }
        let flow = |lpm: f64| scaled_u32(lpm * TIME_UNIT.minutes(), FLOW_SCALE, MAX_FLOW_VALUE);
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
        registers[reg::TIME_UNIT] = TIME_UNIT.code();
        registers
    }
}

impl Device for K24Meter {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        if quantity > MAX_READ {
            return Err(Exception::NoReply);
        }
        read_range(&self.registers(), address, quantity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Branch;

    fn meter() -> K24Meter {
        K24Meter::new(FlowmeterId::new(1, Branch::Cold).unwrap())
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
    fn registers_use_the_datasheet_encodings() {
        let mut meter = meter();
        meter.step(2.27, 30.0, 1_700_000_000);
        assert_eq!(read(&meter, reg::ADDRESS, 1), [5]);
        assert_eq!(read(&meter, reg::BAUD_RATE, 2), [0, 9600]);
        assert_eq!(read(&meter, reg::UNIT, 1), [3]);
        // 2.27 L/min for 30 s is 1.135 L, three decimals.
        for address in [reg::MEASURED_VALUE, reg::SHIFT_TOTAL, reg::TOTAL] {
            assert_eq!(read(&meter, address, 2), [0, 1135]);
        }
        // 2.27 L/min is 136.2 L/h, two decimals.
        assert_eq!(
            read(&meter, reg::INSTANTANEOUS_FLOW, 3),
            [0, 13620, TimeUnit::Hour.code()]
        );
        assert_eq!(
            read(&meter, reg::TIMESTAMP, 2),
            [(1_700_000_000_u32 >> 16) as u16, 1_700_000_000_u32 as u16]
        );
    }

    #[test]
    fn flow_reads_decode_to_litres_per_minute_in_either_time_unit() {
        // The datasheet example, 0x000000E3, is 2.27 per time unit.
        assert_eq!(decode_flow_lpm(&[0, 227, 0]), Ok(2.27));
        assert_close(decode_flow_lpm(&[0, 13620, 1]).unwrap(), 2.27);
        assert_eq!(
            decode_flow_lpm(&[0, 227, 2]),
            Err(DecodeError::UndocumentedTimeUnit(2))
        );
        assert_eq!(
            decode_flow_lpm(&[0, 227]),
            Err(DecodeError::WrongLength {
                expected: 3,
                got: 2
            })
        );
        let mut meter = meter();
        meter.step(12.34, 1.0, 0);
        let range = INSTANTANEOUS_FLOW_RANGE;
        let registers = meter.read_holding(range.address, range.count).unwrap();
        assert_close(decode_flow_lpm(&registers).unwrap(), 12.34);
    }

    #[test]
    fn snapshot_decodes_both_reads() {
        let mut meter = meter();
        meter.step(2.27, 30.0, 1_700_000_000);
        let snapshot = snapshot(&meter);
        assert_eq!(
            (snapshot.address, snapshot.baud_rate, snapshot.unit),
            (5, 9600, 3)
        );
        assert_eq!(snapshot.product_info, PRODUCT_INFO);
        assert_eq!(snapshot.total_liters, 1.135);
        assert_close(snapshot.flow_lpm, 2.27);
        assert_eq!(snapshot.timestamp, 1_700_000_000);
        assert_eq!(snapshot.time_unit, TimeUnit::Hour);
        assert_eq!(
            Snapshot::decode(&[0; 22], &[0, 0, 1]),
            Err(DecodeError::WrongLength {
                expected: 23,
                got: 22
            })
        );
        assert_eq!(
            Snapshot::decode(&[0; 23], &[0, 0, 2]),
            Err(DecodeError::UndocumentedTimeUnit(2))
        );
    }

    #[test]
    fn snapshot_decodes_the_bench_meter() {
        let info = [
            51, 0, 9600, 276, 11265, 276, 772, 7169, 5376, 0, 0, 0, 0, 0, 1248, 0, 0, 0, 3, 1000,
            10000, 27170, 20693,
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
        assert_eq!(snapshot.total_liters, 1.248);
        assert_eq!(snapshot.correction_pulse, 10000);
        assert_eq!(snapshot.flow_lpm, 0.0);
    }

    #[test]
    fn average_flow_follows_a_one_minute_window() {
        let mut meter = meter();
        for _ in 0..60 {
            meter.step(10.0, 1.0, 0);
        }
        let average = snapshot(&meter).average_flow_lpm;
        assert!((6.0..6.5).contains(&average), "average was {average}");
        for _ in 0..600 {
            meter.step(10.0, 1.0, 0);
        }
        assert_close(snapshot(&meter).average_flow_lpm, 10.0);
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
