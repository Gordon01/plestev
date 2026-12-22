//! Waveshare RS232/485/422 TO POE ETH (B) serial gateway, set up over its UDP management port
//! (see `docs/gateway/`).
//!
//! The gateway is a ZLAN design and speaks the protocol Vircom uses. A packet is [`MAGIC`], a
//! command byte and the [`BLOCK_LEN`]-byte parameter block; a search carries an all-zero
//! block. A write replaces the whole block and restarts the gateway without a reply, and the
//! gateway ignores a write whose device ID is not its own. A write therefore starts from a
//! fresh read, changes only the bytes it means to, and is confirmed by reading back.
//!
//! Settings are typed so that a value which parses can always be stored: setters for them
//! cannot fail. Only the mode and its multi-host wait depend on each other.

use std::{
    fmt,
    net::Ipv4Addr,
    num::{NonZeroU8, NonZeroU16},
    str::FromStr,
};

use thiserror::Error;

pub const MANAGEMENT_PORT: u16 = 1092;
pub const MAGIC: [u8; 2] = *b"ZL";
pub const BLOCK_LEN: usize = 167;
pub const PACKET_LEN: usize = MAGIC.len() + 1 + BLOCK_LEN;

/// Serial rates by the index the block stores.
pub const BAUD_RATES: [u32; 16] = [
    1200, 2400, 4800, 7200, 9600, 14400, 19200, 28800, 38400, 57600, 76800, 115200, 230400, 460800,
    300, 600,
];
/// The multi-host wait is stored in 32 ms steps.
pub const MULTI_HOST_WAIT_STEP_MS: u16 = 32;
pub const MAX_MULTI_HOST_WAIT_MS: u16 = 255 * MULTI_HOST_WAIT_STEP_MS;
pub const MAX_NAME_LEN: usize = NAME_LEN - 1;

const SEARCH: u8 = 0x00;
const PARAMETERS: u8 = 0x01;
const WRITE: u8 = 0x02;

const IP: usize = 0x00;
const NETMASK: usize = 0x04;
const DEFAULT_GATEWAY: usize = 0x08;
const LOCAL_PORT: usize = 0x10;
const WORK_MODE: usize = 0x14;
const DEVICE_TYPE: usize = 0x15;
const DEVICE_TYPE_LEN: usize = 10;
const DEVICE_ID: usize = 0x1F;
const BAUD: usize = 0x25;
const NAME: usize = 0x26;
const NAME_LEN: usize = 10;
const PARITY: usize = 0x30;
const PACKET_INTERVAL: usize = 0x31;
const MAX_FRAME: usize = 0x32;
const BUS_IDLE: usize = 0x36;
const CONFLICT_MODE: usize = 0x37;
const DHCP: usize = 0x38;
const DATA_BITS: usize = 0x3B;
const PROTOCOL: usize = 0x3C;
const HTTP_PORT: usize = 0x62;
const FIRMWARE: usize = 0x67;
const FLAGS: usize = 0x6E;
const KEY_TO_MODIFY: u8 = 0x04;
const MULTI_HOST_WAIT: usize = 0x71;
const SERIAL_FLAGS: usize = 0x72;
const TWO_STOP_BITS: u8 = 0x01;
/// A `type, length, data` list ending at a zero type.
const TLV_LIST: usize = 0x73;
const TLV_BYTES_FROM_NETWORK: u8 = 9;
const TLV_BYTES_FROM_SERIAL: u8 = 10;

/// The parameters first read from the bench gateway, in simple mode (see `docs/gateway/`).
const BENCH: [u8; BLOCK_LEN] = [
    0xc0, 0xa8, 0x01, 0xc8, 0xff, 0xff, 0xff, 0x00, 0xc0, 0xa8, 0x01, 0x01, 0xc0, 0xa8, 0x01, 0x03,
    0x01, 0xf6, 0x10, 0x64, 0x00, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x28,
    0x82, 0xc7, 0x34, 0x23, 0xde, 0x04, 0x57, 0x53, 0x44, 0x45, 0x56, 0x30, 0x30, 0x30, 0x31, 0x00,
    0x00, 0x03, 0x05, 0x14, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x08, 0x08,
    0x04, 0x04, 0x31, 0x39, 0x32, 0x2e, 0x31, 0x36, 0x38, 0x2e, 0x31, 0x2e, 0x33, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0c, 0x3c, 0x00, 0x50, 0x00, 0x01, 0x00, 0x8c, 0xbe, 0xe6, 0x5a, 0x4c, 0x01, 0x00, 0x00, 0x05,
    0x06, 0x00, 0x00, 0x09, 0x04, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x04, 0x00, 0x00, 0x00, 0x00, 0x02,
    0x04, 0x6c, 0x6f, 0x6c, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    /// Asks for the parameters; sent to one gateway or broadcast.
    Search,
    /// The parameters, sent in answer to a search.
    Parameters(Block),
    /// Replaces the parameters and restarts the gateway, which sends no reply.
    Write(Block),
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let (command, block) = match self {
            Self::Search => (SEARCH, &[0; BLOCK_LEN]),
            Self::Parameters(block) => (PARAMETERS, &block.0),
            Self::Write(block) => (WRITE, &block.0),
        };
        let mut packet = Vec::with_capacity(PACKET_LEN);
        packet.extend_from_slice(&MAGIC);
        packet.push(command);
        packet.extend_from_slice(block);
        packet
    }

    /// `None` for anything but a known command carrying a whole block where it needs one.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&command, rest) = bytes.strip_prefix(&MAGIC)?.split_first()?;
        match command {
            SEARCH => Some(Self::Search),
            PARAMETERS => Block::from_bytes(rest).map(Self::Parameters),
            WRITE => Block::from_bytes(rest).map(Self::Write),
            _ => None,
        }
    }
}

/// Identifies one gateway; a write must carry it. Not the MAC address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(pub [u8; 6]);

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0:?} is not a device ID such as 28-82-C7-34-23-DE")]
pub struct InvalidDeviceId(pub String);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("-")?;
            }
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl FromStr for DeviceId {
    type Err = InvalidDeviceId;

    /// Twelve hex digits, optionally separated by `-` or `:`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidDeviceId(text.to_owned());
        let digits: Vec<u8> = text
            .chars()
            .filter(|c| !matches!(c, '-' | ':'))
            .map(|c| c.to_digit(16).map(|digit| digit as u8))
            .collect::<Option<_>>()
            .ok_or_else(invalid)?;
        let (pairs, []) = digits.as_chunks::<2>() else {
            return Err(invalid());
        };
        let pairs: &[[u8; 2]; 6] = pairs.try_into().map_err(|_| invalid())?;
        Ok(Self(pairs.map(|[high, low]| high << 4 | low)))
    }
}

/// A name that is not one of an enum's choices.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{given:?} is not one of {}", expected.join(", "))]
pub struct UnknownChoice {
    pub given: String,
    pub expected: Vec<&'static str>,
}

/// Enums with the byte the block stores for each variant and the lowercase name used on the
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

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }

        impl FromStr for $name {
            type Err = UnknownChoice;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::ALL.iter().copied().find(|value| value.name() == text).ok_or_else(|| {
                    UnknownChoice {
                        given: text.to_owned(),
                        expected: Self::ALL.iter().map(|value| value.name()).collect(),
                    }
                })
            }
        }
    };
}

named!(Parity {
    None = 0 => "none",
    Odd = 1 => "odd",
    Even = 2 => "even",
    Mark = 3 => "mark",
    Space = 4 => "space",
});

named!(
    /// What the gateway does with Modbus TCP: `None` passes bytes through unchanged.
    Protocol {
        None = 0 => "none",
        ModbusTcp = 1 => "modbus-tcp",
        RealCom = 2 => "realcom",
    }
);

named!(
    /// How the gateway shares the serial bus between TCP clients, as Vircom names it. The code
    /// is the conflict-mode byte, which only counts when a multi-host wait is set.
    Mode {
        /// Forwards each request as it arrives.
        Simple = 0 => "simple",
        /// Queues requests from several clients and waits for each reply in turn.
        MultiHost = 2 => "multi-host",
        /// Polls the devices itself and answers clients from stored replies.
        Storage = 3 => "storage",
        ClientAndSlave = 4 => "client-and-slave",
    }
);

named!(WorkMode {
    TcpServer = 0 => "tcp-server",
    TcpClient = 1 => "tcp-client",
    Udp = 2 => "udp",
    Multicast = 3 => "multicast",
});

/// The gateway's name as Vircom shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0:?} is not 1-{max} printable ASCII characters", max = MAX_NAME_LEN)]
pub struct InvalidName(pub String);

impl FromStr for Name {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let printable = text
            .bytes()
            .all(|byte| byte.is_ascii_graphic() || byte == b' ');
        if text.is_empty() || text.len() > MAX_NAME_LEN || !printable {
            return Err(InvalidName(text.to_owned()));
        }
        Ok(Self(text.to_owned()))
    }
}

impl Name {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A serial rate the gateway supports, stored as its index in [`BAUD_RATES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Baud(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the gateway does not support {0} baud")]
pub struct UnsupportedBaud(pub u32);

impl TryFrom<u32> for Baud {
    type Error = UnsupportedBaud;

    fn try_from(rate: u32) -> Result<Self, Self::Error> {
        let index = BAUD_RATES.iter().position(|&known| known == rate);
        index
            .and_then(|index| u8::try_from(index).ok())
            .map(Self)
            .ok_or(UnsupportedBaud(rate))
    }
}

impl Baud {
    pub fn rate(self) -> u32 {
        BAUD_RATES[usize::from(self.0)]
    }

    fn from_code(code: u8) -> Option<Self> {
        (usize::from(code) < BAUD_RATES.len()).then_some(Self(code))
    }
}

impl fmt::Display for Baud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.rate())
    }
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

/// How long the gateway waits for a reply before serving the next queued request, stored in
/// 32 ms steps. Converting from milliseconds rounds up, so the gateway never waits less than
/// asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiHostWait(NonZeroU8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error(
    "the multi-host wait must be between {min} and {max} ms, not {0}",
    min = MULTI_HOST_WAIT_STEP_MS,
    max = MAX_MULTI_HOST_WAIT_MS
)]
pub struct InvalidMultiHostWait(pub u16);

impl TryFrom<u16> for MultiHostWait {
    type Error = InvalidMultiHostWait;

    fn try_from(wait_ms: u16) -> Result<Self, Self::Error> {
        Some(wait_ms)
            .filter(|ms| (MULTI_HOST_WAIT_STEP_MS..=MAX_MULTI_HOST_WAIT_MS).contains(ms))
            .and_then(|ms| u8::try_from(ms.div_ceil(MULTI_HOST_WAIT_STEP_MS)).ok())
            .and_then(NonZeroU8::new)
            .map(Self)
            .ok_or(InvalidMultiHostWait(wait_ms))
    }
}

impl MultiHostWait {
    pub fn ms(self) -> u16 {
        u16::from(self.0.get()) * MULTI_HOST_WAIT_STEP_MS
    }
}

impl fmt::Display for MultiHostWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.ms())
    }
}

/// A mode and multi-host wait the block cannot hold together: a non-zero wait is what turns
/// the queued modes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ModeError {
    #[error("simple mode has no multi-host wait")]
    WaitInSimpleMode,
    #[error("{0} mode needs a multi-host wait")]
    MissingWait(Mode),
}

/// Vircom refuses to save a queued mode without a bus idle time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{0} mode needs a non-zero bus idle time")]
pub struct BusIdleRequired(pub Mode);

/// Byte counters the gateway keeps in its parameter list (TLV types 9 and 10). Each request
/// or reply adds its length as received, so a request that leaves `from_serial` unchanged got
/// no reply at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Traffic {
    /// Bytes received from network clients, such as 12 per Modbus TCP read.
    pub from_network: u32,
    /// Bytes received from the serial bus, such as an RTU reply.
    pub from_serial: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Block([u8; BLOCK_LEN]);

impl fmt::Debug for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Block(")?;
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        write!(f, ")")
    }
}

impl Block {
    /// The parameters first read from the bench gateway, for the simulator.
    pub fn bench() -> Self {
        Self(BENCH)
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    pub fn as_bytes(&self) -> &[u8; BLOCK_LEN] {
        &self.0
    }

    fn u16_at(&self, at: usize) -> u16 {
        u16::from_be_bytes([self.0[at], self.0[at + 1]])
    }

    fn ipv4_at(&self, at: usize) -> Ipv4Addr {
        Ipv4Addr::new(self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3])
    }

    fn text_at(&self, at: usize, len: usize) -> String {
        let field = &self.0[at..at + len];
        let end = field.iter().position(|&byte| byte == 0).unwrap_or(len);
        String::from_utf8_lossy(&field[..end]).into_owned()
    }

    pub fn ip(&self) -> Ipv4Addr {
        self.ipv4_at(IP)
    }

    pub fn netmask(&self) -> Ipv4Addr {
        self.ipv4_at(NETMASK)
    }

    pub fn default_gateway(&self) -> Ipv4Addr {
        self.ipv4_at(DEFAULT_GATEWAY)
    }

    pub fn dhcp(&self) -> bool {
        self.0[DHCP] != 0
    }

    pub fn device_type(&self) -> String {
        self.text_at(DEVICE_TYPE, DEVICE_TYPE_LEN)
    }

    pub fn device_id(&self) -> DeviceId {
        let mut id = [0; 6];
        id.copy_from_slice(&self.0[DEVICE_ID..DEVICE_ID + 6]);
        DeviceId(id)
    }

    /// The firmware version as Vircom shows it.
    pub fn firmware(&self) -> String {
        format!("V1.{}", u16::from(self.0[FIRMWARE]) + 383)
    }

    pub fn work_mode(&self) -> Option<WorkMode> {
        WorkMode::from_code(self.0[WORK_MODE])
    }

    pub fn http_port(&self) -> u16 {
        self.u16_at(HTTP_PORT)
    }

    pub fn max_frame(&self) -> u16 {
        self.u16_at(MAX_FRAME)
    }

    /// Whether Vircom must send a key with every change.
    pub fn key_required(&self) -> bool {
        self.0[FLAGS] & KEY_TO_MODIFY != 0
    }

    pub fn set_key_required(&mut self, required: bool) {
        if required {
            self.0[FLAGS] |= KEY_TO_MODIFY;
        } else {
            self.0[FLAGS] &= !KEY_TO_MODIFY;
        }
    }

    /// Bytes received since the gateway last restarted; `None` if it does not count them.
    pub fn traffic(&self) -> Option<Traffic> {
        Some(Traffic {
            from_network: self.tlv_u32(TLV_BYTES_FROM_NETWORK)?,
            from_serial: self.tlv_u32(TLV_BYTES_FROM_SERIAL)?,
        })
    }

    fn tlv_u32(&self, wanted: u8) -> Option<u32> {
        let mut at = TLV_LIST;
        while let [kind, len, ..] = self.0[at..]
            && kind != 0
        {
            let data = self.0.get(at + 2..at + 2 + usize::from(len))?;
            if kind == wanted {
                return Some(u32::from_be_bytes(data.try_into().ok()?));
            }
            at += 2 + usize::from(len);
        }
        None
    }

    /// As stored; a name Vircom wrote may not be valid ASCII.
    pub fn name(&self) -> String {
        self.text_at(NAME, NAME_LEN)
    }

    pub fn set_name(&mut self, name: &Name) {
        let field = &mut self.0[NAME..NAME + NAME_LEN];
        field.fill(0);
        field[..name.0.len()].copy_from_slice(name.0.as_bytes());
    }

    /// The TCP port the gateway serves Modbus TCP on in server mode.
    pub fn local_port(&self) -> u16 {
        self.u16_at(LOCAL_PORT)
    }

    pub fn set_local_port(&mut self, port: NonZeroU16) {
        self.0[LOCAL_PORT..LOCAL_PORT + 2].copy_from_slice(&port.get().to_be_bytes());
    }

    pub fn baud(&self) -> Option<Baud> {
        Baud::from_code(self.0[BAUD])
    }

    pub fn set_baud(&mut self, baud: Baud) {
        self.0[BAUD] = baud.0;
    }

    pub fn parity(&self) -> Option<Parity> {
        Parity::from_code(self.0[PARITY])
    }

    pub fn set_parity(&mut self, parity: Parity) {
        self.0[PARITY] = parity.code();
    }

    /// Stored as eight minus the count.
    pub fn data_bits(&self) -> Option<DataBits> {
        8u8.checked_sub(self.0[DATA_BITS])
            .and_then(|bits| DataBits::try_from(bits).ok())
    }

    pub fn set_data_bits(&mut self, bits: DataBits) {
        self.0[DATA_BITS] = 8 - bits.0;
    }

    pub fn stop_bits(&self) -> StopBits {
        if self.0[SERIAL_FLAGS] & TWO_STOP_BITS != 0 {
            StopBits::Two
        } else {
            StopBits::One
        }
    }

    pub fn set_stop_bits(&mut self, bits: StopBits) {
        match bits {
            StopBits::One => self.0[SERIAL_FLAGS] &= !TWO_STOP_BITS,
            StopBits::Two => self.0[SERIAL_FLAGS] |= TWO_STOP_BITS,
        }
    }

    pub fn protocol(&self) -> Option<Protocol> {
        Protocol::from_code(self.0[PROTOCOL])
    }

    pub fn set_protocol(&mut self, protocol: Protocol) {
        self.0[PROTOCOL] = protocol.code();
    }

    /// The silence that ends a serial frame.
    pub fn packet_interval_ms(&self) -> u8 {
        self.0[PACKET_INTERVAL]
    }

    pub fn set_packet_interval_ms(&mut self, interval_ms: u8) {
        self.0[PACKET_INTERVAL] = interval_ms;
    }

    /// How long the bus must be quiet before the gateway sends; every mode but simple needs it.
    pub fn bus_idle_ms(&self) -> u8 {
        self.0[BUS_IDLE]
    }

    pub fn set_bus_idle_ms(&mut self, idle_ms: u8) {
        self.0[BUS_IDLE] = idle_ms;
    }

    /// A non-zero multi-host wait is what turns the queued modes on; Vircom then reads the
    /// conflict-mode byte as storage unless it says otherwise.
    pub fn mode(&self) -> Mode {
        if self.multi_host_wait().is_none() {
            return Mode::Simple;
        }
        match Mode::from_code(self.0[CONFLICT_MODE]) {
            None | Some(Mode::Simple) => Mode::Storage,
            Some(mode) => mode,
        }
    }

    /// `None` in simple mode.
    pub fn multi_host_wait(&self) -> Option<MultiHostWait> {
        NonZeroU8::new(self.0[MULTI_HOST_WAIT]).map(MultiHostWait)
    }

    /// Switches the mode. Every mode but simple needs a multi-host wait: `wait`, or the
    /// current one.
    pub fn set_mode(&mut self, mode: Mode, wait: Option<MultiHostWait>) -> Result<(), ModeError> {
        let wait = match mode {
            Mode::Simple if wait.is_some() => return Err(ModeError::WaitInSimpleMode),
            Mode::Simple => 0,
            _ => wait
                .or(self.multi_host_wait())
                .ok_or(ModeError::MissingWait(mode))?
                .0
                .get(),
        };
        self.0[CONFLICT_MODE] = mode.code();
        self.0[MULTI_HOST_WAIT] = wait;
        Ok(())
    }

    /// Checks the rule that spans several settings, as Vircom does before it saves.
    pub fn validate(&self) -> Result<(), BusIdleRequired> {
        let mode = self.mode();
        if mode != Mode::Simple && self.bus_idle_ms() == 0 {
            return Err(BusIdleRequired(mode));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed_bytes(before: &Block, after: &Block) -> Vec<usize> {
        (0..BLOCK_LEN)
            .filter(|&at| before.0[at] != after.0[at])
            .collect()
    }

    fn wait(ms: u16) -> MultiHostWait {
        MultiHostWait::try_from(ms).unwrap()
    }

    #[test]
    fn decodes_the_bench_gateway_reply() {
        let mut reply = vec![0x5A, 0x4C, 0x01];
        reply.extend_from_slice(&BENCH);
        let Some(Packet::Parameters(block)) = Packet::decode(&reply) else {
            panic!("the bench reply should decode");
        };
        assert_eq!(block.ip(), Ipv4Addr::new(192, 168, 1, 200));
        assert_eq!(block.netmask(), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(block.default_gateway(), Ipv4Addr::new(192, 168, 1, 1));
        assert!(!block.dhcp());
        assert_eq!(block.device_type(), "8888888888");
        assert_eq!(block.device_id().to_string(), "28-82-C7-34-23-DE");
        assert_eq!(block.firmware(), "V1.523");
        assert_eq!(block.work_mode(), Some(WorkMode::TcpServer));
        assert_eq!(block.http_port(), 80);
        assert_eq!(block.max_frame(), 1300);
        assert!(!block.key_required());
        assert_eq!(block.name(), "WSDEV0001");
        assert_eq!(block.local_port(), 502);
        assert_eq!(block.baud().map(Baud::rate), Some(9600));
        assert_eq!(block.parity(), Some(Parity::None));
        assert_eq!(block.data_bits().map(DataBits::get), Some(8));
        assert_eq!(block.stop_bits(), StopBits::One);
        assert_eq!(block.protocol(), Some(Protocol::ModbusTcp));
        assert_eq!(block.packet_interval_ms(), 3);
        assert_eq!(block.bus_idle_ms(), 20);
        assert_eq!(block.mode(), Mode::Simple);
        assert_eq!(block.multi_host_wait(), None);
        assert_eq!(Packet::Parameters(block).encode(), reply);
    }

    #[test]
    fn reads_traffic_counters_from_the_parameter_list() {
        let mut block = Block::bench();
        block.0[0x75..0x79].copy_from_slice(&[0x00, 0x00, 0x08, 0xac]);
        block.0[0x7b..0x7f].copy_from_slice(&[0x00, 0x00, 0x08, 0xd1]);
        assert_eq!(
            block.traffic(),
            Some(Traffic {
                from_network: 2220,
                from_serial: 2257
            })
        );
        let mut overrun = block.clone();
        overrun.0[TLV_LIST + 1] = 0xff;
        assert_eq!(overrun.traffic(), None);
        block.0[TLV_LIST] = 0;
        assert_eq!(block.traffic(), None);
    }

    #[test]
    fn encodes_and_rejects_packets() {
        let search = Packet::Search.encode();
        assert_eq!(search.len(), PACKET_LEN);
        assert_eq!(&search[..3], &[0x5A, 0x4C, 0x00]);
        assert!(search[3..].iter().all(|&byte| byte == 0));
        assert_eq!(Packet::decode(&search), Some(Packet::Search));

        let write = Packet::Write(Block::bench()).encode();
        assert_eq!(write[2], 0x02);
        assert_eq!(Packet::decode(&write), Some(Packet::Write(Block::bench())));

        assert_eq!(Packet::decode(&write[..PACKET_LEN - 1]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4C, 0x0C]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4D, 0x00]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4C]), None);
    }

    #[test]
    fn setters_change_only_their_own_bytes() {
        let bench = Block::bench();
        let mut block = bench.clone();
        block.set_name(&"plestev".parse().unwrap());
        assert_eq!(block.name(), "plestev");
        assert_eq!(
            changed_bytes(&bench, &block),
            (0x26..0x2F).collect::<Vec<_>>()
        );
        block.set_name(&"WSDEV0001".parse().unwrap());
        assert_eq!(block, bench);

        block.set_local_port(NonZeroU16::new(4196).unwrap());
        block.set_baud(Baud::try_from(115_200).unwrap());
        block.set_parity(Parity::Even);
        block.set_data_bits(DataBits::try_from(7).unwrap());
        block.set_stop_bits(StopBits::Two);
        block.set_protocol(Protocol::None);
        block.set_packet_interval_ms(5);
        block.set_bus_idle_ms(30);
        block.set_key_required(true);
        assert_eq!(
            changed_bytes(&bench, &block),
            [0x10, 0x11, 0x25, 0x30, 0x31, 0x36, 0x3B, 0x3C, 0x6E, 0x72]
        );
        assert_eq!(block.local_port(), 4196);
        assert_eq!(block.baud().map(Baud::rate), Some(115_200));
        assert_eq!(block.parity(), Some(Parity::Even));
        assert_eq!(block.data_bits().map(DataBits::get), Some(7));
        assert_eq!(block.stop_bits(), StopBits::Two);
        assert_eq!(block.protocol(), Some(Protocol::None));
        assert!(block.key_required());
    }

    #[test]
    fn settings_parse_only_values_the_gateway_can_store() {
        assert_eq!("".parse::<Name>(), Err(InvalidName(String::new())));
        assert!("ten chars!".parse::<Name>().is_err());
        assert!("café".parse::<Name>().is_err());
        assert_eq!(Baud::try_from(9601), Err(UnsupportedBaud(9601)));
        assert_eq!(Baud::try_from(300).map(|baud| baud.0), Ok(14));
        assert_eq!(DataBits::try_from(9), Err(InvalidDataBits(9)));
        assert_eq!(StopBits::try_from(0), Err(InvalidStopBits(0)));
        assert_eq!(MultiHostWait::try_from(31), Err(InvalidMultiHostWait(31)));
        assert_eq!(
            MultiHostWait::try_from(MAX_MULTI_HOST_WAIT_MS + 1),
            Err(InvalidMultiHostWait(MAX_MULTI_HOST_WAIT_MS + 1))
        );
        assert_eq!(wait(262).ms(), 288);
        assert_eq!(wait(MAX_MULTI_HOST_WAIT_MS).ms(), MAX_MULTI_HOST_WAIT_MS);
    }

    #[test]
    fn queued_modes_need_a_wait() {
        let mut block = Block::bench();
        assert_eq!(
            block.set_mode(Mode::MultiHost, None),
            Err(ModeError::MissingWait(Mode::MultiHost))
        );
        assert_eq!(
            block.set_mode(Mode::Simple, Some(wait(288))),
            Err(ModeError::WaitInSimpleMode)
        );
        assert_eq!(block, Block::bench());

        block.set_mode(Mode::MultiHost, Some(wait(262))).unwrap();
        assert_eq!(block.mode(), Mode::MultiHost);
        assert_eq!(block.multi_host_wait(), Some(wait(288)));
        assert_eq!(changed_bytes(&Block::bench(), &block), [0x37, 0x71]);

        block.set_mode(Mode::Storage, None).unwrap();
        assert_eq!(block.mode(), Mode::Storage);
        assert_eq!(block.multi_host_wait(), Some(wait(288)));

        block.set_mode(Mode::Simple, None).unwrap();
        assert_eq!(block, Block::bench());
    }

    #[test]
    fn reads_an_unknown_conflict_byte_as_storage() {
        let mut block = Block::bench();
        block
            .set_mode(Mode::ClientAndSlave, Some(wait(288)))
            .unwrap();
        assert_eq!(block.mode(), Mode::ClientAndSlave);
        block.0[CONFLICT_MODE] = 0;
        assert_eq!(block.mode(), Mode::Storage);
        block.0[CONFLICT_MODE] = 9;
        assert_eq!(block.mode(), Mode::Storage);
    }

    #[test]
    fn queued_modes_need_a_bus_idle_time() {
        let mut block = Block::bench();
        block.set_bus_idle_ms(0);
        assert_eq!(block.validate(), Ok(()));
        block.set_mode(Mode::Storage, Some(wait(288))).unwrap();
        assert_eq!(block.validate(), Err(BusIdleRequired(Mode::Storage)));
        block.set_bus_idle_ms(20);
        assert_eq!(block.validate(), Ok(()));
    }

    #[test]
    fn names_and_device_ids_round_trip() {
        for mode in Mode::ALL {
            assert_eq!(mode.to_string().parse::<Mode>(), Ok(*mode));
            assert_eq!(Mode::from_code(mode.code()), Some(*mode));
        }
        assert_eq!(
            "Simple".parse::<Mode>(),
            Err(UnknownChoice {
                given: "Simple".to_owned(),
                expected: vec!["simple", "multi-host", "storage", "client-and-slave"],
            })
        );
        assert_eq!("modbus-tcp".parse(), Ok(Protocol::ModbusTcp));

        let id = Block::bench().device_id();
        assert_eq!(id.to_string().parse(), Ok(id));
        assert_eq!("2882c73423de".parse(), Ok(id));
        assert_eq!("28:82:C7:34:23:DE".parse(), Ok(id));
        for bad in [
            "28-82-C7-34-23",
            "28-82-C7-34-23-DG",
            "+8-82-C7-34-23-DE",
            "2882c73423de0",
        ] {
            assert_eq!(
                bad.parse::<DeviceId>(),
                Err(InvalidDeviceId(bad.to_owned()))
            );
        }
    }
}
