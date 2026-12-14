mod mux;
mod usb;
mod wire;

#[cfg(test)]
mod jvm_tests;

#[cfg(test)]
mod tests;

use std::io;
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use pdalink_core::{ProxyEndpoint, loopback_pac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use tokio::time::{Instant, interval_at, sleep, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::mux::Mux;
pub(crate) use self::wire::HostBundleItem;
use self::wire::{CAPABILITY, Control, Frame, MAX_STREAM_ID, MuxLimits, RESERVED_STREAMS, invalid};

const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const SUMMARY_INTERVAL: Duration = Duration::from_secs(60);
const MAX_WAITING: usize = 32;
const MAX_PROBES_WAITING: usize = 2;
const PROBE_HOST: &[u8] = b"Host: www.cloudflare.com:443\r\n";
const PROBE_AGENT: &[u8] = pdalink_core::PROBE_USER_AGENT_HEADER.as_bytes();
const HEADER_LIMIT: usize = 16 * 1024;
pub(crate) const HOST_BUNDLE_CHUNK_SIZE: usize = wire::DATA_SIZE;
pub(crate) const HOST_BUNDLE_SIZE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostBundleOffer {
    pub version: String,
    pub sha256: String,
    pub size: u64,
}

impl HostBundleOffer {
    fn from_hello(fields: &Value) -> Option<Self> {
        let offer = fields.get("host_bundle")?;
        let version = offer.get("version")?.as_str()?;
        let sha256 = offer.get("sha256")?.as_str()?;
        let size = offer.get("size")?.as_u64()?;
        if version.is_empty()
            || version.len() > 128
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
            || sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !(1..=HOST_BUNDLE_SIZE_LIMIT).contains(&size)
        {
            return None;
        }
        Some(Self {
            version: version.to_owned(),
            sha256: sha256.to_owned(),
            size,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct HostBundle<'a> {
    offer: &'a HostBundleOffer,
    mux: &'a Mux,
}

impl HostBundle<'_> {
    pub fn offer(&self) -> &HostBundleOffer {
        self.offer
    }

    pub async fn read(
        &self,
        item: HostBundleItem,
        offset: u64,
        max_len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        self.mux.read_bundle(item, offset, max_len).await
    }
}

pub(crate) struct Session {
    endpoint: ProxyEndpoint,
    cancel: CancellationToken,
    mux: Arc<Mux>,
    offer: Option<HostBundleOffer>,
    #[cfg(test)]
    limits: MuxLimits,
}

impl Session {
    pub async fn start(parent: &CancellationToken) -> io::Result<Option<Self>> {
        let link = tokio::select! {
            () = parent.cancelled() => return Err(interrupted()),
            result = usb::Link::attach() => result?,
        };
        let Some(link) = link else {
            return Ok(None);
        };
        let (fingerprint, host_name) = identity()?;
        let cancel = parent.child_token();
        let guard = cancel.clone().drop_guard();
        let (host, device) = tokio::io::duplex(wire::TRANSFER_SIZE * 4);
        let stop_usb = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop_usb.cancelled() => {}
                _ = link.pump(device) => {}
            }
            stop_usb.cancel();
        });
        let session = Self::start_on_wire(host, cancel, &fingerprint, &host_name).await?;
        guard.disarm();
        Ok(Some(session))
    }

    async fn start_on_wire(
        mut wire: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        cancel: CancellationToken,
        fingerprint: &str,
        host_name: &str,
    ) -> io::Result<Self> {
        let hello_id = 1 + (Uuid::new_v4().as_u128() as u32 % (MAX_STREAM_ID / 2));
        let (limits, offer) = tokio::select! {
            () = cancel.cancelled() => return Err(interrupted()),
            result = timeout(DIAL_TIMEOUT, hello(&mut wire, hello_id, fingerprint, host_name)) => {
                result.map_err(|_| timed_out("AOA app did not answer. Open PdaLink and approve Product USB."))??
            }
        };
        let mux = Mux::start(wire, cancel.clone(), hello_id, limits);
        health(&mux).await?;
        eprintln!(
            "AOA CONNECT mux v{}: max_streams={} window={} KiB",
            limits.version,
            limits.max_streams,
            limits.window / 1024,
        );

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
            unreachable!("listener was bound to IPv4 loopback");
        };
        let endpoint =
            ProxyEndpoint::new(addr).map_err(|_| invalid("invalid AOA loopback listener"))?;
        let server = Arc::clone(&mux);
        let stop_http = cancel.clone();
        tokio::spawn(async move {
            serve(listener, endpoint, server, stop_http.clone()).await;
            stop_http.cancel();
        });
        let monitor = cancel.clone();
        let health_mux = Arc::clone(&mux);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = monitor.cancelled() => break,
                    () = sleep(HEALTH_INTERVAL) => {}
                }
                if health(&health_mux).await.is_err() {
                    monitor.cancel();
                    break;
                }
            }
        });
        Ok(Self {
            endpoint,
            cancel,
            mux,
            offer,
            #[cfg(test)]
            limits,
        })
    }

    pub fn endpoint(&self) -> ProxyEndpoint {
        self.endpoint
    }

    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn host_bundle(&self) -> Option<HostBundle<'_>> {
        Some(HostBundle {
            offer: self.offer.as_ref()?,
            mux: &self.mux,
        })
    }

    #[cfg(test)]
    fn limits(&self) -> MuxLimits {
        self.limits
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn identity() -> io::Result<(String, String)> {
    let machine = std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))?;
    let machine = machine.trim();
    if machine.is_empty() {
        return Err(invalid("Linux machine ID is unavailable for AOA approval"));
    }
    let mut hash = Sha256::new();
    hash.update(b"dev.pdalink.aoa.host.v1\0");
    hash.update(machine.as_bytes());
    hash.update(uzers::get_current_uid().to_be_bytes());
    let fingerprint = format!("{:x}", hash.finalize());
    let label = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let filtered: String = label
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .take(128)
        .collect();
    let host_name = if filtered.is_empty() {
        "PdaLink-Rust".to_owned()
    } else {
        filtered
    };
    Ok((fingerprint, host_name))
}

async fn hello(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    id: u32,
    fingerprint: &str,
    host_name: &str,
) -> io::Result<(MuxLimits, Option<HostBundleOffer>)> {
    wire::write(
        io,
        &Control::new(
            "hello",
            id,
            json!({
                "version": 1,
                "fingerprint": fingerprint,
                "host_name": host_name,
                "capabilities": [CAPABILITY],
                "mux_version": MuxLimits::CURRENT.version,
                "max_streams": MuxLimits::CURRENT.max_streams,
                "host_bundle_protocol": 1
            }),
        )
        .into(),
    )
    .await?;
    loop {
        let frame = wire::read(io).await?;
        let Frame::Control(control) = frame else {
            continue;
        };
        if control.stream_id != id || control.kind != "hello" {
            continue;
        }
        if control.fields["version"] != 1
            || !control.fields["capabilities"]
                .as_array()
                .is_some_and(|capabilities| capabilities.iter().any(|cap| cap == CAPABILITY))
        {
            return Err(invalid("PdaLink app does not support the AOA CONNECT mux"));
        }
        if control.fields["host_trust"] != "trusted" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Approve this host in PdaLink's Product USB prompt",
            ));
        }
        if control.fields["fingerprint"] != fingerprint || control.fields["permission"] != "granted"
        {
            return Err(invalid("invalid AOA hello response"));
        }
        return Ok((
            MuxLimits::from_peer(&control.fields),
            HostBundleOffer::from_hello(&control.fields),
        ));
    }
}

async fn health(mux: &Arc<Mux>) -> io::Result<()> {
    if query(mux, "health").await? == b"ok" {
        Ok(())
    } else {
        Err(invalid("invalid PdaLink AOA health response"))
    }
}

async fn query(mux: &Arc<Mux>, target: &str) -> io::Result<Vec<u8>> {
    timeout(DIAL_TIMEOUT, mux.query(target))
        .await
        .map_err(|_| timed_out("PdaLink AOA request timed out"))?
}

struct Admission {
    headers: Arc<Semaphore>,
    data: Lane,
    probes: Lane,
}

impl Admission {
    fn new(max_streams: usize) -> Self {
        Self {
            headers: Arc::new(Semaphore::new(max_streams + MAX_WAITING)),
            data: Lane::new(max_streams - RESERVED_STREAMS, MAX_WAITING),
            probes: Lane::new(1, MAX_PROBES_WAITING),
        }
    }
}

struct Lane {
    active: Semaphore,
    waiting: Semaphore,
    saturated: AtomicU64,
    queued: AtomicU64,
    full: AtomicU64,
    expired: AtomicU64,
}

impl Lane {
    fn new(active: usize, waiting: usize) -> Self {
        Self {
            active: Semaphore::new(active),
            waiting: Semaphore::new(waiting),
            saturated: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            full: AtomicU64::new(0),
            expired: AtomicU64::new(0),
        }
    }

    async fn acquire(&self, deadline: Instant) -> Option<SemaphorePermit<'_>> {
        if let Ok(permit) = self.active.try_acquire() {
            return Some(permit);
        }
        self.saturated.fetch_add(1, Relaxed);
        let Ok(_waiting) = self.waiting.try_acquire() else {
            self.full.fetch_add(1, Relaxed);
            return None;
        };
        self.queued.fetch_add(1, Relaxed);
        match tokio::time::timeout_at(deadline, self.active.acquire()).await {
            Ok(permit) => permit.ok(),
            Err(_) => {
                self.expired.fetch_add(1, Relaxed);
                None
            }
        }
    }

    fn counts(&self) -> [u64; 4] {
        [
            self.saturated.load(Relaxed),
            self.queued.load(Relaxed),
            self.full.load(Relaxed),
            self.expired.load(Relaxed),
        ]
    }
}

async fn serve(
    listener: TcpListener,
    endpoint: ProxyEndpoint,
    mux: Arc<Mux>,
    cancel: CancellationToken,
) {
    let admission = Arc::new(Admission::new(mux.max_streams()));
    let mut header_rejected = 0;
    let mut previous = ([0; 4], [0; 4], 0);
    let mut summary = interval_at(Instant::now() + SUMMARY_INTERVAL, SUMMARY_INTERVAL);
    summary.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let result = tokio::select! {
            () = cancel.cancelled() => return,
            result = listener.accept() => result,
            _ = summary.tick() => {
                let data = admission.data.counts();
                let probes = admission.probes.counts();
                let current = (data, probes, header_rejected);
                if current != previous {
                    eprintln!(
                        "AOA listener {endpoint} totals (saturated, queued, queue_full, queue_timeout) data={data:?} probes={probes:?} header_rejected={header_rejected}"
                    );
                    previous = current;
                }
                continue;
            }
        };
        let Ok((socket, _)) = result else {
            return;
        };
        let Ok(header) = Arc::clone(&admission.headers).try_acquire_owned() else {
            header_rejected += 1;
            continue;
        };
        let admission = Arc::clone(&admission);
        let mux = Arc::clone(&mux);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = connection(socket, endpoint, &mux, &admission, header) => {}
            }
        });
    }
}

async fn connection(
    socket: TcpStream,
    endpoint: ProxyEndpoint,
    mux: &Arc<Mux>,
    admission: &Admission,
    header: OwnedSemaphorePermit,
) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let (read, mut write) = socket.into_split();
    let mut read = BufReader::new(read);
    let request = match timeout(HEADER_TIMEOUT, request(&mut read)).await {
        Ok(Ok(request)) => request,
        Ok(Err(_)) => return response(&mut write, "400 Bad Request", "text/plain", b"").await,
        Err(_) => return response(&mut write, "408 Request Timeout", "text/plain", b"").await,
    };
    match request {
        Request::Connect(ref authority)
        | Request::Probe(ref authority)
        | Request::LegacyProbe(ref authority) => {
            drop(header);
            let now = Instant::now();
            let queue_deadline = now + QUEUE_TIMEOUT;
            let (permit, deadline) = match request {
                Request::Probe(_) => (
                    admission.probes.acquire(queue_deadline).await,
                    Some(now + PROBE_TIMEOUT),
                ),
                Request::LegacyProbe(_) => {
                    // The installed pre-User-Agent system probe has the same
                    // request as a regular tunnel to this destination.
                    if let Ok(permit) = admission.data.active.try_acquire() {
                        (Some(permit), None)
                    } else {
                        (
                            admission.probes.acquire(now + DIAL_TIMEOUT).await,
                            Some(now + DIAL_TIMEOUT),
                        )
                    }
                }
                _ => (admission.data.acquire(queue_deadline).await, None),
            };
            let Some(_permit) = permit else {
                return Ok(());
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(());
            }
            match mux.connect(authority, deadline).await {
                Ok(stream) => {
                    if let Err(error) = write
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                    {
                        stream.reset().await;
                        return Err(error);
                    }
                    stream.relay(read, write, deadline).await
                }
                Err(_) => response(&mut write, "502 Bad Gateway", "text/plain", b"").await,
            }
        }
        Request::Pac => {
            let pac = loopback_pac(endpoint).ok_or_else(|| invalid("invalid AOA PAC endpoint"))?;
            response(
                &mut write,
                "200 OK",
                "application/x-ns-proxy-autoconfig",
                pac.as_bytes(),
            )
            .await
        }
        Request::Health => match health(mux).await {
            Ok(()) => response(&mut write, "200 OK", "text/plain", b"ok").await,
            Err(_) => response(&mut write, "502 Bad Gateway", "text/plain", b"").await,
        },
        Request::Unsupported => {
            response(&mut write, "405 Method Not Allowed", "text/plain", b"").await
        }
        Request::Missing => response(&mut write, "404 Not Found", "text/plain", b"").await,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Connect(String),
    Probe(String),
    LegacyProbe(String),
    Pac,
    Health,
    Missing,
    Unsupported,
}

async fn request(read: &mut BufReader<impl AsyncRead + Unpin>) -> io::Result<Request> {
    let mut bounded = read.take(HEADER_LIMIT as u64);
    let mut line = Vec::new();
    bounded.read_until(b'\n', &mut line).await?;
    let request = parse_request(&line)?;
    let candidate = line == b"CONNECT www.cloudflare.com:443 HTTP/1.1\r\n";
    let mut legacy_probe = candidate;
    let mut probe = candidate;
    let mut headers = 0;
    loop {
        line.clear();
        bounded.read_until(b'\n', &mut line).await?;
        if line == b"\r\n" {
            return Ok(match request {
                Request::Connect(authority) if probe && headers == 2 => Request::Probe(authority),
                Request::Connect(authority) if legacy_probe && headers == 1 => {
                    Request::LegacyProbe(authority)
                }
                request => request,
            });
        }
        if !line.ends_with(b"\r\n") {
            return Err(invalid("invalid proxy request headers"));
        }
        legacy_probe &= headers == 0 && line == PROBE_HOST;
        probe &= match headers {
            0 => line == PROBE_HOST,
            1 => line == PROBE_AGENT,
            _ => false,
        };
        headers += 1;
    }
}

fn parse_request(line: &[u8]) -> io::Result<Request> {
    let line = std::str::from_utf8(line)
        .ok()
        .and_then(|line| line.strip_suffix("\r\n"))
        .ok_or_else(|| invalid("invalid proxy request line"))?;
    let mut words = line.split(' ');
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some(method), Some(target), Some("HTTP/1.0" | "HTTP/1.1"), None) => match (method, target)
        {
            ("CONNECT", authority) if valid_authority(authority) => {
                Ok(Request::Connect(authority.to_owned()))
            }
            ("CONNECT", _) => Err(invalid("invalid CONNECT authority")),
            ("GET", "/" | "/proxy.pac") => Ok(Request::Pac),
            ("GET", "/health") => Ok(Request::Health),
            ("GET", _) => Ok(Request::Missing),
            _ => Ok(Request::Unsupported),
        },
        _ => Err(invalid("invalid proxy request line")),
    }
}

fn valid_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    if !(1..=5).contains(&port.len())
        || !port.bytes().all(|byte| byte.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|port| port > 0)
    {
        return false;
    }
    if let Some(ip) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

async fn response(
    write: &mut (impl AsyncWrite + Unpin),
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    write.write_all(body).await?;
    write.shutdown().await
}

fn timed_out(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "AOA connection cancelled")
}
