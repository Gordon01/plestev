//! Waveshare RS232/485/422 TO POE ETH (B) serial gateway, set up over its UDP management port
//! (see `docs/gateway/`).
//!
//! The gateway is a ZLAN design and speaks the protocol Vircom uses. A packet is [`MAGIC`], a
//! command byte and, except for a refusal, the [`BLOCK_LEN`]-byte parameter block; a search
//! carries an all-zero block. A write replaces the whole block and restarts the gateway, which
//! ignores a write whose device ID is not its own. A write therefore starts from a fresh read
//! and changes only the bytes it means to.

use std::{fmt, net::Ipv4Addr, str::FromStr};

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
const REFUSED: u8 = 0x0C;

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
    /// The parameters, sent in answer to a search or an accepted write.
    Parameters(Block),
    /// Replaces the parameters and restarts the gateway.
    Write(Block),
    /// The gateway refused a write because changes need a key.
    Refused,
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let (command, block) = match self {
            Self::Search => (SEARCH, Some(&[0; BLOCK_LEN])),
            Self::Parameters(block) => (PARAMETERS, Some(&block.0)),
            Self::Write(block) => (WRITE, Some(&block.0)),
            Self::Refused => (REFUSED, None),
        };
        let mut packet = Vec::with_capacity(PACKET_LEN);
        packet.extend_from_slice(&MAGIC);
        packet.push(command);
        packet.extend_from_slice(block.map_or(&[][..], |block| &block[..]));
        packet
    }

    /// `None` for anything but a known command carrying a whole block where it needs one.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&command, rest) = bytes.strip_prefix(&MAGIC)?.split_first()?;
        match command {
            SEARCH => Some(Self::Search),
            PARAMETERS => Block::from_bytes(rest).map(Self::Parameters),
            WRITE => Block::from_bytes(rest).map(Self::Write),
            REFUSED => Some(Self::Refused),
            _ => None,
        }
    }
}

/// Identifies one gateway; a write must carry it. Not the MAC address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(pub [u8; 6]);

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
    type Err = String;

    /// Twelve hex digits, optionally separated by `-` or `:`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits: String = text.chars().filter(|c| !matches!(c, '-' | ':')).collect();
        let invalid = || format!("{text:?} is not a device ID such as 28-82-C7-34-23-DE");
        if digits.len() != 12 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut id = [0; 6];
        for (byte, at) in id.iter_mut().zip((0..12).step_by(2)) {
            *byte = u8::from_str_radix(&digits[at..at + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(id))
    }
}

/// Enums with the lowercase names used on the command line and in the configuration.
macro_rules! named {
    (
        $(#[$meta:meta])*
        $name:ident { $($(#[$variant_meta:meta])* $variant:ident => $text:literal),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($(#[$variant_meta])* $variant),+ }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::ALL.iter().copied().find(|value| value.name() == text).ok_or_else(|| {
                    let names: Vec<_> = Self::ALL.iter().map(|value| value.name()).collect();
                    format!("{text:?} is not one of {}", names.join(", "))
                })
            }
        }
    };
}

named!(Parity {
    None => "none",
    Odd => "odd",
    Even => "even",
    Mark => "mark",
    Space => "space",
});

named!(
    /// What the gateway does with Modbus TCP: `None` passes bytes through unchanged.
    Protocol {
        None => "none",
        ModbusTcp => "modbus-tcp",
        RealCom => "realcom",
    }
);

named!(
    /// How the gateway shares the serial bus between TCP clients, as Vircom names it.
    Mode {
        /// Forwards each request as it arrives.
        Simple => "simple",
        /// Queues requests from several clients and waits for each reply in turn.
        MultiHost => "multi-host",
        /// Polls the devices itself and answers clients from stored replies.
        Storage => "storage",
        ClientAndSlave => "client-and-slave",
    }
);

named!(WorkMode {
    TcpServer => "tcp-server",
    TcpClient => "tcp-client",
    Udp => "udp",
    Multicast => "multicast",
});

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
    /// The parameters read from the bench gateway.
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
        WorkMode::ALL.get(usize::from(self.0[WORK_MODE])).copied()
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

    pub fn name(&self) -> String {
        self.text_at(NAME, NAME_LEN)
    }

    pub fn set_name(&mut self, name: &str) -> Result<(), String> {
        if name.is_empty()
            || name.len() > MAX_NAME_LEN
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_graphic() || byte == b' ')
        {
            return Err(format!(
                "the gateway name must be 1-{MAX_NAME_LEN} printable ASCII characters"
            ));
        }
        let field = &mut self.0[NAME..NAME + NAME_LEN];
        field.fill(0);
        field[..name.len()].copy_from_slice(name.as_bytes());
        Ok(())
    }

    /// The TCP port the gateway serves Modbus TCP on in server mode.
    pub fn local_port(&self) -> u16 {
        self.u16_at(LOCAL_PORT)
    }

    pub fn set_local_port(&mut self, port: u16) -> Result<(), String> {
        if port == 0 {
            return Err("the gateway port must not be 0".to_owned());
        }
        self.0[LOCAL_PORT..LOCAL_PORT + 2].copy_from_slice(&port.to_be_bytes());
        Ok(())
    }

    pub fn baud(&self) -> Option<u32> {
        BAUD_RATES.get(usize::from(self.0[BAUD])).copied()
    }

    pub fn set_baud(&mut self, baud: u32) -> Result<(), String> {
        let index = BAUD_RATES
            .iter()
            .position(|&rate| rate == baud)
            .ok_or_else(|| format!("the gateway does not support {baud} baud"))?;
        self.0[BAUD] = index as u8;
        Ok(())
    }

    pub fn parity(&self) -> Option<Parity> {
        Parity::ALL.get(usize::from(self.0[PARITY])).copied()
    }

    pub fn set_parity(&mut self, parity: Parity) {
        self.0[PARITY] = Parity::ALL
            .iter()
            .position(|&value| value == parity)
            .expect("every parity is listed") as u8;
    }

    pub fn data_bits(&self) -> Option<u8> {
        8u8.checked_sub(self.0[DATA_BITS]).filter(|bits| *bits >= 5)
    }

    pub fn set_data_bits(&mut self, bits: u8) -> Result<(), String> {
        if !(5..=8).contains(&bits) {
            return Err("data bits must be between 5 and 8".to_owned());
        }
        self.0[DATA_BITS] = 8 - bits;
        Ok(())
    }

    pub fn stop_bits(&self) -> u8 {
        if self.0[SERIAL_FLAGS] & TWO_STOP_BITS != 0 {
            2
        } else {
            1
        }
    }

    pub fn set_stop_bits(&mut self, bits: u8) -> Result<(), String> {
        match bits {
            1 => self.0[SERIAL_FLAGS] &= !TWO_STOP_BITS,
            2 => self.0[SERIAL_FLAGS] |= TWO_STOP_BITS,
            _ => return Err("stop bits must be 1 or 2".to_owned()),
        }
        Ok(())
    }

    pub fn protocol(&self) -> Option<Protocol> {
        Protocol::ALL.get(usize::from(self.0[PROTOCOL])).copied()
    }

    pub fn set_protocol(&mut self, protocol: Protocol) {
        self.0[PROTOCOL] = Protocol::ALL
            .iter()
            .position(|&value| value == protocol)
            .expect("every protocol is listed") as u8;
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
        if self.0[MULTI_HOST_WAIT] == 0 {
            return Mode::Simple;
        }
        match self.0[CONFLICT_MODE] {
            2 => Mode::MultiHost,
            4 => Mode::ClientAndSlave,
            _ => Mode::Storage,
        }
    }

    /// How long the gateway waits for a reply before serving the next queued request; 0 in
    /// simple mode.
    pub fn multi_host_wait_ms(&self) -> u16 {
        u16::from(self.0[MULTI_HOST_WAIT]) * MULTI_HOST_WAIT_STEP_MS
    }

    /// Switches the mode. Every mode but simple needs a multi-host wait: `wait_ms`, or the
    /// current one.
    pub fn set_mode(&mut self, mode: Mode, wait_ms: Option<u16>) -> Result<(), String> {
        let code = match mode {
            Mode::Simple => {
                if wait_ms.is_some() {
                    return Err("simple mode has no multi-host wait".to_owned());
                }
                self.0[CONFLICT_MODE] = 0;
                self.0[MULTI_HOST_WAIT] = 0;
                return Ok(());
            }
            Mode::MultiHost => 2,
            Mode::Storage => 3,
            Mode::ClientAndSlave => 4,
        };
        let wait = match wait_ms {
            Some(wait_ms) => encode_multi_host_wait(wait_ms)?,
            None if self.0[MULTI_HOST_WAIT] != 0 => self.0[MULTI_HOST_WAIT],
            None => return Err(format!("{mode} mode needs a multi-host wait")),
        };
        self.0[CONFLICT_MODE] = code;
        self.0[MULTI_HOST_WAIT] = wait;
        Ok(())
    }

    /// Changes the wait in the current mode, which must not be simple.
    pub fn set_multi_host_wait_ms(&mut self, wait_ms: u16) -> Result<(), String> {
        if self.mode() == Mode::Simple {
            return Err("the multi-host wait does not apply in simple mode".to_owned());
        }
        self.0[MULTI_HOST_WAIT] = encode_multi_host_wait(wait_ms)?;
        Ok(())
    }

    /// Checks the rules that span several settings, as Vircom does before it saves.
    pub fn validate(&self) -> Result<(), String> {
        let mode = self.mode();
        if mode != Mode::Simple && self.bus_idle_ms() == 0 {
            return Err(format!("{mode} mode needs a non-zero bus idle time"));
        }
        Ok(())
    }
}

/// Rounds up to the next 32 ms step, so the gateway never waits less than asked.
fn encode_multi_host_wait(wait_ms: u16) -> Result<u8, String> {
    if !(MULTI_HOST_WAIT_STEP_MS..=MAX_MULTI_HOST_WAIT_MS).contains(&wait_ms) {
        return Err(format!(
            "the multi-host wait must be between {MULTI_HOST_WAIT_STEP_MS} and \
             {MAX_MULTI_HOST_WAIT_MS} ms"
        ));
    }
    Ok(wait_ms.div_ceil(MULTI_HOST_WAIT_STEP_MS) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed_bytes(before: &Block, after: &Block) -> Vec<usize> {
        (0..BLOCK_LEN)
            .filter(|&at| before.0[at] != after.0[at])
            .collect()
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
        assert_eq!(block.baud(), Some(9600));
        assert_eq!(block.parity(), Some(Parity::None));
        assert_eq!(block.data_bits(), Some(8));
        assert_eq!(block.stop_bits(), 1);
        assert_eq!(block.protocol(), Some(Protocol::ModbusTcp));
        assert_eq!(block.packet_interval_ms(), 3);
        assert_eq!(block.bus_idle_ms(), 20);
        assert_eq!(block.mode(), Mode::Simple);
        assert_eq!(block.multi_host_wait_ms(), 0);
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
        assert_eq!(Packet::Refused.encode(), [0x5A, 0x4C, 0x0C]);
        assert_eq!(Packet::decode(&[0x5A, 0x4C, 0x0C]), Some(Packet::Refused));

        assert_eq!(Packet::decode(&write[..PACKET_LEN - 1]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4C, 0x0B]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4D, 0x00]), None);
        assert_eq!(Packet::decode(&[0x5A, 0x4C]), None);
    }

    #[test]
    fn setters_change_only_their_own_bytes() {
        let bench = Block::bench();
        let mut block = bench.clone();
        block.set_name("plestev").unwrap();
        assert_eq!(block.name(), "plestev");
        assert_eq!(
            changed_bytes(&bench, &block),
            (0x26..0x2F).collect::<Vec<_>>()
        );
        block.set_name("WSDEV0001").unwrap();
        assert_eq!(block, bench);

        block.set_local_port(4196).unwrap();
        block.set_baud(115_200).unwrap();
        block.set_parity(Parity::Even);
        block.set_data_bits(7).unwrap();
        block.set_stop_bits(2).unwrap();
        block.set_protocol(Protocol::None);
        block.set_packet_interval_ms(5);
        block.set_bus_idle_ms(30);
        assert_eq!(
            changed_bytes(&bench, &block),
            [0x10, 0x11, 0x25, 0x30, 0x31, 0x36, 0x3B, 0x3C, 0x72]
        );
        assert_eq!(block.local_port(), 4196);
        assert_eq!(block.baud(), Some(115_200));
        assert_eq!(block.parity(), Some(Parity::Even));
        assert_eq!(block.data_bits(), Some(7));
        assert_eq!(block.stop_bits(), 2);
        assert_eq!(block.protocol(), Some(Protocol::None));

        assert!(block.set_name("").is_err());
        assert!(block.set_name("ten chars!").is_err());
        assert!(block.set_name("café").is_err());
        assert!(block.set_local_port(0).is_err());
        assert!(block.set_baud(9601).is_err());
        assert!(block.set_data_bits(9).is_err());
        assert!(block.set_stop_bits(0).is_err());
    }

    #[test]
    fn queued_modes_need_a_wait_and_a_bus_idle_time() {
        let mut block = Block::bench();
        assert!(block.set_multi_host_wait_ms(288).is_err());
        assert!(block.set_mode(Mode::MultiHost, None).is_err());
        assert!(block.set_mode(Mode::MultiHost, Some(31)).is_err());
        assert!(block.set_mode(Mode::MultiHost, Some(8161)).is_err());
        assert_eq!(block, Block::bench());

        block.set_mode(Mode::MultiHost, Some(262)).unwrap();
        assert_eq!(block.mode(), Mode::MultiHost);
        assert_eq!(block.multi_host_wait_ms(), 288);
        assert_eq!(changed_bytes(&Block::bench(), &block), [0x37, 0x71]);

        block.set_mode(Mode::Storage, None).unwrap();
        assert_eq!(block.mode(), Mode::Storage);
        assert_eq!(block.multi_host_wait_ms(), 288);
        block
            .set_multi_host_wait_ms(MAX_MULTI_HOST_WAIT_MS)
            .unwrap();
        assert_eq!(block.multi_host_wait_ms(), MAX_MULTI_HOST_WAIT_MS);
        block.set_bus_idle_ms(0);
        assert!(block.validate().is_err());

        assert!(block.set_mode(Mode::Simple, Some(288)).is_err());
        block.set_mode(Mode::Simple, None).unwrap();
        block.set_bus_idle_ms(20);
        assert_eq!(block, Block::bench());
        assert!(block.validate().is_ok());
    }

    #[test]
    fn names_and_device_ids_round_trip() {
        for mode in Mode::ALL {
            assert_eq!(mode.to_string().parse::<Mode>(), Ok(*mode));
        }
        assert!("Simple".parse::<Mode>().is_err());
        assert_eq!("modbus-tcp".parse(), Ok(Protocol::ModbusTcp));

        let id = Block::bench().device_id();
        assert_eq!(id.to_string().parse(), Ok(id));
        assert_eq!("2882c73423de".parse(), Ok(id));
        assert_eq!("28:82:C7:34:23:DE".parse(), Ok(id));
        assert!("28-82-C7-34-23".parse::<DeviceId>().is_err());
        assert!("28-82-C7-34-23-DG".parse::<DeviceId>().is_err());
        assert!("+8-82-C7-34-23-DE".parse::<DeviceId>().is_err());
    }
}
