use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;

use thiserror::Error;
use zeroize::Zeroizing;

use crate::Secret;

const FIELDS: [&str; 6] = ["v", "transport", "ssid", "security", "password", "proxy"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    LocalHotspot,
    WifiDirect,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalHotspot => "local-hotspot",
            Self::WifiDirect => "wifi-direct",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Security {
    Wpa2,
    Wpa3,
    Transition,
}

impl Security {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wpa2 => "wpa2-psk",
            Self::Wpa3 => "wpa3-sae",
            Self::Transition => "wpa2-wpa3",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProxyEndpoint(SocketAddrV4);

impl ProxyEndpoint {
    /// Loopback is reserved for a locally forwarded proxy or local tests.
    pub fn new(address: SocketAddrV4) -> Result<Self, UriError> {
        if address.port() == 0 || (!address.ip().is_private() && !address.ip().is_loopback()) {
            return Err(UriError::InvalidProxy);
        }
        Ok(Self(address))
    }

    pub fn address(self) -> SocketAddrV4 {
        self.0
    }

    pub fn url(self) -> String {
        format!("http://{self}")
    }

    pub fn pac_url(self) -> String {
        format!("{}/proxy.pac", self.url())
    }
}

impl fmt::Display for ProxyEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for ProxyEndpoint {
    type Err = UriError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (scheme, authority) = raw.trim().split_once("://").ok_or(UriError::InvalidProxy)?;
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(UriError::InvalidProxy);
        }
        let (host, port) = authority.split_once(':').ok_or(UriError::InvalidProxy)?;
        let host = host
            .parse::<Ipv4Addr>()
            .map_err(|_| UriError::InvalidProxy)?;
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(UriError::InvalidProxy);
        }
        let port = port.parse::<u16>().map_err(|_| UriError::InvalidProxy)?;
        Self::new(SocketAddrV4::new(host, port))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnectionProfile {
    pub transport: Transport,
    pub ssid: String,
    pub security: Security,
    pub password: Secret,
    pub proxy: ProxyEndpoint,
}

impl ConnectionProfile {
    /// Returns a complete QR payload. Keep the result private just like the Wi-Fi password.
    pub fn canonical_uri(&self) -> Secret {
        let mut uri = Zeroizing::new(String::with_capacity(512));
        uri.push_str("pdalink://connect?v=1");
        let values = [
            self.transport.as_str(),
            self.ssid.as_str(),
            self.security.as_str(),
            self.password.expose(),
        ];
        for (key, value) in FIELDS[1..].iter().zip(values) {
            append_pair(&mut uri, key, value);
        }
        append_pair(&mut uri, "proxy", &self.proxy.url());
        Secret::from_buffer(uri)
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum UriError {
    #[error("connection URI is empty")]
    Empty,
    #[error("connection URI target is invalid")]
    InvalidTarget,
    #[error("connection URI parameters are malformed")]
    MalformedParameter,
    #[error("connection URI encoding is invalid")]
    InvalidEncoding,
    #[error("unknown connection URI parameter")]
    UnknownParameter,
    #[error("duplicate connection URI parameter: {0}")]
    DuplicateParameter(&'static str),
    #[error("missing connection URI parameter: {0}")]
    MissingParameter(&'static str),
    #[error("unsupported connection URI version")]
    UnsupportedVersion,
    #[error("unsupported Wi-Fi transport")]
    UnsupportedTransport,
    #[error("SSID must be between 1 and 32 UTF-8 bytes and contain no NUL")]
    InvalidSsid,
    #[error("Wi-Fi password must be 8–63 printable ASCII characters")]
    InvalidPassword,
    #[error("unsupported Wi-Fi security mode")]
    UnsupportedSecurity,
    #[error("proxy must be an HTTP endpoint on a private IPv4 address")]
    InvalidProxy,
}

/// Validates a decoded QR payload or URI from a trusted input channel such as stdin.
pub fn parse_connection_uri(raw: &str) -> Result<ConnectionProfile, UriError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(UriError::Empty);
    }
    // Reject target components never emitted by any PdaLink client.
    let (target, query) = raw.split_once('?').ok_or(UriError::InvalidTarget)?;
    if !target.eq_ignore_ascii_case("pdalink://connect") || query.contains('#') {
        return Err(UriError::InvalidTarget);
    }
    if raw.len() > 4096 || query.is_empty() {
        return Err(UriError::MalformedParameter);
    }

    let mut fields: [Option<Zeroizing<String>>; FIELDS.len()] = Default::default();
    for item in query.split('&') {
        let (raw_key, raw_value) = item.split_once('=').ok_or(UriError::MalformedParameter)?;
        if raw_key.is_empty() {
            return Err(UriError::MalformedParameter);
        }
        let key = decode(raw_key)?;
        let index = FIELDS
            .iter()
            .position(|candidate| *candidate == key.as_str())
            .ok_or(UriError::UnknownParameter)?;
        if fields[index].is_some() {
            return Err(UriError::DuplicateParameter(FIELDS[index]));
        }
        fields[index] = Some(decode(raw_value)?);
    }
    for (field, key) in fields.iter().zip(FIELDS) {
        if field.as_ref().is_none_or(|value| value.is_empty()) {
            return Err(UriError::MissingParameter(key));
        }
    }
    let [
        Some(version),
        Some(transport),
        Some(ssid),
        Some(security),
        Some(password),
        Some(proxy),
    ] = fields
    else {
        unreachable!("required fields were already checked");
    };

    if version.as_str() != "1" {
        return Err(UriError::UnsupportedVersion);
    }
    let transport = match transport.trim().to_ascii_lowercase().as_str() {
        "wifi-direct" => Transport::WifiDirect,
        "local-hotspot" => Transport::LocalHotspot,
        _ => return Err(UriError::UnsupportedTransport),
    };
    if ssid.len() > 32 || ssid.contains('\0') {
        return Err(UriError::InvalidSsid);
    }
    if !(8..=63).contains(&password.len())
        || !password.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
    {
        return Err(UriError::InvalidPassword);
    }
    let security = match security.trim().to_ascii_lowercase().as_str() {
        "wpa2-psk" => Security::Wpa2,
        "wpa3-sae" => Security::Wpa3,
        "wpa2-wpa3" | "wpa2/wpa3 transition" => Security::Transition,
        _ => return Err(UriError::UnsupportedSecurity),
    };
    let proxy = proxy.parse::<ProxyEndpoint>()?;
    if !proxy.address().ip().is_private() {
        return Err(UriError::InvalidProxy);
    }
    Ok(ConnectionProfile {
        transport,
        ssid: ssid.as_str().to_owned(),
        security,
        password: Secret::from_buffer(password),
        proxy,
    })
}

fn decode(value: &str) -> Result<Zeroizing<String>, UriError> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(value.len()));
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        bytes.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = input
                    .next()
                    .and_then(hex_digit)
                    .ok_or(UriError::InvalidEncoding)?;
                let low = input
                    .next()
                    .and_then(hex_digit)
                    .ok_or(UriError::InvalidEncoding)?;
                (high << 4) | low
            }
            _ => byte,
        });
    }
    let decoded = std::str::from_utf8(&bytes).map_err(|_| UriError::InvalidEncoding)?;
    Ok(Zeroizing::new(decoded.to_owned()))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn append_pair(uri: &mut String, key: &str, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    uri.push('&');
    uri.push_str(key);
    uri.push('=');
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                uri.push(char::from(byte));
            }
            b' ' => uri.push('+'),
            _ => {
                uri.push('%');
                uri.push(char::from(HEX[usize::from(byte >> 4)]));
                uri.push(char::from(HEX[usize::from(byte & 15)]));
            }
        }
    }
}
