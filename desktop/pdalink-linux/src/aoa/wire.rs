use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const TRANSFER_SIZE: usize = 16 * 1024;
pub(super) const DATA_SIZE: usize = 8 * 1024;
pub(super) const CAPABILITY: &str = "connect-mux-v1";
const DATA_HEADER: usize = 5;
const MAX_BODY: usize = TRANSFER_SIZE - 4;
pub(super) const MAX_STREAM_ID: u32 = i32::MAX as u32;
// Verification CONNECT and health each have a reserved slot.
pub(super) const RESERVED_STREAMS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MuxLimits {
    pub version: u64,
    pub max_streams: usize,
    pub window: usize,
}

impl MuxLimits {
    pub const LEGACY: Self = Self {
        version: 1,
        max_streams: 64,
        window: 256 * 1024,
    };
    pub const CURRENT: Self = Self {
        version: 2,
        max_streams: 256,
        // This bounds one direction's in-flight payload to 32 MiB at capacity.
        window: 128 * 1024,
    };

    pub fn from_peer(fields: &Value) -> Self {
        let Some(max_streams) = fields["max_streams"].as_u64() else {
            return Self::LEGACY;
        };
        let valid_max = (RESERVED_STREAMS as u64 + 1..=i32::MAX as u64).contains(&max_streams);
        if fields["mux_version"].as_u64() != Some(Self::CURRENT.version) || !valid_max {
            return Self::LEGACY;
        }
        Self {
            max_streams: Self::CURRENT.max_streams.min(max_streams as usize),
            ..Self::CURRENT
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Control {
    #[serde(rename = "type")]
    pub kind: String,
    pub stream_id: u32,
    #[serde(default)]
    pub fields: Value,
    #[serde(default)]
    pub payload: String,
}

impl Control {
    pub fn new(kind: &str, stream_id: u32, fields: Value) -> Self {
        Self {
            kind: kind.to_owned(),
            stream_id,
            fields,
            payload: String::new(),
        }
    }
}

#[derive(Debug)]
pub(super) enum Frame {
    Control(Control),
    Data { stream_id: u32, data: Vec<u8> },
}

impl From<Control> for Frame {
    fn from(value: Control) -> Self {
        Self::Control(value)
    }
}

impl Frame {
    pub fn stream_id(&self) -> u32 {
        match self {
            Self::Control(control) => control.stream_id,
            Self::Data { stream_id, .. } => *stream_id,
        }
    }

    fn decode(body: Vec<u8>) -> io::Result<Self> {
        match body.first() {
            Some(0) if (DATA_HEADER + 1..=DATA_HEADER + DATA_SIZE).contains(&body.len()) => {
                let stream_id = u32::from_be_bytes(body[1..DATA_HEADER].try_into().unwrap());
                if (1..=MAX_STREAM_ID).contains(&stream_id) {
                    return Ok(Self::Data {
                        stream_id,
                        data: body[DATA_HEADER..].to_vec(),
                    });
                }
            }
            Some(b'{') => {
                let control: Control = serde_json::from_slice(&body)
                    .map_err(|_| invalid("invalid AOA control frame"))?;
                if control.stream_id <= MAX_STREAM_ID {
                    return Ok(Self::Control(control));
                }
            }
            _ => {}
        }
        Err(invalid("invalid AOA frame"))
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut raw = vec![0; 4];
        match self {
            Self::Control(control) if control.stream_id <= MAX_STREAM_ID => {
                serde_json::to_writer(&mut raw, control)
                    .map_err(|_| invalid("invalid AOA control frame"))?;
            }
            Self::Data { stream_id, data }
                if (1..=MAX_STREAM_ID).contains(stream_id)
                    && (1..=DATA_SIZE).contains(&data.len()) =>
            {
                raw.push(0);
                raw.extend_from_slice(&stream_id.to_be_bytes());
                raw.extend_from_slice(data);
            }
            _ => return Err(invalid("invalid outgoing AOA frame")),
        }
        let len = raw.len() - 4;
        if len > MAX_BODY {
            return Err(invalid("AOA frame exceeds transfer limit"));
        }
        raw[..4].copy_from_slice(&(len as u32).to_be_bytes());
        Ok(raw)
    }
}

pub(super) async fn read_raw(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header).await?;
    let size = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_BODY).contains(&size) {
        return Err(invalid("invalid AOA frame length"));
    }
    let mut raw = vec![0; 4 + size];
    raw[..4].copy_from_slice(&header);
    reader.read_exact(&mut raw[4..]).await?;
    Ok(raw)
}

pub(super) async fn read(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Frame> {
    let raw = read_raw(reader).await?;
    Frame::decode(raw[4..].to_vec())
}

pub(super) async fn write(writer: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    writer.write_all(&frame.encode()?).await
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
