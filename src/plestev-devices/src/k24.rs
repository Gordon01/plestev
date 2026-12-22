//! K24 micro gear flowmeter (Modbus RTU registers, see `datasheets/K24 Modbus Protocol.pdf`).
//!
//! Only the read side of the map is modelled; the meter rejects writes.

use crate::{
    Device, Exception,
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
    pub const COUNT: usize = 0x1a;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterRange {
    pub address: u16,
    pub count: u16,
}

/// Where a client reads the instantaneous flow rate.
pub const INSTANTANEOUS_FLOW_RANGE: RegisterRange = RegisterRange {
    address: reg::INSTANTANEOUS_FLOW as u16,
    count: 2,
};

const FLOW_SCALE: f64 = 100.0;
const TOTAL_SCALE: f64 = 1000.0;
const MAX_FLOW_VALUE: u32 = 999_999_999;
const MAX_TOTAL_VALUE: u32 = 999_999_999;
const AVERAGE_WINDOW_S: f64 = 60.0;

const BAUD_RATE: u32 = 9600;
const PRODUCT_INFO: u32 = 0x0114_2c01;
const HARDWARE_INFO: u32 = 0x0114_0304;
const SOFTWARE_INFO: u32 = 0x2c01_1500;
const UNIT_LITERS: u16 = 3;
const COEFFICIENT: u16 = 1000;
const CORRECTION_PULSE: u16 = 5000;

/// Decodes an instantaneous flow read (`INSTANTANEOUS_FLOW_RANGE`) into litres per minute.
pub fn decode_flow_lpm(registers: &[u16]) -> Option<f64> {
    let words = <[u16; 2]>::try_from(registers).ok()?;
    Some(f64::from(read_u32(words)) / FLOW_SCALE)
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
        write_u32(
            &mut registers,
            reg::AVERAGE_FLOW,
            scaled_u32(self.average_flow_lpm, FLOW_SCALE, MAX_FLOW_VALUE),
        );
        registers[reg::UNIT] = UNIT_LITERS;
        registers[reg::COEFFICIENT] = COEFFICIENT;
        registers[reg::CORRECTION_PULSE] = CORRECTION_PULSE;
        write_u32(&mut registers, reg::TIMESTAMP, self.unix_time);
        write_u32(
            &mut registers,
            reg::INSTANTANEOUS_FLOW,
            scaled_u32(self.flow_lpm, FLOW_SCALE, MAX_FLOW_VALUE),
        );
        registers
    }
}

impl Device for K24Meter {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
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
        assert_eq!(read(&meter, reg::INSTANTANEOUS_FLOW, 2), [0, 227]);
        assert_eq!(
            read(&meter, reg::TIMESTAMP, 2),
            [(1_700_000_000_u32 >> 16) as u16, 1_700_000_000_u32 as u16]
        );
    }

    #[test]
    fn flow_reads_decode_to_litres_per_minute() {
        let mut meter = meter();
        meter.step(12.34, 1.0, 0);
        let range = INSTANTANEOUS_FLOW_RANGE;
        let registers = meter.read_holding(range.address, range.count).unwrap();
        assert_eq!(decode_flow_lpm(&registers), Some(12.34));
        assert_eq!(decode_flow_lpm(&registers[..1]), None);
    }

    #[test]
    fn average_flow_follows_a_one_minute_window() {
        let mut meter = meter();
        for _ in 0..60 {
            meter.step(10.0, 1.0, 0);
        }
        let average = read(&meter, reg::AVERAGE_FLOW, 2)[1];
        assert!((600..650).contains(&average), "average was {average}");
        for _ in 0..600 {
            meter.step(10.0, 1.0, 0);
        }
        assert_eq!(read(&meter, reg::AVERAGE_FLOW, 2)[1], 1000);
    }

    #[test]
    fn out_of_range_reads_and_writes_are_rejected() {
        let mut meter = meter();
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
