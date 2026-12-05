use std::future::Future;
use std::io;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use blocking::{Task, unblock};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use wintun_bindings::{Error, Session};

pub struct Ring {
    session: Arc<Session>,
    reader: Option<Task<Result<(), Error>>>,
    trace_dns: bool,
}

impl Ring {
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            reader: None,
            trace_dns: std::env::var_os("PDALINK_WINTUN_DNS_TRACE").is_some(),
        }
    }
}

impl AsyncRead for Ring {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if let Some(reader) = &mut self.reader {
                let result = ready!(Pin::new(reader).poll(cx));
                self.reader = None;
                match result {
                    Ok(()) => {}
                    Err(Error::ShuttingDown) => return Poll::Ready(Ok(())),
                    Err(error) => return Poll::Ready(Err(io::Error::other(error))),
                }
            }
            match self.session.try_receive().map_err(io::Error::other)? {
                Some(packet) => {
                    if packet.bytes().len() > buffer.remaining() {
                        return Poll::Ready(Err(io::Error::other(
                            "Receive buffer is smaller than the Wintun packet",
                        )));
                    }
                    if self.trace_dns {
                        trace_packet(packet.bytes(), false);
                    }
                    buffer.put_slice(packet.bytes());
                    return Poll::Ready(Ok(()));
                }
                None => {
                    // Keep the session and its kernel events alive until this native
                    // wait returns, including if the engine cancels its read future.
                    let session = Arc::clone(&self.session);
                    self.reader = Some(unblock(move || session.wait_read()));
                }
            }
        }
    }
}

impl AsyncWrite for Ring {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let size = u16::try_from(bytes.len()).map_err(io::Error::other)?;
        let mut packet = self
            .session
            .allocate_send_packet(size)
            .map_err(io::Error::other)?;
        packet.bytes_mut().copy_from_slice(bytes);
        self.session.send_packet(packet);
        if self.trace_dns {
            trace_packet(bytes, true);
        }
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.session.shutdown().map_err(io::Error::other))
    }
}

fn trace_packet(packet: &[u8], reply: bool) -> Option<()> {
    // Only log IPv4 transport headers. No domain names or packet bodies.
    let version = *packet.first()?;
    if version >> 4 != 4 || packet.get(6)? & 0x3f != 0 || *packet.get(7)? != 0 {
        return None;
    }
    let transport = packet.get(usize::from(version & 0x0f) * 4..)?;
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let remote = if reply {
        packet.get(12..16)?
    } else {
        packet.get(16..20)?
    };
    let remote = Ipv4Addr::from(<[u8; 4]>::try_from(remote).ok()?);
    let direction = if reply { "reply" } else { "query" };
    if *packet.get(9)? == 6 {
        let flags = *transport.get(13)?;
        if remote.octets()[0] == 198 && matches!(remote.octets()[1], 18 | 19) && flags & 0x06 != 0 {
            let source = u16::from_be_bytes([*transport.first()?, *transport.get(1)?]);
            let dest = u16::from_be_bytes([*transport.get(2)?, *transport.get(3)?]);
            eprintln!(
                "pdalink-dns epoch_ms={epoch} tcp {direction} virtual={remote} src_port={source} dst_port={dest} flags={flags:02x}"
            );
        }
        return Some(());
    }
    let port_offset = if reply { 0 } else { 2 };
    if *packet.get(9)? != 17 || transport.get(port_offset..port_offset + 2)? != [0, 53] {
        return None;
    }
    let dns = transport.get(8..)?;
    let id = u16::from_be_bytes([*dns.first()?, *dns.get(1)?]);
    let answers = u16::from_be_bytes([*dns.get(6)?, *dns.get(7)?]);
    let question = skip_name(dns.get(12..)?)?;
    let query_type = u16::from_be_bytes([*question.first()?, *question.get(1)?]);
    let address = if answers != 0 && query_type == 1 {
        question.get(4..).and_then(skip_name).and_then(|record| {
            if record.get(0..2)? != [0, 1] || record.get(8..10)? != [0, 4] {
                return None;
            }
            Some(Ipv4Addr::from(
                <[u8; 4]>::try_from(record.get(10..14)?).ok()?,
            ))
        })
    } else {
        None
    };
    eprintln!(
        "pdalink-dns epoch_ms={epoch} {direction} server={remote} id={id} qtype={query_type} answers={answers} address={address:?}"
    );
    Some(())
}

fn skip_name(mut data: &[u8]) -> Option<&[u8]> {
    loop {
        let label = *data.first()?;
        match label {
            0 => return data.get(1..),
            1..=63 => data = data.get(usize::from(label) + 1..)?,
            192..=255 => return data.get(2..),
            _ => return None,
        }
    }
}
