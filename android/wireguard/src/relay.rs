use crate::{
    DNS_IP, DnsResolver, MTU,
    dns::Dns,
    packet::{IpFrame, peer_ip, udp_packet, udp_payload_limit},
};
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::tcp,
    time::{Duration as StackDuration, Instant as StackInstant},
    wire::{HardwareAddress, IpCidr, IpProtocol, TcpControl},
};
use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, UdpSocket},
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

const TCP_STANDARD_BUFFER: usize = 32 * 1024;
const TCP_WIDE_RX_BUFFER: usize = 192 * 1024;
const TCP_WIDE_TX_BUFFER: usize = 384 * 1024;
const MAX_WIDE_TCP: usize = 14;
const PER_PEER_WIDE_TCP: usize = 7;
const MAX_TCP: usize = 128;
const MAX_UDP: usize = 256;
const PER_PEER_TCP: usize = 64;
const PER_PEER_UDP: usize = 64;
const MAX_DNS_UDP: usize = 192;
const PER_PEER_DNS_UDP: usize = 96;
const DNS_UDP_IDLE: Duration = Duration::from_secs(2);
const FRAME_QUEUE: usize = 128;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

// Reserve room for every standard flow even when all wide slots are in use.
const fn tcp_payload_capacity(flows: usize, wide: usize) -> usize {
    (flows - wide) * (2 * TCP_STANDARD_BUFFER) + wide * (TCP_WIDE_RX_BUFFER + TCP_WIDE_TX_BUFFER)
}
const _: () = assert!(tcp_payload_capacity(MAX_TCP, MAX_WIDE_TCP) <= 15 * 1024 * 1024);
const _: () =
    assert!(tcp_payload_capacity(PER_PEER_TCP, PER_PEER_WIDE_TCP) <= 15 * 1024 * 1024 / 2);

#[derive(Clone, Copy)]
pub struct Policy {
    pub udp_idle: Duration,
    #[cfg(test)]
    pub allow_loopback: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            udp_idle: Duration::from_secs(30),
            #[cfg(test)]
            allow_loopback: false,
        }
    }
}

impl Policy {
    fn allows(self, destination: SocketAddr) -> bool {
        let ip = destination.ip();
        #[cfg(test)]
        if self.allow_loopback && ip.is_loopback() {
            return true;
        }
        if ip == IpAddr::V4(DNS_IP) && destination.port() == 53 {
            return true;
        }
        match ip {
            IpAddr::V4(ip) => {
                let [first, second, ..] = ip.octets();
                !ip.is_private()
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && first != 0
                    && first < 224
                    && !(first == 100 && (64..128).contains(&second))
            }
            IpAddr::V6(ip) => {
                let [first, second, third, fourth, fifth, sixth, high, low] = ip.segments();
                if ip.to_ipv4().is_some()
                    || ip.is_multicast()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                {
                    return false;
                }
                if [first, second, third, fourth, fifth, sixth] == [0x64, 0xff9b, 0, 0, 0, 0] {
                    let octets = (u32::from(high) << 16 | u32::from(low)).to_be_bytes();
                    return self.allows(SocketAddr::new(
                        std::net::Ipv4Addr::from(octets).into(),
                        destination.port(),
                    )) && IpAddr::from(std::net::Ipv4Addr::from(octets))
                        != IpAddr::V4(DNS_IP);
                }
                (0x2000..0x4000).contains(&first)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct FlowKey {
    peer: u8,
    client: SocketAddr,
    remote: SocketAddr,
}

impl FlowKey {
    fn is_dns(self) -> bool {
        self.remote == SocketAddr::new(DNS_IP.into(), 53)
    }
}

struct ReactorWake(Arc<Notify>);
impl Wake for ReactorWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

pub struct Relay {
    iface: Interface,
    device: IpDevice,
    sockets: SocketSet<'static>,
    tcp: HashMap<FlowKey, TcpFlow>,
    udp: HashMap<FlowKey, UdpFlow>,
    dns_udp: HashMap<FlowKey, UdpFlow>,
    dns: Dns,
    policy: Policy,
    notify: Arc<Notify>,
    waker: Waker,
    events_rx: mpsc::Receiver<UdpEvent>,
    events_tx: mpsc::Sender<UdpEvent>,
    next_udp_id: u64,
    origin: Instant,
}

impl Relay {
    pub fn new(resolve_dns: DnsResolver, policy: Policy) -> io::Result<Self> {
        let mut device = IpDevice::default();
        let mut config = Config::new(HardwareAddress::Ip);
        let mut entropy = [0u8; 8];
        getrandom::fill(&mut entropy).map_err(io::Error::other)?;
        config.random_seed = u64::from_le_bytes(entropy);
        let mut iface = Interface::new(config, &mut device, StackInstant::ZERO);
        let gateway4 = DNS_IP;
        let IpAddr::V6(gateway6) = peer_ip(1, true) else {
            unreachable!()
        };
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(gateway4.into(), 24))
                .expect("one IPv4 interface address");
            addresses
                .push(IpCidr::new(gateway6.into(), 64))
                .expect("one IPv6 interface address");
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(gateway4)
            .expect("one IPv4 default route");
        iface
            .routes_mut()
            .add_default_ipv6_route(gateway6)
            .expect("one IPv6 default route");
        iface.set_any_ip(true);

        let notify = Arc::new(Notify::new());
        let waker = Waker::from(Arc::new(ReactorWake(notify.clone())));
        let (events_tx, events_rx) = mpsc::channel(FRAME_QUEUE);
        Ok(Self {
            iface,
            device,
            sockets: SocketSet::new(Vec::new()),
            tcp: HashMap::new(),
            udp: HashMap::new(),
            dns_udp: HashMap::new(),
            dns: Dns::new(resolve_dns),
            policy,
            notify,
            waker,
            events_rx,
            events_tx,
            next_udp_id: 1,
            origin: Instant::now(),
        })
    }

    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub fn next_poll(&mut self) -> Duration {
        let now = self.now();
        self.iface
            .poll_delay(now, &self.sockets)
            .map(|delay| Duration::from_micros(delay.total_micros()))
            .unwrap_or(Duration::from_secs(1))
    }

    pub async fn udp_event(&mut self) -> Option<UdpEvent> {
        self.events_rx.recv().await
    }

    pub fn accept_udp_event(&mut self, event: UdpEvent) {
        let flows = if event.key.is_dns() {
            &mut self.dns_udp
        } else {
            &mut self.udp
        };
        if !flows
            .get(&event.key)
            .is_some_and(|flow| flow.id == event.id)
        {
            return;
        }
        match event.result {
            UdpResult::Data(data) => {
                if self.device.tx.len() < FRAME_QUEUE
                    && let Some(packet) = udp_packet(event.key.remote, event.key.client, &data)
                {
                    self.device.tx.push_back(packet);
                }
            }
            UdpResult::Closed => {
                flows.remove(&event.key);
            }
            UdpResult::Unreachable => {
                if let Some(mut flow) = flows.remove(&event.key)
                    && self.device.tx.len() < FRAME_QUEUE
                {
                    self.device
                        .tx
                        .push_back(std::mem::take(&mut flow.unreachable));
                }
            }
        }
    }

    pub fn ingress(&mut self, peer: u8, packet: &[u8]) {
        let Some(frame) = IpFrame::parse(packet) else {
            return;
        };
        match frame.header.next_header() {
            IpProtocol::Tcp => {
                let Some((client, remote, control)) = frame.tcp() else {
                    return;
                };
                let key = FlowKey {
                    peer,
                    client,
                    remote,
                };
                if let Some(flow) = self.tcp.get(&key) {
                    if matches!(flow, TcpFlow::Dialing { .. }) {
                        if control == TcpControl::Rst {
                            self.tcp.remove(&key);
                        }
                        return;
                    }
                } else if control == TcpControl::Syn
                    && self.policy.allows(remote)
                    && self.tcp.len() < MAX_TCP
                    && self.tcp.keys().filter(|flow| flow.peer == peer).count() < PER_PEER_TCP
                {
                    let dns = self.dns.clone();
                    let wide = !key.is_dns() && self.can_use_wide_tcp_buffers(peer);
                    self.tcp.insert(
                        key,
                        TcpFlow::Dialing {
                            syn: packet.to_vec(),
                            wide,
                            worker: tokio::spawn(connect_upstream(key, dns)),
                        },
                    );
                    return;
                }
                let now = self.now();
                inject_tcp(
                    &mut self.iface,
                    &mut self.device,
                    &mut self.sockets,
                    now,
                    packet.to_vec(),
                );
            }
            IpProtocol::Udp => {
                let Some((client, remote, data)) = frame.udp() else {
                    return;
                };
                let key = FlowKey {
                    peer,
                    client,
                    remote,
                };
                let (flows, maximum, per_peer, idle) = if key.is_dns() {
                    (
                        &mut self.dns_udp,
                        MAX_DNS_UDP,
                        PER_PEER_DNS_UDP,
                        DNS_UDP_IDLE,
                    )
                } else {
                    (&mut self.udp, MAX_UDP, PER_PEER_UDP, self.policy.udp_idle)
                };
                if flows
                    .get(&key)
                    .is_some_and(|flow| flow.requests.is_closed())
                {
                    flows.remove(&key);
                }
                let can_create = flows.len() < maximum
                    && flows.keys().filter(|flow| flow.peer == peer).count() < per_peer;
                match flows.entry(key) {
                    Entry::Occupied(flow) => {
                        let _ = flow.get().requests.try_send(data.to_vec());
                    }
                    Entry::Vacant(entry) if can_create && self.policy.allows(remote) => {
                        let (requests, receiver) = mpsc::channel(8);
                        let _ = requests.try_send(data.to_vec());
                        let id = self.next_udp_id;
                        self.next_udp_id = self.next_udp_id.wrapping_add(1);
                        let worker = tokio::spawn(udp_worker(
                            key,
                            id,
                            receiver,
                            self.events_tx.clone(),
                            self.dns.clone(),
                            idle,
                        ));
                        entry.insert(UdpFlow {
                            requests,
                            worker,
                            id,
                            unreachable: frame.unreachable(),
                        });
                    }
                    Entry::Vacant(_) if self.device.tx.len() < FRAME_QUEUE => {
                        self.device.tx.push_back(frame.unreachable());
                    }
                    Entry::Vacant(_) => {}
                }
            }
            _ => {}
        }
    }

    fn can_use_wide_tcp_buffers(&self, peer: u8) -> bool {
        let wide = self.tcp.iter().filter(|(_, flow)| flow.uses_wide_buffers());
        wide.clone().count() < MAX_WIDE_TCP
            && wide.filter(|(key, _)| key.peer == peer).count() < PER_PEER_WIDE_TCP
    }

    pub fn drive(&mut self) {
        let now = self.now();
        let context = &mut Context::from_waker(&self.waker);
        for (key, flow) in &mut self.tcp {
            // Delay the SYN-ACK until the upstream connection succeeds. An unreachable IPv6
            // destination then gets a SYN-RST and the client can race or fall back to IPv4.
            if let TcpFlow::Dialing { syn, wide, worker } = flow {
                if self.device.tx.len() >= FRAME_QUEUE {
                    continue;
                }
                let Poll::Ready(result) = Pin::new(worker).poll(context) else {
                    continue;
                };
                let syn = std::mem::take(syn);
                *flow = match result {
                    Ok(Ok(stream)) => {
                        TcpConnection::new(key.remote, stream, &mut self.sockets, *wide)
                            .map_or(TcpFlow::Failed, TcpFlow::Relaying)
                    }
                    _ => TcpFlow::Failed,
                };
                inject_tcp(
                    &mut self.iface,
                    &mut self.device,
                    &mut self.sockets,
                    now,
                    syn,
                );
            }
            if let TcpFlow::Relaying(connection) = flow {
                connection.drive(
                    self.sockets.get_mut::<tcp::Socket>(connection.handle),
                    context,
                );
            }
        }
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        // If the packet queue filled, leave any unsent RSTs/FINs in the stack.
        if self.device.tx.len() < FRAME_QUEUE {
            self.tcp.retain(|_, flow| match flow {
                TcpFlow::Dialing { .. } => true,
                TcpFlow::Failed => false,
                TcpFlow::Relaying(connection) => {
                    if matches!(
                        self.sockets.get::<tcp::Socket>(connection.handle).state(),
                        tcp::State::Closed | tcp::State::Listen
                    ) {
                        self.sockets.remove(connection.handle);
                        false
                    } else {
                        true
                    }
                }
            });
        }
    }

    pub fn take_packet(&mut self) -> Option<Vec<u8>> {
        self.device.tx.pop_front()
    }

    #[cfg(test)]
    pub fn udp_flows(&self) -> usize {
        self.udp.len() + self.dns_udp.len()
    }

    pub fn remove_peer(&mut self, peer: u8) {
        self.tcp.retain(|key, flow| {
            if key.peer == peer {
                if let TcpFlow::Relaying(connection) = flow {
                    self.sockets.remove(connection.handle);
                }
                false
            } else {
                true
            }
        });
        self.udp.retain(|key, _| key.peer != peer);
        self.dns_udp.retain(|key, _| key.peer != peer);
    }

    fn now(&self) -> StackInstant {
        StackInstant::from_micros(self.origin.elapsed().as_micros() as i64)
    }
}

#[derive(Default)]
pub(crate) struct IpDevice {
    pub(crate) rx: Option<Vec<u8>>,
    pub(crate) tx: VecDeque<Vec<u8>>,
}

impl Device for IpDevice {
    type RxToken<'a> = OwnedFrame;
    type TxToken<'a> = FrameWriter<'a>;

    fn receive(&mut self, _: StackInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.tx.len() == FRAME_QUEUE {
            return None;
        }
        Some((OwnedFrame(self.rx.take()?), FrameWriter(&mut self.tx)))
    }

    fn transmit(&mut self, _: StackInstant) -> Option<Self::TxToken<'_>> {
        (self.tx.len() < FRAME_QUEUE).then_some(FrameWriter(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = MTU;
        capabilities.max_burst_size = Some(FRAME_QUEUE);
        capabilities
    }
}

pub(crate) struct OwnedFrame(Vec<u8>);
impl RxToken for OwnedFrame {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, receive: F) -> R {
        receive(&self.0)
    }
}

pub(crate) struct FrameWriter<'a>(&'a mut VecDeque<Vec<u8>>);
impl TxToken for FrameWriter<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, length: usize, transmit: F) -> R {
        let mut frame = vec![0; length];
        let result = transmit(&mut frame);
        self.0.push_back(frame);
        result
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

type Stream = Box<dyn AsyncStream>;

enum TcpFlow {
    Dialing {
        syn: Vec<u8>,
        wide: bool,
        worker: JoinHandle<io::Result<Stream>>,
    },
    Relaying(TcpConnection),
    Failed,
}

impl TcpFlow {
    fn uses_wide_buffers(&self) -> bool {
        match self {
            Self::Dialing { wide, .. } => *wide,
            Self::Relaying(connection) => connection.wide,
            Self::Failed => false,
        }
    }
}

impl Drop for TcpFlow {
    fn drop(&mut self) {
        if let Self::Dialing { worker, .. } = self {
            worker.abort();
        }
    }
}

async fn connect_upstream(key: FlowKey, dns: Dns) -> io::Result<Stream> {
    if key.is_dns() {
        let (stream, responder) = tokio::io::duplex(4096);
        tokio::spawn(dns.serve_tcp(responder));
        return Ok(Box::new(stream));
    }
    // UDP connect requests routing without sending anything, including to local listeners.
    drop(upstream_udp(key.remote)?);
    let socket = timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(key.remote)).await??;
    socket.set_nodelay(true)?;
    Ok(Box::new(socket))
}

fn inject_tcp(
    iface: &mut Interface,
    device: &mut IpDevice,
    sockets: &mut SocketSet<'static>,
    now: StackInstant,
    packet: Vec<u8>,
) {
    device.rx = Some(packet);
    iface.poll_ingress_single(now, device, sockets);
    device.rx = None;
}

struct TcpConnection {
    handle: SocketHandle,
    stream: Stream,
    upstream_shutdown: bool,
    wide: bool,
}

impl TcpConnection {
    fn new(
        remote: SocketAddr,
        stream: Stream,
        sockets: &mut SocketSet<'static>,
        wide: bool,
    ) -> Option<Self> {
        let (rx_capacity, tx_capacity) = if wide {
            (TCP_WIDE_RX_BUFFER, TCP_WIDE_TX_BUFFER)
        } else {
            (TCP_STANDARD_BUFFER, TCP_STANDARD_BUFFER)
        };
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; rx_capacity]),
            tcp::SocketBuffer::new(vec![0; tx_capacity]),
        );
        socket.set_congestion_control(tcp::CongestionControl::Cubic);
        // Full flights still coalesce ACKs during the receive batch. Bound the wait for
        // an isolated segment or the end of a flight on this short Direct hop.
        socket.set_ack_delay(Some(StackDuration::from_millis(2)));
        socket.set_timeout(Some(StackDuration::from_secs(300)));
        socket.set_keep_alive(Some(StackDuration::from_secs(60)));
        socket.listen((remote.ip(), remote.port())).ok()?;
        Some(Self {
            handle: sockets.add(socket),
            stream,
            upstream_shutdown: false,
            wide,
        })
    }

    fn drive(&mut self, socket: &mut tcp::Socket<'_>, cx: &mut Context<'_>) {
        if !socket.is_active() || socket.state() == tcp::State::SynReceived {
            return;
        }
        let mut stream = Pin::new(self.stream.as_mut());

        while socket.can_recv() {
            let poll = socket.recv(|data| {
                let poll = stream.as_mut().poll_write(cx, data);
                let used = match &poll {
                    Poll::Ready(Ok(size)) => *size,
                    _ => 0,
                };
                (used, poll)
            });
            match poll {
                Ok(Poll::Ready(Ok(size))) if size > 0 => {}
                Ok(Poll::Pending) => break,
                _ => {
                    socket.abort();
                    return;
                }
            }
        }

        if !self.upstream_shutdown && !socket.may_recv() {
            match stream.as_mut().poll_shutdown(cx) {
                Poll::Ready(Ok(())) => self.upstream_shutdown = true,
                Poll::Ready(Err(_)) => {
                    socket.abort();
                    return;
                }
                Poll::Pending => {}
            }
        }

        while socket.can_send() {
            let poll = socket.send(|space| {
                let mut read = ReadBuf::new(space);
                let poll = stream.as_mut().poll_read(cx, &mut read);
                (read.filled().len(), poll.map_ok(|()| read.filled().len()))
            });
            match poll {
                Ok(Poll::Ready(Ok(0))) => {
                    socket.close();
                    break;
                }
                Ok(Poll::Ready(Ok(_))) => {}
                Ok(Poll::Pending) => break,
                _ => {
                    socket.abort();
                    return;
                }
            }
        }
    }
}

struct UdpFlow {
    requests: mpsc::Sender<Vec<u8>>,
    worker: JoinHandle<()>,
    id: u64,
    unreachable: Vec<u8>,
}

impl Drop for UdpFlow {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

pub struct UdpEvent {
    key: FlowKey,
    id: u64,
    result: UdpResult,
}

enum UdpResult {
    Data(Vec<u8>),
    Closed,
    Unreachable,
}

async fn udp_worker(
    key: FlowKey,
    id: u64,
    mut requests: mpsc::Receiver<Vec<u8>>,
    events: mpsc::Sender<UdpEvent>,
    dns: Dns,
    idle: Duration,
) {
    let limit = udp_payload_limit(key.remote.is_ipv6());
    let result = if key.is_dns() {
        while let Ok(Some(request)) = timeout(idle, requests.recv()).await {
            if let Some(data) = dns.answer(request, Some(limit)).await {
                let _ = events.try_send(UdpEvent {
                    key,
                    id,
                    result: UdpResult::Data(data),
                });
            }
        }
        Ok(())
    } else {
        relay_datagrams(key, id, &mut requests, &events, idle, limit).await
    };
    requests.close();
    let result = if result.is_ok() {
        UdpResult::Closed
    } else {
        UdpResult::Unreachable
    };
    let _ = events.send(UdpEvent { key, id, result }).await;
}

async fn relay_datagrams(
    key: FlowKey,
    id: u64,
    requests: &mut mpsc::Receiver<Vec<u8>>,
    events: &mpsc::Sender<UdpEvent>,
    idle: Duration,
    limit: usize,
) -> io::Result<()> {
    let socket = UdpSocket::from_std(upstream_udp(key.remote)?)?;
    let mut response = [0u8; MTU + 1];
    let expiry = sleep_until(Instant::now() + idle);
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            () = &mut expiry => return Ok(()),
            request = requests.recv() => {
                let Some(request) = request else { return Ok(()) };
                timeout(idle, socket.send(&request)).await??;
            }
            result = socket.recv(&mut response) => {
                let length = result?;
                if length <= limit {
                    let result = UdpResult::Data(response[..length].to_vec());
                    let _ = events.try_send(UdpEvent { key, id, result });
                }
            }
        }
        expiry.as_mut().reset(Instant::now() + idle);
    }
}

fn upstream_udp(destination: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let udp = std::net::UdpSocket::bind(if destination.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })?;
    udp.connect(destination)?;
    if udp.local_addr()?.ip() == destination.ip() && !(cfg!(test) && destination.ip().is_loopback())
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    udp.set_nonblocking(true)?;
    Ok(udp)
}
