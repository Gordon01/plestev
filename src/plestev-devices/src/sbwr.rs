//! SBWR temperature probe (Modbus RTU, see `docs/sbwr/README.md`).
//!
//! The probe's only document is a protocol sheet for the vendor's combined temperature and
//! pressure transmitter, and its register map does not match the probe. The code follows the
//! bench probe:
//! - The temperature is at [`reg::TEMPERATURE`] in 0.1 °C, where the sheet puts pressure, and
//!   [`reg::DECIMALS`] reads 1. Other decimal settings are rejected until one has been seen.
//! - It serves only `0x0000-0x000f`. A read reaching past that, including the sheet's parity
//!   register `0x0025`, gets [`Exception::IllegalDataValue`], and function 04 gets
//!   [`Exception::IllegalFunction`].
//! - The sensor is a Pt1000 element. [`reg::NOMINAL_RESISTANCE`] reads 1000 Ω,
//!   [`reg::RESISTANCE`] the element's resistance in whole ohms, truncated, and
//!   [`reg::RESISTANCE_COUNTS`] the resistance times [`reg::COUNTS_PER_KILOHM`]` / 1000`, 4.923
//!   counts per ohm. The temperature follows from the resistance by the IEC 60751 curve, within
//!   one 0.1 °C step. `0x000b` reads a constant 6816 of unknown meaning.
//!
//! Address and baud writes follow the sheet and have not been tried on the probe: function 06
//! only, and the reply comes at the old address and baud rate.

use thiserror::Error;

use crate::{Device, Exception, RegisterRange};

/// Register addresses.
pub mod reg {
    pub const ADDRESS: usize = 0x00;
    pub const BAUD: usize = 0x01;
    /// Decimal places of the temperature; see [`super::TEMPERATURE_DECIMALS`].
    pub const DECIMALS: usize = 0x03;
    pub const TEMPERATURE: usize = 0x04;
    /// The element's resistance at 0 °C in ohms.
    pub const NOMINAL_RESISTANCE: usize = 0x06;
    /// The element's resistance in whole ohms, truncated.
    pub const RESISTANCE: usize = 0x07;
    /// The element's resistance in counts of [`COUNTS_PER_KILOHM`]` / 1000` per ohm.
    pub const RESISTANCE_COUNTS: usize = 0x09;
    pub const COUNTS_PER_KILOHM: usize = 0x0a;
    pub const COUNT: usize = 0x10;
}

/// Every register the probe serves, in one read.
pub const REGISTERS: RegisterRange = RegisterRange {
    address: 0,
    count: reg::COUNT as u16,
};

/// The decimal setting under which the bench probe's temperature counts 0.1 °C.
pub const TEMPERATURE_DECIMALS: u16 = 1;

/// A serial rate the probe supports, with the sheet's codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Baud {
    B1200,
    B2400,
    B4800,
    B9600,
    B19200,
    B38400,
}

impl Baud {
    const ALL: [Self; 6] = [
        Self::B1200,
        Self::B2400,
        Self::B4800,
        Self::B9600,
        Self::B19200,
        Self::B38400,
    ];

    pub fn code(self) -> u16 {
        self as u16
    }

    pub fn bits_per_second(self) -> u32 {
        1200 << self.code()
    }
}

impl TryFrom<u16> for Baud {
    type Error = DecodeError;

    fn try_from(code: u16) -> Result<Self, DecodeError> {
        Self::ALL
            .get(usize::from(code))
            .copied()
            .ok_or(DecodeError::UnknownBaud(code))
    }
}

/// A probe address, 1–247.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address(u8);

impl Address {
    pub fn new(address: u8) -> Option<Self> {
        (1..=247).contains(&address).then_some(Self(address))
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

/// Why registers read from a probe do not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("expected {expected} registers, got {got}")]
    WrongLength { expected: usize, got: usize },
    #[error("unknown baud code {0}")]
    UnknownBaud(u16),
    #[error(
        "temperature with {0} decimal places has not been checked on a probe; only \
         {TEMPERATURE_DECIMALS} has"
    )]
    UnverifiedDecimals(u16),
}

/// One [`REGISTERS`] read, decoded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub address: u16,
    pub baud: Baud,
    pub temperature_c: f64,
    /// Every register as read, including those of unknown meaning.
    pub registers: [u16; reg::COUNT],
}

impl Snapshot {
    pub fn decode(registers: &[u16]) -> Result<Self, DecodeError> {
        let registers: [u16; reg::COUNT] =
            registers.try_into().map_err(|_| DecodeError::WrongLength {
                expected: reg::COUNT,
                got: registers.len(),
            })?;
        match registers[reg::DECIMALS] {
            TEMPERATURE_DECIMALS => {}
            decimals => return Err(DecodeError::UnverifiedDecimals(decimals)),
        }
        Ok(Self {
            address: registers[reg::ADDRESS],
            baud: Baud::try_from(registers[reg::BAUD])?,
            temperature_c: f64::from(registers[reg::TEMPERATURE] as i16) / TEMPERATURE_SCALE,
            registers,
        })
    }
}

/// Counts per °C.
const TEMPERATURE_SCALE: f64 = 10.0;

/// The bench probe's registers at 26.5 °C.
const BENCH_REGISTERS: [u16; reg::COUNT] = [
    30, 3, 0, 1, 265, 0, 1000, 1103, 0, 5431, 4923, 6816, 0, 0, 0, 0,
];

/// Resistance in ohms of the probe's Pt1000 element at a temperature, by the IEC 60751 curve
/// above 0 °C.
fn element_ohms(temperature_c: f64) -> f64 {
    const A: f64 = 3.9083e-3;
    const B: f64 = -5.775e-7;
    1000.0 * (1.0 + A * temperature_c + B * temperature_c * temperature_c)
}

/// A probe that answers like the bench probe, with its resistance registers following the
/// temperature.
#[derive(Clone, Copy, Debug)]
pub struct SbwrProbe {
    registers: [u16; reg::COUNT],
}

impl SbwrProbe {
    pub fn new(address: Address) -> Self {
        let mut registers = BENCH_REGISTERS;
        registers[reg::ADDRESS] = u16::from(address.get());
        Self { registers }
    }

    pub fn set_temperature_c(&mut self, temperature_c: f64) {
        let counts = (temperature_c * TEMPERATURE_SCALE)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        self.registers[reg::TEMPERATURE] = counts as u16;
        let ohms = element_ohms(temperature_c).clamp(0.0, f64::from(u16::MAX));
        let counts_per_ohm = f64::from(self.registers[reg::COUNTS_PER_KILOHM]) / 1000.0;
        self.registers[reg::RESISTANCE] = ohms as u16;
        self.registers[reg::RESISTANCE_COUNTS] =
            (ohms * counts_per_ohm).round().min(f64::from(u16::MAX)) as u16;
    }
}

impl Device for SbwrProbe {
    fn read_holding(&self, address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
        let start = usize::from(address);
        let end = start + usize::from(quantity);
        if quantity == 0 {
            return Err(Exception::IllegalDataValue);
        }
        self.registers
            .get(start..end)
            .map(<[u16]>::to_vec)
            .ok_or(Exception::IllegalDataValue)
    }

    fn write_register(&mut self, address: u16, value: u16) -> Result<(), Exception> {
        let valid = match usize::from(address) {
            reg::ADDRESS => u8::try_from(value).ok().and_then(Address::new).is_some(),
            reg::BAUD => Baud::try_from(value).is_ok(),
            _ => return Err(Exception::IllegalDataAddress),
        };
        if !valid {
            return Err(Exception::IllegalDataValue);
        }
        self.registers[usize::from(address)] = value;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> SbwrProbe {
        SbwrProbe::new(Address::new(30).unwrap())
    }

    fn snapshot(probe: &SbwrProbe) -> Snapshot {
        Snapshot::decode(
            &probe
                .read_holding(REGISTERS.address, REGISTERS.count)
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn snapshot_decodes_the_bench_probe() {
        let snapshot = Snapshot::decode(&BENCH_REGISTERS).unwrap();
        assert_eq!(
            (snapshot.address, snapshot.baud, snapshot.temperature_c),
            (30, Baud::B9600, 26.5)
        );
        assert_eq!(snapshot.baud.bits_per_second(), 9600);
        assert_eq!(snapshot.registers, BENCH_REGISTERS);
    }

    #[test]
    fn temperature_is_signed_and_follows_the_probe() {
        let mut probe = probe();
        probe.set_temperature_c(31.84);
        assert_eq!(snapshot(&probe).temperature_c, 31.8);
        probe.set_temperature_c(-4.5);
        assert_eq!(
            probe.read_holding(reg::TEMPERATURE as u16, 1),
            Ok(vec![0xffd3])
        );
        assert_eq!(snapshot(&probe).temperature_c, -4.5);
    }

    #[test]
    fn resistance_registers_follow_the_temperature_like_the_bench_probe() {
        let mut probe = probe();
        // Registers read together from the bench probe.
        for (temperature_c, ohms, counts) in [(26.5, 1103, 5431), (51.7, 1200, 5910)] {
            probe.set_temperature_c(temperature_c);
            let registers = snapshot(&probe).registers;
            assert_eq!(
                (
                    registers[reg::NOMINAL_RESISTANCE],
                    registers[reg::RESISTANCE],
                    registers[reg::RESISTANCE_COUNTS],
                    registers[reg::COUNTS_PER_KILOHM]
                ),
                (1000, ohms, counts, 4923),
                "{temperature_c} °C"
            );
        }
    }

    #[test]
    fn unexpected_reads_do_not_decode() {
        assert_eq!(
            Snapshot::decode(&BENCH_REGISTERS[..15]),
            Err(DecodeError::WrongLength {
                expected: 16,
                got: 15
            })
        );
        let mut registers = BENCH_REGISTERS;
        registers[reg::DECIMALS] = 2;
        assert_eq!(
            Snapshot::decode(&registers),
            Err(DecodeError::UnverifiedDecimals(2))
        );
        registers[reg::DECIMALS] = 1;
        registers[reg::BAUD] = 6;
        assert_eq!(
            Snapshot::decode(&registers),
            Err(DecodeError::UnknownBaud(6))
        );
    }

    #[test]
    fn reads_outside_the_served_registers_are_rejected_like_the_bench_probe() {
        let mut probe = probe();
        assert_eq!(probe.read_holding(0x0f, 1), Ok(vec![0]));
        for (address, quantity) in [(0, 17), (0x10, 1), (0x25, 1), (0, 0), (u16::MAX, u16::MAX)] {
            assert_eq!(
                probe.read_holding(address, quantity),
                Err(Exception::IllegalDataValue),
                "{address:#06x}+{quantity}"
            );
        }
        assert_eq!(probe.read_input(0, 1), Err(Exception::IllegalFunction));
        assert_eq!(
            probe.write_registers(reg::ADDRESS as u16, &[31]),
            Err(Exception::IllegalFunction)
        );
    }

    #[test]
    fn only_the_address_and_baud_rate_are_writable() {
        let mut probe = probe();
        probe.write_register(reg::ADDRESS as u16, 31).unwrap();
        probe
            .write_register(reg::BAUD as u16, Baud::B19200.code())
            .unwrap();
        let written = snapshot(&probe);
        assert_eq!((written.address, written.baud), (31, Baud::B19200));
        for (register, value) in [(reg::ADDRESS, 0), (reg::ADDRESS, 248), (reg::BAUD, 6)] {
            assert_eq!(
                probe.write_register(register as u16, value),
                Err(Exception::IllegalDataValue)
            );
        }
        assert_eq!(
            probe.write_register(reg::TEMPERATURE as u16, 0),
            Err(Exception::IllegalDataAddress)
        );
        assert_eq!(snapshot(&probe).address, 31);
    }
}
