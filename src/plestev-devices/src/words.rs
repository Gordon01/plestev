//! 32-bit values spread over two big-endian 16-bit registers.

pub fn write_u32(registers: &mut [u16], address: usize, value: u32) {
    let [a, b, c, d] = value.to_be_bytes();
    registers[address] = u16::from_be_bytes([a, b]);
    registers[address + 1] = u16::from_be_bytes([c, d]);
}

pub fn read_u32(registers: [u16; 2]) -> u32 {
    (u32::from(registers[0]) << 16) | u32::from(registers[1])
}

/// Rounds `value * scale` into a register-sized fixed-point value, saturating at `max`.
pub fn scaled_u32(value: f64, scale: f64, max: u32) -> u32 {
    (value * scale).round().clamp(0.0, f64::from(max)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_big_endian_and_round_trip() {
        let mut registers = [0; 4];
        write_u32(&mut registers, 1, 0x0001_00e3);
        assert_eq!(registers, [0, 1, 0xe3, 0]);
        assert_eq!(read_u32([registers[1], registers[2]]), 0x0001_00e3);
    }

    #[test]
    fn scaling_rounds_and_saturates() {
        assert_eq!(scaled_u32(2.27, 100.0, 1000), 227);
        assert_eq!(scaled_u32(-1.0, 100.0, 1000), 0);
        assert_eq!(scaled_u32(1e12, 100.0, 1000), 1000);
    }
}
