//! The gateway settings plestev manages, as the command line and the configuration take
//! them, and what applying them to a gateway would change.

use std::{fmt, net::SocketAddr, num::NonZeroU16, str::FromStr};

use clap::Args;
use plestev_devices::gateway::{
    DataBits, StopBits,
    waveshare::{
        Baud, Block, BusIdleRequired, DeviceId, Mode, ModeError, MultiHostWait, Name, Parity,
        Protocol,
    },
};
use serde::{Deserialize, Deserializer, de};
use thiserror::Error;

/// A Waveshare gateway to bring to its settings when the service starts.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// HOST or HOST:PORT of the management port, which defaults to 1092.
    pub host: String,
    /// Refuse to write to a gateway with another device ID.
    #[serde(default, deserialize_with = "parsed")]
    pub device_id: Option<DeviceId>,
    #[serde(default)]
    pub settings: Settings,
}

/// The settings plestev manages. Network settings stay with Vircom, because a wrong address
/// would cut the gateway off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Name shown in Vircom, up to 9 ASCII characters.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub name: Option<Name>,
    /// TCP port for Modbus TCP clients.
    #[arg(long)]
    pub modbus_port: Option<NonZeroU16>,
    /// Serial baud rate.
    #[arg(long, value_parser = number::<u32, Baud>)]
    #[serde(deserialize_with = "checked::<_, u32, _>")]
    pub baud: Option<Baud>,
    /// none, odd, even, mark or space.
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
    /// modbus-tcp converts Modbus TCP to RTU; none passes bytes through; or realcom.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub protocol: Option<Protocol>,
    /// How the gateway shares the serial bus: simple, multi-host, storage or
    /// client-and-slave. Every mode but simple needs a multi-host wait, given here or
    /// already set on the gateway.
    #[arg(long)]
    #[serde(deserialize_with = "parsed")]
    pub mode: Option<Mode>,
    /// How long a queued request waits for its reply; rounded up to 32 ms steps. On its own
    /// it keeps the gateway's mode, which must not be simple.
    #[arg(long, value_parser = number::<u16, MultiHostWait>)]
    #[serde(deserialize_with = "checked::<_, u16, _>")]
    pub multi_host_wait_ms: Option<MultiHostWait>,
    /// How long the bus must be quiet before the gateway sends.
    #[arg(long)]
    pub bus_idle_ms: Option<u8>,
    /// The silence that ends a serial frame.
    #[arg(long)]
    pub packet_interval_ms: Option<u8>,
}

/// Why settings cannot be applied together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum SettingsError {
    #[error(transparent)]
    Mode(#[from] ModeError),
    #[error(transparent)]
    BusIdle(#[from] BusIdleRequired),
}

impl Settings {
    /// Rejects combinations that no gateway accepts. Whether the rest fits depends on the
    /// gateway's current mode, so [`Self::apply`] checks that against a fresh read.
    pub fn check(&self) -> Result<(), SettingsError> {
        match (self.mode, self.multi_host_wait_ms, self.bus_idle_ms) {
            (Some(Mode::Simple), Some(_), _) => Err(ModeError::WaitInSimpleMode.into()),
            (Some(mode), _, Some(0)) if mode != Mode::Simple => Err(BusIdleRequired(mode).into()),
            _ => Ok(()),
        }
    }

    pub fn apply(&self, block: &mut Block) -> Result<(), SettingsError> {
        if let Some(name) = &self.name {
            block.set_name(name);
        }
        if let Some(port) = self.modbus_port {
            block.set_local_port(port);
        }
        if let Some(baud) = self.baud {
            block.set_baud(baud);
        }
        if let Some(parity) = self.parity {
            block.set_parity(parity);
        }
        if let Some(bits) = self.data_bits {
            block.set_data_bits(bits);
        }
        if let Some(bits) = self.stop_bits {
            block.set_stop_bits(bits);
        }
        if let Some(protocol) = self.protocol {
            block.set_protocol(protocol);
        }
        if let Some(interval) = self.packet_interval_ms {
            block.set_packet_interval_ms(interval);
        }
        if let Some(idle) = self.bus_idle_ms {
            block.set_bus_idle_ms(idle);
        }
        match (self.mode, self.multi_host_wait_ms) {
            (Some(mode), wait) => block.set_mode(mode, wait)?,
            (None, Some(wait)) => block.set_mode(block.mode(), Some(wait))?,
            (None, None) => {}
        }
        Ok(block.validate()?)
    }
}

/// The parameters to write to a gateway: its current ones with the settings applied.
#[derive(Clone, Debug)]
pub struct Plan {
    pub gateway: SocketAddr,
    pub settings: Settings,
    pub current: Block,
    pub desired: Block,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub setting: &'static str,
    pub from: String,
    pub to: String,
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} -> {}", self.setting, self.from, self.to)
    }
}

impl Plan {
    pub fn is_noop(&self) -> bool {
        self.desired == self.current
    }

    /// The settings whose shown values differ. Empty for a plan that is not a no-op when
    /// only bytes behind a shown value change, such as the padding after a name.
    pub fn changes(&self) -> Vec<Change> {
        settings_of(&self.current)
            .into_iter()
            .zip(settings_of(&self.desired))
            .filter(|(before, after)| before.1 != after.1)
            .map(|((setting, from), (_, to))| Change { setting, from, to })
            .collect()
    }
}

/// Every managed setting by its configuration name, as the block holds it.
pub(super) fn settings_of(block: &Block) -> [(&'static str, String); 11] {
    [
        ("name", block.name()),
        ("modbus_port", block.local_port().to_string()),
        ("baud", or_unknown(block.baud())),
        ("parity", or_unknown(block.parity())),
        ("data_bits", or_unknown(block.data_bits())),
        ("stop_bits", block.stop_bits().to_string()),
        ("protocol", or_unknown(block.protocol())),
        ("mode", block.mode().to_string()),
        (
            "multi_host_wait_ms",
            block
                .multi_host_wait()
                .map_or(0, MultiHostWait::ms)
                .to_string(),
        ),
        ("bus_idle_ms", block.bus_idle_ms().to_string()),
        ("packet_interval_ms", block.packet_interval_ms().to_string()),
    ]
}

pub(super) fn or_unknown(value: Option<impl fmt::Display>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

/// Deserializes an optional value from its string form.
fn parsed<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err: fmt::Display>,
{
    String::deserialize(deserializer)?
        .parse()
        .map(Some)
        .map_err(de::Error::custom)
}

/// Deserializes an optional value from the raw value it is checked from.
fn checked<'de, D, R, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    R: Deserialize<'de>,
    T: TryFrom<R, Error: fmt::Display>,
{
    T::try_from(R::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}

/// Parses a command-line number, then checks it.
fn number<R, T>(text: &str) -> anyhow::Result<T>
where
    R: FromStr<Err: std::error::Error + Send + Sync + 'static>,
    T: TryFrom<R, Error: std::error::Error + Send + Sync + 'static>,
{
    Ok(T::try_from(text.parse::<R>()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multi_host(wait_ms: u16) -> Block {
        let mut block = Block::bench();
        block.set_bus_idle_ms(200);
        block
            .set_mode(Mode::MultiHost, Some(wait_ms.try_into().unwrap()))
            .unwrap();
        block
    }

    #[test]
    fn a_wait_alone_keeps_a_queued_mode_but_cannot_leave_simple_mode() {
        let wait = Settings {
            multi_host_wait_ms: Some(512.try_into().unwrap()),
            ..Settings::default()
        };
        assert_eq!(wait.check(), Ok(()));
        let mut block = multi_host(288);
        wait.apply(&mut block).unwrap();
        assert_eq!(block, multi_host(512));
        assert_eq!(
            wait.apply(&mut Block::bench()),
            Err(ModeError::WaitInSimpleMode.into())
        );
    }

    #[test]
    fn a_queued_mode_takes_the_gateway_wait_and_needs_a_bus_idle_time() {
        let storage = Settings {
            mode: Some(Mode::Storage),
            ..Settings::default()
        };
        assert_eq!(storage.check(), Ok(()));
        let mut block = multi_host(512);
        storage.apply(&mut block).unwrap();
        assert_eq!(block.mode(), Mode::Storage);
        assert_eq!(block.multi_host_wait().unwrap().ms(), 512);
        assert_eq!(
            storage.apply(&mut Block::bench()),
            Err(ModeError::MissingWait(Mode::Storage).into())
        );

        let no_idle = Settings {
            bus_idle_ms: Some(0),
            ..storage
        };
        assert_eq!(no_idle.check(), Err(BusIdleRequired(Mode::Storage).into()));
        assert_eq!(
            no_idle.apply(&mut multi_host(512)),
            Err(BusIdleRequired(Mode::Storage).into())
        );
        let simple_with_wait = Settings {
            mode: Some(Mode::Simple),
            multi_host_wait_ms: Some(512.try_into().unwrap()),
            ..Settings::default()
        };
        assert_eq!(
            simple_with_wait.check(),
            Err(ModeError::WaitInSimpleMode.into())
        );
    }

    #[test]
    fn a_plan_lists_shown_changes_and_is_a_noop_only_for_identical_bytes() {
        let plan = |settings: Settings| {
            let mut desired = multi_host(512);
            settings.apply(&mut desired).unwrap();
            Plan {
                gateway: "192.0.2.1:1092".parse().unwrap(),
                settings,
                current: multi_host(512),
                desired,
            }
        };
        let same = plan(Settings {
            mode: Some(Mode::MultiHost),
            bus_idle_ms: Some(200),
            ..Settings::default()
        });
        assert!(same.is_noop() && same.changes().is_empty());

        let changed = plan(Settings {
            name: Some("plestev".parse().unwrap()),
            multi_host_wait_ms: Some(300.try_into().unwrap()),
            ..Settings::default()
        });
        assert!(!changed.is_noop());
        assert_eq!(
            changed
                .changes()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "name: WSDEV0001 -> plestev",
                "multi_host_wait_ms: 512 -> 320"
            ]
        );
    }
}
