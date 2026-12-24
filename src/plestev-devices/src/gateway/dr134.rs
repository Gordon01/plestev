//! PUSR USR-DR134 serial device server, set up over its web interface (see `docs/dr134/`).
//!
//! Each settings page embeds its current values as JavaScript variables after a server-side
//! include marker, such as `<!--#portvars-->`, and saves its form with
//! `GET /<page>.cgi?<fields>`. A save stores the fields it carries and sets every field it
//! omits to zero or empty, so a write sends the whole form as read with only the managed
//! fields changed. Saved values read back at once but take effect only after a restart, which
//! the gateway starts without replying to [`RESTART_PATH`].
//!
//! Settings are typed so that a value which parses can always be stored: setters cannot fail.

use std::{
    fmt::{self, Write as _},
    net::Ipv4Addr,
    num::NonZeroU16,
    str::FromStr,
};

use thiserror::Error;

use super::{DataBits, StopBits};

pub const HTTP_PORT: u16 = 80;
pub const DEFAULT_USER: &str = "admin";
pub const DEFAULT_PASSWORD: &str = "admin";
pub const STATUS_PATH: &str = "/status.shtml";
/// Restarts the gateway, as the restart button of the web interface does.
pub const RESTART_PATH: &str = "/manage.cgi?reset=1&rup=0&rfp=0";
pub const MIN_BAUD: u32 = 600;
pub const MAX_BAUD: u32 = 230_400;
pub const MIN_POLL_TIMEOUT_MS: u16 = 50;
pub const MAX_NAME_LEN: usize = 14;

const STATUS: &str = "status";

/// A settings page with a form plestev writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// Serial line and network socket.
    Port,
    /// Modbus gateway, under "EDGE Gateway" in the web interface.
    Modbus,
    /// Name, web server and login.
    System,
}

impl Page {
    pub const ALL: [Self; 3] = [Self::Port, Self::Modbus, Self::System];

    fn stem(self) -> &'static str {
        match self {
            Self::Port => "port",
            Self::Modbus => "modbus",
            Self::System => "system",
        }
    }

    pub fn path(self) -> String {
        format!("/{}.shtml", self.stem())
    }

    fn marker(self) -> &'static str {
        match self {
            Self::Port => "<!--#portvars-->",
            Self::Modbus => "<!--#mdsvars-->",
            Self::System => "<!--#sysvars-->",
        }
    }

    fn fields(self) -> &'static [Field] {
        match self {
            Self::Port => PORT_FIELDS,
            Self::Modbus => MODBUS_FIELDS,
            Self::System => SYSTEM_FIELDS,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

impl fmt::Display for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.stem())
    }
}

/// Where the page holds a form field's current value.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// A hidden input with this value.
    Fixed(&'static str),
    /// A numeric variable.
    Number(&'static str),
    /// A quoted string variable.
    Text(&'static str),
    /// A checkbox whose variable is 0 or 1; the form carries the field only when it is 1.
    Flag(&'static str),
    /// The contents of the textarea with the field's name.
    Area,
}

#[derive(Clone, Copy, Debug)]
struct Field {
    name: &'static str,
    source: Source,
}

const fn field(name: &'static str, source: Source) -> Field {
    Field { name, source }
}

use Source::{Area, Fixed, Flag, Number, Text};

/// The forms' fields in the order the web interface sends them.
const PORT_FIELDS: &[Field] = &[
    field("port", Fixed("0")),
    field("br", Number("_br")),
    field("bc", Number("bc")),
    field("parity", Number("par")),
    field("stop", Number("sb")),
    field("tlp", Number("_tlp")),
    field("trp", Number("_trp")),
    field("tnm", Number("tnm")),
    field("mult", Number("mult")),
    field("rip", Text("rip")),
    field("umode", Number("umode")),
    field("shortc", Number("shortc")),
    field("shortct", Number("_shortct")),
    field("cmode", Number("cmode")),
    field("cnum", Number("_cnum")),
    field("htpch", Number("htpch")),
    field("htpurl", Area),
    field("htphead", Area),
    field("htpot", Number("_htpot")),
    field("htpcoh", Number("htpcoh")),
];

const MODBUS_FIELDS: &[Field] = &[
    field("sspe", Fixed("0")),
    field("mdm", Number("mdm")),
    field("mdrm", Number("mdrm")),
    field("mdpt", Number("_mdpt")),
    field("mdpi", Number("_mdpi")),
    field("edgec", Flag("edgec")),
    field("edgei", Flag("edgei")),
    field("edgep", Flag("edgep")),
    field("edger", Number("_edger")),
    field("edgem", Flag("edgem")),
    field("edges", Flag("edges")),
    field("edgev", Flag("edgev")),
    field("mde", Number("mde")),
    field("s_cmd1", Text("cmdbuf1")),
    field("s_cmd2", Text("cmdbuf2")),
    field("s_cmd3", Text("cmdbuf3")),
    field("s_cmd4", Text("cmdbuf4")),
    field("s_cmd5", Text("cmdbuf5")),
];

const SYSTEM_FIELDS: &[Field] = &[
    field("dname", Text("dname")),
    field("wen", Number("wen")),
    field("wport", Number("_wport")),
    field("uname", Text("uname")),
    field("upwd", Text("upwd")),
    field("pt", Number("_pt")),
    field("plen", Number("_plen")),
    field("ndrset", Number("_ndrset")),
];

/// A page plestev cannot read.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PageError {
    #[error("the {page} page has no {name}")]
    Missing {
        page: &'static str,
        name: &'static str,
    },
    #[error("the {page} page shows {name} as {value:?}")]
    Invalid {
        page: &'static str,
        name: &'static str,
        value: String,
    },
}

/// One page's form, with every field's value as the page showed it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Form {
    page: Page,
    values: Vec<String>,
}

impl Form {
    fn parse(page: Page, html: &str) -> Result<Self, PageError> {
        let missing = |name| PageError::Missing {
            page: page.stem(),
            name,
        };
        let variables = variables(html, page.marker()).ok_or_else(|| missing(page.marker()))?;
        let variable = |name: &'static str| {
            variables
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, value)| *value)
                .ok_or_else(|| missing(name))
        };
        let values = page
            .fields()
            .iter()
            .map(|field| match field.source {
                Fixed(value) => Ok(value.to_owned()),
                Number(name) | Flag(name) => variable(name).map(str::to_owned),
                Text(name) => variable(name)?
                    .strip_prefix('\'')
                    .and_then(|text| text.strip_suffix('\''))
                    .map(str::to_owned)
                    .ok_or_else(|| missing(name)),
                Area => textarea(html, field.name)
                    .map(str::to_owned)
                    .ok_or_else(|| missing(field.name)),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { page, values })
    }

    /// The form the gateway stores for a save carrying `query`: every field the query omits
    /// becomes zero, or empty for text.
    fn saved(page: Page, query: &str) -> Self {
        let sent: Vec<(String, String)> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (decode(name), decode(value)))
            .collect();
        let values = page
            .fields()
            .iter()
            .map(|field| {
                let value = sent.iter().find(|(name, _)| name == field.name);
                match (value, field.source) {
                    (Some((_, value)), _) => value.clone(),
                    (None, Text(_) | Area) => String::new(),
                    (None, Fixed(_) | Number(_) | Flag(_)) => "0".to_owned(),
                }
            })
            .collect();
        Self { page, values }
    }

    fn position(&self, name: &str) -> usize {
        self.page
            .fields()
            .iter()
            .position(|field| field.name == name)
            .expect("plestev names only fields of the page")
    }

    fn get(&self, name: &str) -> &str {
        &self.values[self.position(name)]
    }

    fn number<T: FromStr>(&self, name: &str) -> Option<T> {
        self.get(name).parse().ok()
    }

    fn set(&mut self, name: &str, value: impl fmt::Display) {
        let at = self.position(name);
        self.values[at] = value.to_string();
    }

    /// The query the web interface sends to save the form as it is.
    fn query(&self) -> String {
        let mut query = String::new();
        for (field, value) in self.page.fields().iter().zip(&self.values) {
            if matches!(field.source, Flag(_)) && value != "1" {
                continue;
            }
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str(field.name);
            query.push('=');
            encode(value, &mut query);
        }
        query
    }

    /// A page carrying only what [`Self::parse`] reads, as a simulated gateway serves it.
    fn render(&self) -> String {
        let mut html = format!(
            "{}<script type='text/javascript' language='JavaScript'><!--\r\n",
            self.page.marker()
        );
        let mut areas = String::new();
        for (field, value) in self.page.fields().iter().zip(&self.values) {
            let _ = match field.source {
                Fixed(_) => Ok(()),
                Number(name) | Flag(name) => write!(html, "var {name} = {value};\r\n"),
                Text(name) => write!(html, "var {name} = '{value}';\r\n"),
                Area => write!(
                    areas,
                    "<textarea name='{}' maxlength='200'>{value}</textarea>\r\n",
                    field.name
                ),
            };
        }
        html.push_str("//--></script>\r\n");
        html.push_str(&areas);
        html
    }
}

/// The `var name = value;` lines of the script after `marker`.
fn variables<'a>(html: &'a str, marker: &str) -> Option<Vec<(&'a str, &'a str)>> {
    let (_, after) = html.split_once(marker)?;
    let (script, _) = after.split_once("//-->")?;
    Some(
        script
            .lines()
            .filter_map(|line| {
                let line = line.trim().strip_prefix("var ")?.strip_suffix(';')?;
                line.split_once(" = ")
            })
            .collect(),
    )
}

fn textarea<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let (_, after) = html.split_once(&format!("<textarea name='{name}'"))?;
    let (_, contents) = after.split_once('>')?;
    Some(contents.split_once("</textarea>")?.0)
}

/// Form encoding, as browsers send it.
fn encode(value: &str, out: &mut String) {
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
}

fn decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let hex = rest
                    .get(..2)
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match hex {
                    Some(decoded) => {
                        bytes.push(decoded);
                        rest = &rest[2..];
                    }
                    None => bytes.push(b'%'),
                }
            }
            _ => bytes.push(byte),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The forms of the settings pages as read, with typed access to the settings plestev manages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameters {
    forms: [Form; 3],
}

impl Parameters {
    /// Reads the settings pages, given in the order of [`Page::ALL`].
    pub fn parse(pages: [&str; 3]) -> Result<Self, PageError> {
        let [port, modbus, system] = Page::ALL;
        let [port_html, modbus_html, system_html] = pages;
        Ok(Self {
            forms: [
                Form::parse(port, port_html)?,
                Form::parse(modbus, modbus_html)?,
                Form::parse(system, system_html)?,
            ],
        })
    }

    /// The pages first read from the bench gateway, for the simulator.
    pub fn bench() -> Self {
        Self::parse([
            include_str!("dr134/port.shtml"),
            include_str!("dr134/modbus.shtml"),
            include_str!("dr134/system.shtml"),
        ])
        .expect("the bench pages parse")
    }

    fn form(&self, page: Page) -> &Form {
        &self.forms[page.index()]
    }

    fn form_mut(&mut self, page: Page) -> &mut Form {
        &mut self.forms[page.index()]
    }

    /// The request that saves the page's form as it is here.
    pub fn save_path(&self, page: Page) -> String {
        format!("/{}.cgi?{}", page.stem(), self.form(page).query())
    }

    /// The pages whose forms differ from `other`'s.
    pub fn changed_pages(&self, other: &Self) -> Vec<Page> {
        Page::ALL
            .into_iter()
            .filter(|&page| self.form(page) != other.form(page))
            .collect()
    }

    /// What the gateway does with a save of `page` carrying `query`.
    pub fn save(&mut self, page: Page, query: &str) {
        *self.form_mut(page) = Form::saved(page, query);
    }

    /// The page as a simulated gateway serves it.
    pub fn page_html(&self, page: Page) -> String {
        self.form(page).render()
    }

    pub fn name(&self) -> &str {
        self.form(Page::System).get("dname")
    }

    pub fn set_name(&mut self, name: &Name) {
        self.form_mut(Page::System).set("dname", name);
    }

    /// The TCP port of the socket, which takes Modbus TCP clients in TCP server mode.
    pub fn local_port(&self) -> Option<NonZeroU16> {
        self.form(Page::Port).number("tlp")
    }

    pub fn set_local_port(&mut self, port: NonZeroU16) {
        self.form_mut(Page::Port).set("tlp", port);
    }

    pub fn work_mode(&self) -> Option<WorkMode> {
        self.form(Page::Port)
            .number("tnm")
            .and_then(WorkMode::from_code)
    }

    /// How many TCP clients the server takes at once.
    pub fn max_clients(&self) -> Option<u8> {
        self.form(Page::Port).number("cnum")
    }

    pub fn baud(&self) -> Option<Baud> {
        self.form(Page::Port)
            .number::<u32>("br")
            .and_then(|rate| Baud::try_from(rate).ok())
    }

    pub fn set_baud(&mut self, baud: Baud) {
        self.form_mut(Page::Port).set("br", baud);
    }

    pub fn data_bits(&self) -> Option<DataBits> {
        self.form(Page::Port)
            .number::<u8>("bc")
            .and_then(|bits| DataBits::try_from(bits).ok())
    }

    pub fn set_data_bits(&mut self, bits: DataBits) {
        self.form_mut(Page::Port).set("bc", bits);
    }

    pub fn parity(&self) -> Option<Parity> {
        self.form(Page::Port)
            .number("parity")
            .and_then(Parity::from_code)
    }

    pub fn set_parity(&mut self, parity: Parity) {
        self.form_mut(Page::Port).set("parity", parity.code());
    }

    pub fn stop_bits(&self) -> Option<StopBits> {
        self.form(Page::Port)
            .number::<u8>("stop")
            .and_then(|bits| StopBits::try_from(bits).ok())
    }

    pub fn set_stop_bits(&mut self, bits: StopBits) {
        self.form_mut(Page::Port).set("stop", bits);
    }

    pub fn mode(&self) -> Option<ModbusMode> {
        self.form(Page::Modbus)
            .number("mdm")
            .and_then(ModbusMode::from_code)
    }

    pub fn set_mode(&mut self, mode: ModbusMode) {
        self.form_mut(Page::Modbus).set("mdm", mode.code());
    }

    pub fn poll_timeout(&self) -> Option<PollTimeout> {
        self.form(Page::Modbus)
            .number::<u16>("mdpt")
            .and_then(|ms| PollTimeout::try_from(ms).ok())
    }

    pub fn set_poll_timeout(&mut self, timeout: PollTimeout) {
        self.form_mut(Page::Modbus).set("mdpt", timeout);
    }

    /// The gap the gateway leaves between serial requests, in milliseconds.
    pub fn poll_interval(&self) -> Option<NonZeroU16> {
        self.form(Page::Modbus).number("mdpi")
    }

    pub fn set_poll_interval(&mut self, interval_ms: NonZeroU16) {
        self.form_mut(Page::Modbus).set("mdpi", interval_ms);
    }

    /// Whether the gateway answers a request the serial device leaves unanswered with a
    /// Modbus exception.
    pub fn abnormal_response(&self) -> Option<bool> {
        match self.form(Page::Modbus).get("mde") {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        }
    }

    pub fn set_abnormal_response(&mut self, enabled: bool) {
        self.form_mut(Page::Modbus).set("mde", u8::from(enabled));
    }

    /// Seconds without network data after which the gateway restarts itself; 0 is off.
    pub fn no_data_restart_s(&self) -> Option<u16> {
        self.form(Page::System).number("ndrset")
    }
}

named!(
    /// Parity, by the code the port form stores.
    Parity {
        None = 0 => "none",
        Even = 1 => "even",
        Odd = 2 => "odd",
        Mark = 3 => "mark",
        Space = 4 => "space",
    }
);

named!(
    /// What the gateway does with Modbus, as the Modbus page names it.
    ModbusMode {
        /// Passes bytes through unchanged.
        Off = 0 => "off",
        /// "Simple Protocol Conversion": forwards each Modbus TCP request as RTU.
        Simple = 1 => "simple",
        /// "Multi Host Polling": queues requests from several clients and serves them in turn.
        MultiHost = 2 => "multi-host",
        /// Polls stored commands itself.
        CustomPolling = 3 => "custom-polling",
        /// Polls a point table and reports it as JSON.
        LightEdge = 4 => "light-edge",
    }
);

named!(WorkMode {
    TcpClient = 0 => "tcp-client",
    TcpServer = 1 => "tcp-server",
    UdpClient = 2 => "udp-client",
    UdpServer = 3 => "udp-server",
    HttpClient = 4 => "http-client",
    Mqtt = 5 => "mqtt",
});

/// The gateway's name: letters, digits, spaces, `-`, `_` and `.`, which the page shows
/// without escaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error(
    "{0:?} is not 1-{max} letters, digits, spaces, '-', '_' or '.'",
    max = MAX_NAME_LEN
)]
pub struct InvalidName(pub String);

impl FromStr for Name {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let allowed = text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" -_.".contains(&byte));
        if text.is_empty() || text.len() > MAX_NAME_LEN || !allowed {
            return Err(InvalidName(text.to_owned()));
        }
        Ok(Self(text.to_owned()))
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A serial rate the web interface accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Baud(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the baud rate must be between {MIN_BAUD} and {MAX_BAUD}, not {0}")]
pub struct InvalidBaud(pub u32);

impl TryFrom<u32> for Baud {
    type Error = InvalidBaud;

    fn try_from(rate: u32) -> Result<Self, Self::Error> {
        (MIN_BAUD..=MAX_BAUD)
            .contains(&rate)
            .then_some(Self(rate))
            .ok_or(InvalidBaud(rate))
    }
}

impl Baud {
    pub fn rate(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Baud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// How long the gateway waits for a serial reply before it serves the next request, in
/// milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollTimeout(u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the poll timeout must be at least {MIN_POLL_TIMEOUT_MS} ms, not {0}")]
pub struct InvalidPollTimeout(pub u16);

impl TryFrom<u16> for PollTimeout {
    type Error = InvalidPollTimeout;

    fn try_from(ms: u16) -> Result<Self, Self::Error> {
        (ms >= MIN_POLL_TIMEOUT_MS)
            .then_some(Self(ms))
            .ok_or(InvalidPollTimeout(ms))
    }
}

impl PollTimeout {
    pub fn ms(self) -> u16 {
        self.0
    }
}

impl fmt::Display for PollTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mac(pub [u8; 6]);

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0:?} is not a MAC address such as d4-ad-20-e2-f8-71")]
pub struct InvalidMac(pub String);

impl fmt::Display for Mac {
    /// As the status page shows it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for Mac {
    type Err = InvalidMac;

    /// Twelve hex digits, optionally separated by `-` or `:`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        super::six_bytes(text)
            .map(Self)
            .ok_or_else(|| InvalidMac(text.to_owned()))
    }
}

/// Bytes counted since the gateway last restarted, as the status page labels them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub tx: u32,
    pub rx: u32,
}

impl Traffic {
    /// `"<tx> byte / <rx> byte"`.
    fn parse(text: &str) -> Option<Self> {
        let (tx, rx) = text.split_once('/')?;
        let count = |text: &str| text.trim().strip_suffix("byte")?.trim().parse().ok();
        Some(Self {
            tx: count(tx)?,
            rx: count(rx)?,
        })
    }
}

impl fmt::Display for Traffic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} byte / {} byte", self.tx, self.rx)
    }
}

/// A TCP client connected to the gateway's socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Client {
    pub ip: Ipv4Addr,
    pub traffic: Traffic,
}

/// The status page: identity and traffic, which no setting changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub name: String,
    pub device_type: String,
    pub firmware: String,
    pub serial_number: String,
    pub mac: Mac,
    pub ip: Ipv4Addr,
    /// Up to five clients; the page shows an empty slot as `0.0.0.0`.
    pub clients: Vec<Client>,
    pub total: Traffic,
}

const CLIENT_SLOTS: [&str; 5] = ["ip01", "ip02", "ip03", "ip04", "ip05"];

/// The text the status page shows after `<!--#name-->`, parsed.
fn status_value<T>(
    html: &str,
    name: &'static str,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<T, PageError> {
    let (_, after) = html
        .split_once(&format!("<!--#{name}-->"))
        .ok_or(PageError::Missing { page: STATUS, name })?;
    let value = after.split('<').next().unwrap_or_default().trim();
    parse(value).ok_or_else(|| PageError::Invalid {
        page: STATUS,
        name,
        value: value.to_owned(),
    })
}

impl Status {
    pub fn parse(html: &str) -> Result<Self, PageError> {
        let mut clients = Vec::new();
        for slot in CLIENT_SLOTS {
            let client = status_value(html, slot, |value| {
                let (ip, traffic) = value.split_once('/')?;
                Some(Client {
                    ip: ip.trim().parse().ok()?,
                    traffic: Traffic::parse(traffic)?,
                })
            })?;
            if !client.ip.is_unspecified() {
                clients.push(client);
            }
        }
        let text = |name| status_value(html, name, |value| Some(value.to_owned()));
        Ok(Self {
            name: text("dev_name")?,
            device_type: text("dev_type")?,
            firmware: text("firm_ver")?,
            serial_number: text("sn")?,
            mac: status_value(html, "mac", |value| value.parse().ok())?,
            ip: status_value(html, "ip", |value| value.parse().ok())?,
            clients,
            total: status_value(html, "tx_rx", Traffic::parse)?,
        })
    }

    /// The status first read from the bench gateway, for the simulator.
    pub fn bench() -> Self {
        Self::parse(include_str!("dr134/status.shtml")).expect("the bench status page parses")
    }

    /// A page carrying only what [`Self::parse`] reads, as a simulated gateway serves it.
    pub fn render(&self) -> String {
        let mut html = String::new();
        for (name, value) in [
            ("dev_name", self.name.clone()),
            ("dev_type", self.device_type.clone()),
            ("firm_ver", self.firmware.clone()),
            ("sn", self.serial_number.clone()),
            ("mac", self.mac.to_string()),
            ("ip", self.ip.to_string()),
            ("tx_rx", self.total.to_string()),
        ] {
            let _ = write!(html, "<td><!--#{name}-->{value}</td>\r\n");
        }
        let empty = Client {
            ip: Ipv4Addr::UNSPECIFIED,
            traffic: Traffic::default(),
        };
        for (index, slot) in CLIENT_SLOTS.into_iter().enumerate() {
            let client = self.clients.get(index).unwrap_or(&empty);
            let _ = write!(
                html,
                "<td><!--#{slot}-->{}/ {}</td>\r\n",
                client.ip, client.traffic
            );
        }
        html
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BENCH_MODBUS_SAVE: &str = "/modbus.cgi?sspe=0&mdm=1&mdrm=0&mdpt=200&mdpi=100&edgep=1\
         &edger=30&mde=0&s_cmd1=&s_cmd2=&s_cmd3=&s_cmd4=&s_cmd5=";

    #[test]
    fn reads_the_bench_pages() {
        let bench = Parameters::bench();
        assert_eq!(bench.name(), "DR134");
        assert_eq!(bench.local_port().map(NonZeroU16::get), Some(502));
        assert_eq!(bench.work_mode(), Some(WorkMode::TcpServer));
        assert_eq!(bench.max_clients(), Some(4));
        assert_eq!(bench.baud().map(Baud::rate), Some(9600));
        assert_eq!(bench.data_bits().map(DataBits::get), Some(8));
        assert_eq!(bench.parity(), Some(Parity::None));
        assert_eq!(bench.stop_bits(), Some(StopBits::One));
        assert_eq!(bench.mode(), Some(ModbusMode::Simple));
        assert_eq!(bench.poll_timeout().map(PollTimeout::ms), Some(200));
        assert_eq!(bench.poll_interval().map(NonZeroU16::get), Some(100));
        assert_eq!(bench.abnormal_response(), Some(false));
        assert_eq!(bench.no_data_restart_s(), Some(3600));

        let status = Status::bench();
        assert_eq!(status.firmware, "V2.0.07.000000.0000");
        assert_eq!(status.mac.to_string(), "d4-ad-20-e2-f8-71");
        assert_eq!(status.ip, Ipv4Addr::new(192, 168, 1, 112));
        assert_eq!(
            status.clients,
            [Client {
                ip: Ipv4Addr::new(192, 168, 1, 5),
                traffic: Traffic { tx: 0, rx: 36 },
            }]
        );
        assert_eq!(status.total, Traffic { tx: 0, rx: 33828 });
    }

    #[test]
    fn saves_send_every_field_as_the_web_interface_does() {
        let bench = Parameters::bench();
        assert_eq!(bench.save_path(Page::Modbus), BENCH_MODBUS_SAVE);
        assert_eq!(
            bench.save_path(Page::Port),
            "/port.cgi?port=0&br=9600&bc=8&parity=0&stop=1&tlp=502&trp=8234&tnm=1&mult=0\
             &rip=192.168.0.201&umode=0&shortc=0&shortct=3&cmode=0&cnum=4&htpch=0\
             &htpurl=%2F1.php%3F&htphead=User_Agent%3A+Mozilla%2F4.0%0D%0AConnection%3A+close\
             &htpot=10&htpcoh=0"
        );
        assert_eq!(
            bench.save_path(Page::System),
            "/system.cgi?dname=DR134&wen=1&wport=80&uname=admin&upwd=admin&pt=0&plen=400\
             &ndrset=3600"
        );
    }

    #[test]
    fn a_save_keeps_what_it_carries_and_clears_the_rest() {
        let bench = Parameters::bench();
        let mut saved = bench.clone();
        for page in Page::ALL {
            let path = bench.save_path(page);
            let (_, query) = path.split_once('?').unwrap();
            saved.save(page, query);
        }
        assert_eq!(saved, bench);

        saved.save(Page::Modbus, "mdpi=100");
        assert_eq!(saved.changed_pages(&bench), [Page::Modbus]);
        assert_eq!(saved.mode(), Some(ModbusMode::Off));
        assert_eq!(saved.poll_timeout(), None);
        assert_eq!(saved.poll_interval().map(NonZeroU16::get), Some(100));
        assert_eq!(
            saved.save_path(Page::Modbus),
            "/modbus.cgi?sspe=0&mdm=0&mdrm=0&mdpt=0&mdpi=100&edger=0&mde=0\
             &s_cmd1=&s_cmd2=&s_cmd3=&s_cmd4=&s_cmd5="
        );
    }

    #[test]
    fn setters_change_only_their_own_page_and_field() {
        let bench = Parameters::bench();
        let mut changed = bench.clone();
        changed.set_mode(ModbusMode::MultiHost);
        changed.set_poll_timeout(PollTimeout::try_from(250).unwrap());
        changed.set_poll_interval(NonZeroU16::new(200).unwrap());
        changed.set_abnormal_response(true);
        assert_eq!(changed.changed_pages(&bench), [Page::Modbus]);
        assert_eq!(
            changed.save_path(Page::Modbus),
            "/modbus.cgi?sspe=0&mdm=2&mdrm=0&mdpt=250&mdpi=200&edgep=1&edger=30&mde=1\
             &s_cmd1=&s_cmd2=&s_cmd3=&s_cmd4=&s_cmd5="
        );

        let mut serial = bench.clone();
        serial.set_baud(Baud::try_from(19200).unwrap());
        serial.set_parity(Parity::Even);
        serial.set_data_bits(DataBits::try_from(7).unwrap());
        serial.set_stop_bits(StopBits::Two);
        serial.set_local_port(NonZeroU16::new(5020).unwrap());
        serial.set_name(&"bench 2".parse().unwrap());
        assert_eq!(serial.changed_pages(&bench), [Page::Port, Page::System]);
        assert_eq!(serial.baud().map(Baud::rate), Some(19200));
        assert_eq!(serial.parity(), Some(Parity::Even));
        assert_eq!(serial.data_bits().map(DataBits::get), Some(7));
        assert_eq!(serial.stop_bits(), Some(StopBits::Two));
        assert_eq!(serial.local_port().map(NonZeroU16::get), Some(5020));
        assert!(
            serial
                .save_path(Page::System)
                .starts_with("/system.cgi?dname=bench+2&")
        );
    }

    #[test]
    fn served_pages_read_back_as_they_were() {
        let mut bench = Parameters::bench();
        bench.set_name(&"bench.2".parse().unwrap());
        let pages = Page::ALL.map(|page| bench.page_html(page));
        assert_eq!(
            Parameters::parse([&pages[0], &pages[1], &pages[2]]),
            Ok(bench)
        );
        let status = Status::bench();
        assert_eq!(Status::parse(&status.render()), Ok(status));
    }

    #[test]
    fn reports_pages_it_cannot_read() {
        let bench = Parameters::bench();
        let port = bench.page_html(Page::Port);
        let modbus = bench.page_html(Page::Modbus);
        assert_eq!(
            Parameters::parse([&port, &modbus.replace("_mdpt", "_mdpx"), ""]),
            Err(PageError::Missing {
                page: "modbus",
                name: "_mdpt"
            })
        );
        let status = Status::bench()
            .render()
            .replace("192.168.1.112<", "192.168.1<");
        assert_eq!(
            Status::parse(&status),
            Err(PageError::Invalid {
                page: STATUS,
                name: "ip",
                value: "192.168.1".to_owned()
            })
        );
    }

    #[test]
    fn values_parse_only_when_the_gateway_takes_them() {
        assert_eq!(Baud::try_from(599), Err(InvalidBaud(599)));
        assert_eq!(Baud::try_from(230_401), Err(InvalidBaud(230_401)));
        assert_eq!(PollTimeout::try_from(49), Err(InvalidPollTimeout(49)));
        assert!("DR134-bench_2.".parse::<Name>().is_ok());
        for bad in ["", "abcdefghijklmno", "it's", "<b>"] {
            assert_eq!(bad.parse::<Name>(), Err(InvalidName(bad.to_owned())));
        }
        assert_eq!(
            "D4:AD:20:E2:F8:71".parse::<Mac>().unwrap().to_string(),
            "d4-ad-20-e2-f8-71"
        );
        assert_eq!(
            "d4-ad-20".parse::<Mac>(),
            Err(InvalidMac("d4-ad-20".to_owned()))
        );
        assert_eq!(
            "multi-host".parse::<ModbusMode>(),
            Ok(ModbusMode::MultiHost)
        );
    }
}
