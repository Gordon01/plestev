//! Serial gateways between Plestev's Modbus TCP client and the RS-485 field bus, and how each
//! model is set up: the Waveshare over its UDP management port (see `docs/gateway/`), the
//! USR-DR134 over its web interface (see `docs/dr134/`). The types here are shared by the
//! models.

use std::fmt;

use thiserror::Error;

/// A name that is not one of an enum's choices.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{given:?} is not one of {}", expected.join(", "))]
pub struct UnknownChoice {
    pub given: String,
    pub expected: Vec<&'static str>,
}

/// Enums with the code a gateway stores for each variant and the lowercase name used on the
/// command line and in the configuration.
macro_rules! named {
    (
        $(#[$meta:meta])*
        $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident = $code:literal => $text:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($(#[$variant_meta])* $variant),+ }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            pub fn code(self) -> u8 {
                match self { $(Self::$variant => $code),+ }
            }

            pub fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.name())
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::gateway::UnknownChoice;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::ALL.iter().copied().find(|value| value.name() == text).ok_or_else(|| {
                    $crate::gateway::UnknownChoice {
                        given: text.to_owned(),
                        expected: Self::ALL.iter().map(|value| value.name()).collect(),
                    }
                })
            }
        }
    };
}

/// 5 to 8 data bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataBits(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("data bits must be between 5 and 8, not {0}")]
pub struct InvalidDataBits(pub u8);

impl TryFrom<u8> for DataBits {
    type Error = InvalidDataBits;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        (5..=8)
            .contains(&bits)
            .then_some(Self(bits))
            .ok_or(InvalidDataBits(bits))
    }
}

impl DataBits {
    pub fn get(self) -> u8 {
        self.0
    }
}

impl fmt::Display for DataBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopBits {
    One,
    Two,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("stop bits must be 1 or 2, not {0}")]
pub struct InvalidStopBits(pub u8);

impl TryFrom<u8> for StopBits {
    type Error = InvalidStopBits;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        match bits {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            _ => Err(InvalidStopBits(bits)),
        }
    }
}

impl fmt::Display for StopBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::One => "1",
            Self::Two => "2",
        })
    }
}

/// Six bytes written as twelve hex digits, optionally separated by `-` or `:`, as device IDs
/// and MAC addresses are.
fn six_bytes(text: &str) -> Option<[u8; 6]> {
    let digits: Vec<u8> = text
        .chars()
        .filter(|c| !matches!(c, '-' | ':'))
        .map(|c| c.to_digit(16).map(|digit| digit as u8))
        .collect::<Option<_>>()?;
    let (pairs, []) = digits.as_chunks::<2>() else {
        return None;
    };
    let pairs: &[[u8; 2]; 6] = pairs.try_into().ok()?;
    Some(pairs.map(|[high, low]| high << 4 | low))
}

pub mod dr134;
pub mod waveshare;
