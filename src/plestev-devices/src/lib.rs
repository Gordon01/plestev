//! Transport-independent models of the Modbus devices on the plestev bus.
//!
//! The crate knows register maps, encodings and unit-ID assignments, and the serial gateway's
//! management packets, and nothing about sockets or Modbus framing. The simulator serves these
//! devices; the controller's client uses the same constants and decoders to talk to them.

pub mod a20;
pub mod bus;
pub mod curve;
pub mod gateway;
pub mod k24;
pub mod sbwr;
pub mod words;

use thiserror::Error;

/// A block of consecutive registers a client reads in one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterRange {
    pub address: u16,
    pub count: u16,
}

/// How a device answers a request it does not carry out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum Exception {
    #[error("illegal function")]
    IllegalFunction,
    #[error("illegal data address")]
    IllegalDataAddress,
    #[error("illegal data value")]
    IllegalDataValue,
    /// Not a Modbus exception: the device drops the request and the client times out, as the
    /// hardware does for some requests.
    #[error("no reply")]
    NoReply,
}

/// A Modbus slave. Unsupported functions answer [`Exception::IllegalFunction`].
pub trait Device {
    fn read_holding(&self, _address: u16, _quantity: u16) -> Result<Vec<u16>, Exception> {
        Err(Exception::IllegalFunction)
    }

    fn read_input(&self, _address: u16, _quantity: u16) -> Result<Vec<u16>, Exception> {
        Err(Exception::IllegalFunction)
    }

    /// Function 16.
    fn write_registers(&mut self, _address: u16, _values: &[u16]) -> Result<(), Exception> {
        Err(Exception::IllegalFunction)
    }

    /// Function 6.
    fn write_register(&mut self, address: u16, value: u16) -> Result<(), Exception> {
        self.write_registers(address, &[value])
    }
}

pub fn read_range(registers: &[u16], address: u16, quantity: u16) -> Result<Vec<u16>, Exception> {
    let start = usize::from(address);
    let end = start + usize::from(quantity);
    if quantity == 0 {
        return Err(Exception::IllegalDataAddress);
    }
    registers
        .get(start..end)
        .map(<[u16]>::to_vec)
        .ok_or(Exception::IllegalDataAddress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_range_rejects_empty_and_out_of_bounds_requests() {
        let registers = [1, 2, 3];
        assert_eq!(read_range(&registers, 1, 2), Ok(vec![2, 3]));
        assert_eq!(
            read_range(&registers, 1, 0),
            Err(Exception::IllegalDataAddress)
        );
        assert_eq!(
            read_range(&registers, 2, 2),
            Err(Exception::IllegalDataAddress)
        );
        assert_eq!(
            read_range(&registers, u16::MAX, u16::MAX),
            Err(Exception::IllegalDataAddress)
        );
    }
}
