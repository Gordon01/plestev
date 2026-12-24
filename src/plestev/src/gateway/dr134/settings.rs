//! The USR-DR134 settings plestev manages, as the command line and the configuration take
//! them, and what applying them to a gateway would change.

use std::num::NonZeroU16;

use clap::Args;
use plestev_devices::gateway::{
    DataBits, StopBits,
    dr134::{
        Baud, DEFAULT_PASSWORD, DEFAULT_USER, Mac, ModbusMode, Name, Parameters, Parity,
        PollTimeout,
    },
};
use serde::Deserialize;

use super::client::Gateway;
use crate::gateway::{Change, changes, checked, number, or_unknown, parsed};

/// A USR-DR134 to bring to its settings when the service starts.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// HOST or HOST:PORT of the web interface, which defaults to port 80.
    pub host: String,
    /// Refuse to write to a gateway with another MAC address.
    #[serde(default, deserialize_with = "parsed")]
    pub mac: Option<Mac>,
    #[serde(default = "default_user")]
    pub user: String,
    #[serde(default = "default_password")]
    pub password: String,
    #[serde(default)]
    pub settings: Settings,
}

fn default_user() -> String {
    DEFAULT_USER.to_owned()
}

fn default_password() -> String {
    DEFAULT_PASSWORD.to_owned()
}

/// The settings plestev manages. Network settings stay with the web interface, because a
/// wrong address would cut the gateway off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Name shown in the web interface: up to 14 letters, digits, spaces, '-', '_' or '.'.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub name: Option<Name>,
    /// TCP port for Modbus TCP clients.
    #[arg(long)]
    pub modbus_port: Option<NonZeroU16>,
    /// Serial baud rate, 600 to 230400.
    #[arg(long, value_parser = number::<u32, Baud>)]
    #[serde(deserialize_with = "checked::<_, u32, _>")]
    pub baud: Option<Baud>,
    /// none, even, odd, mark or space.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub parity: Option<Parity>,
    /// 5 to 8.
    #[arg(long, value_parser = number::<u8, DataBits>)]
    #[serde(deserialize_with = "checked::<_, u8, _>")]
    pub data_bits: Option<DataBits>,
    /// 1 or 2.
    #[arg(long, value_parser = number::<u8, StopBits>)]
    #[serde(deserialize_with = "checked::<_, u8, _>")]
    pub stop_bits: Option<StopBits>,
    /// What the gateway does with Modbus: off, simple, multi-host, custom-polling or
    /// light-edge.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub mode: Option<ModbusMode>,
    /// How long the gateway waits for a serial reply before it serves the next request; at
    /// least 50 ms.
    #[arg(long, value_parser = number::<u16, PollTimeout>)]
    #[serde(deserialize_with = "checked::<_, u16, _>")]
    pub poll_timeout_ms: Option<PollTimeout>,
    /// The gap the gateway leaves between serial requests.
    #[arg(long)]
    pub poll_interval_ms: Option<NonZeroU16>,
    /// Whether to answer a request the serial device leaves unanswered with a Modbus
    /// exception: true or false.
    #[arg(long)]
    pub abnormal_response: Option<bool>,
}

impl Settings {
    pub fn apply(&self, parameters: &mut Parameters) {
        if let Some(name) = &self.name {
            parameters.set_name(name);
        }
        if let Some(port) = self.modbus_port {
            parameters.set_local_port(port);
        }
        if let Some(baud) = self.baud {
            parameters.set_baud(baud);
        }
        if let Some(parity) = self.parity {
            parameters.set_parity(parity);
        }
        if let Some(bits) = self.data_bits {
            parameters.set_data_bits(bits);
        }
        if let Some(bits) = self.stop_bits {
            parameters.set_stop_bits(bits);
        }
        if let Some(mode) = self.mode {
            parameters.set_mode(mode);
        }
        if let Some(timeout) = self.poll_timeout_ms {
            parameters.set_poll_timeout(timeout);
        }
        if let Some(interval) = self.poll_interval_ms {
            parameters.set_poll_interval(interval);
        }
        if let Some(enabled) = self.abnormal_response {
            parameters.set_abnormal_response(enabled);
        }
    }

    /// Whether the gateway already has these settings.
    pub fn applied(&self, parameters: &Parameters) -> bool {
        let mut pending = parameters.clone();
        self.apply(&mut pending);
        pending == *parameters
    }
}

/// The pages to save on a gateway: its current ones with the settings applied.
#[derive(Debug)]
pub struct Plan {
    pub(super) gateway: Gateway,
    pub settings: Settings,
    pub current: Parameters,
    pub desired: Parameters,
}

impl Plan {
    pub fn is_noop(&self) -> bool {
        self.desired == self.current
    }

    pub fn changes(&self) -> Vec<Change> {
        changes(settings_of(&self.current), settings_of(&self.desired))
    }
}

/// Every managed setting by its configuration name, as the pages show it.
pub(super) fn settings_of(parameters: &Parameters) -> [(&'static str, String); 10] {
    [
        ("name", parameters.name().to_owned()),
        ("modbus_port", or_unknown(parameters.local_port())),
        ("baud", or_unknown(parameters.baud())),
        ("parity", or_unknown(parameters.parity())),
        ("data_bits", or_unknown(parameters.data_bits())),
        ("stop_bits", or_unknown(parameters.stop_bits())),
        ("mode", or_unknown(parameters.mode())),
        ("poll_timeout_ms", or_unknown(parameters.poll_timeout())),
        ("poll_interval_ms", or_unknown(parameters.poll_interval())),
        (
            "abnormal_response",
            or_unknown(parameters.abnormal_response()),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_lists_only_the_settings_it_changes() {
        let plan = |settings: Settings| {
            let current = Parameters::bench();
            let mut desired = current.clone();
            settings.apply(&mut desired);
            Plan {
                gateway: Gateway::new("192.0.2.1:80".parse().unwrap(), "admin", "secret"),
                settings,
                current,
                desired,
            }
        };
        let same = plan(Settings {
            mode: Some(ModbusMode::Simple),
            baud: Some(9600.try_into().unwrap()),
            ..Settings::default()
        });
        assert!(same.is_noop() && same.changes().is_empty());
        assert!(same.settings.applied(&same.current));

        let changed = plan(Settings {
            mode: Some(ModbusMode::MultiHost),
            poll_interval_ms: NonZeroU16::new(200),
            abnormal_response: Some(false),
            ..Settings::default()
        });
        assert!(!changed.is_noop());
        assert!(!changed.settings.applied(&changed.current));
        assert_eq!(
            changed
                .changes()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["mode: simple -> multi-host", "poll_interval_ms: 100 -> 200"]
        );
    }
}
