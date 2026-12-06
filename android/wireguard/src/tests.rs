use super::*;
use crate::{
    packet::{IpFrame, peer_ip, udp_packet},
    relay::{IpDevice, Policy},
};
use boringtun::{
    noise::{Tunn, TunnResult},
    x25519::PublicKey,
};
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    socket::tcp,
    time::Instant as StackInstant,
    wire::{HardwareAddress, IpCidr, IpProtocol},
};
use std::{
    collections::VecDeque,
    net::{IpAddr, TcpListener, TcpStream},
    time::Instant,
};

fn private_key() -> StaticSecret {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).unwrap();
    StaticSecret::from(bytes)
}

const CLIENT: u8 = 2;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Client {
    udp: UdpSocket,
    tunnel: Tunn,
    iface: Interface,
    sockets: SocketSet<'static>,
    device: IpDevice,
    other_packets: VecDeque<Vec<u8>>,
    origin: Instant,
}

impl Client {
    fn new(server: SocketAddr, server_key: PublicKey, own_key: StaticSecret) -> Self {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.connect(server).unwrap();
        udp.set_nonblocking(true).unwrap();
        let buffers = socket2::SockRef::from(&udp);
        let _ = buffers.set_recv_buffer_size(512 * 1024);
        let _ = buffers.set_send_buffer_size(512 * 1024);
        let tunnel = Tunn::new(own_key, server_key, None, None, 1, None);
        let mut device = IpDevice::default();
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = 2175;
        let mut iface = Interface::new(config, &mut device, StackInstant::ZERO);
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(peer_ip(CLIENT, false).into(), 24))
                .unwrap();
            addresses
                .push(IpCidr::new(peer_ip(CLIENT, true).into(), 64))
                .unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(DNS_IP).unwrap();
        let IpAddr::V6(gateway) = peer_ip(1, true) else {
            unreachable!()
        };
        iface.routes_mut().add_default_ipv6_route(gateway).unwrap();
        Self {
            udp,
            tunnel,
            iface,
            sockets: SocketSet::new(Vec::new()),
            device,
            other_packets: VecDeque::new(),
            origin: Instant::now(),
        }
    }

    fn handshake(&mut self) {
        let mut buffer = [0u8; 1500];
        let TunnResult::WriteToNetwork(bytes) =
            self.tunnel.format_handshake_initiation(&mut buffer, false)
        else {
            panic!("reference client could not initiate a WireGuard handshake")
        };
        self.udp.send(bytes).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while self.tunnel.stats().0.is_none() {
            assert!(Instant::now() < deadline, "handshake deadline");
            self.pump();
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn send_ip(&mut self, frame: &[u8]) {
        let mut buffer = [0u8; 1500];
        if let TunnResult::WriteToNetwork(bytes) = self.tunnel.encapsulate(frame, &mut buffer) {
            self.udp.send(bytes).unwrap();
        }
    }

    fn pump(&mut self) {
        let mut datagram = [0u8; 1500];
        let mut decoded = [0u8; 1500];
        let now = StackInstant::from_micros(self.origin.elapsed().as_micros() as i64);
        while let Ok(size) = self.udp.recv(&mut datagram) {
            match self
                .tunnel
                .decapsulate(None, &datagram[..size], &mut decoded)
            {
                TunnResult::WriteToNetwork(bytes) => {
                    self.udp.send(bytes).unwrap();
                    while let TunnResult::WriteToNetwork(bytes) =
                        self.tunnel.decapsulate(None, &[], &mut decoded)
                    {
                        self.udp.send(bytes).unwrap();
                    }
                }
                TunnResult::WriteToTunnelV4(frame, _) | TunnResult::WriteToTunnelV6(frame, _) => {
                    let packet = IpFrame::parse(frame).unwrap();
                    if packet.header.next_header() == IpProtocol::Tcp {
                        self.device.rx = Some(frame.to_vec());
                        self.iface
                            .poll_ingress_single(now, &mut self.device, &mut self.sockets);
                    } else {
                        self.other_packets.push_back(frame.to_vec());
                    }
                }
                TunnResult::Done => {}
                TunnResult::Err(error) => {
                    panic!("unexpected reference client receive error: {error:?}")
                }
            }
        }
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        while let Some(frame) = self.device.tx.pop_front() {
            self.send_ip(&frame);
        }
    }

    fn next_non_tcp(&mut self) -> Vec<u8> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump();
            if let Some(packet) = self.other_packets.pop_front() {
                return packet;
            }
            assert!(Instant::now() < deadline, "non-TCP response deadline");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn no_non_tcp(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump();
            assert!(
                self.other_packets.is_empty(),
                "unexpected UDP or ICMP reply"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn connect(&mut self, endpoint: SocketAddr, port: u16) -> SocketHandle {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64 * 1024]),
            tcp::SocketBuffer::new(vec![0; 64 * 1024]),
        );
        socket.set_congestion_control(tcp::CongestionControl::Reno);
        socket
            .connect(
                self.iface.context(),
                (endpoint.ip(), endpoint.port()),
                (peer_ip(CLIENT, endpoint.is_ipv6()), port),
            )
            .unwrap();
        self.sockets.add(socket)
    }

    fn exchange_tcp(&mut self, requests: Vec<(SocketAddr, Vec<u8>, Vec<u8>)>) {
        let mut streams: Vec<_> = requests
            .into_iter()
            .enumerate()
            .map(|(index, (endpoint, request, expect))| {
                (
                    self.connect(endpoint, 20000 + index as u16),
                    request,
                    expect,
                    0,
                    Vec::new(),
                )
            })
            .collect();
        let deadline = Instant::now() + TIMEOUT;
        while !streams.is_empty() {
            self.pump();
            streams.retain_mut(|(handle, request, expect, sent, received)| {
                let socket = self.sockets.get_mut::<tcp::Socket>(*handle);
                if *sent < request.len() && socket.can_send() {
                    *sent += socket.send_slice(&request[*sent..]).unwrap();
                }
                if socket.can_recv() {
                    socket
                        .recv(|bytes| {
                            received.extend_from_slice(bytes);
                            (bytes.len(), ())
                        })
                        .unwrap();
                }
                if received.len() >= expect.len() {
                    assert_eq!(received, expect);
                    socket.close();
                    false
                } else {
                    assert!(socket.is_active(), "TCP flow reset before echo completed: request={}, sent={}, received={}, state={:?}", request.len(), *sent, received.len(), socket.state());
                    true
                }
            });
            assert!(
                Instant::now() < deadline,
                "parallel TCP deadline (sent, received): {:?}",
                streams
                    .iter()
                    .map(|(_, _, _, sent, received)| (*sent, received.len()))
                    .collect::<Vec<_>>()
            );
            thread::sleep(Duration::from_millis(1));
        }
        self.pump();
    }
}

fn start(policy: Policy, resolve_dns: DnsResolver) -> (Server, Client) {
    let server_private = private_key();
    let server_public = PublicKey::from(&server_private);
    let client_private = private_key();
    let (server, addr) = Server::start_with_policy(
        "127.0.0.1:0".parse().unwrap(),
        server_private,
        resolve_dns,
        policy,
    )
    .unwrap();
    assert!(server.set_peer(CLIENT, PublicKey::from(&client_private).to_bytes()));
    let mut client = Client::new(addr, server_public, client_private);
    client.handshake();
    (server, client)
}

fn loopback_policy() -> Policy {
    Policy {
        allow_loopback: true,
        ..Policy::default()
    }
}

fn tcp_echo(stream: TcpStream) {
    let mut reader = stream.try_clone().unwrap();
    let mut writer = stream;
    io::copy(&mut reader, &mut writer).unwrap();
}

fn echo_listener(addr: &str, connections: usize) -> SocketAddr {
    let listener = TcpListener::bind(addr).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().take(connections) {
            thread::spawn(move || tcp_echo(stream.unwrap()));
        }
    });
    addr
}

#[test]
fn reference_client_parallel_ipv4_and_ipv6_tcp_echo() {
    let server4 = echo_listener("127.0.0.1:0", 20);
    let server6 = echo_listener("[::1]:0", 1);
    let (server, mut client) = start(loopback_policy(), Arc::new(|_| None));
    let mut requests: Vec<_> = (0..20)
        .map(|number| {
            (
                server4,
                vec![number; 128 * 1024 + 7],
                vec![number; 128 * 1024 + 7],
            )
        })
        .collect();
    requests.push((
        server6,
        b"IPv6 over WireGuard".to_vec(),
        b"IPv6 over WireGuard".to_vec(),
    ));
    client.exchange_tcp(requests);
    let stats = server.peer_stats(CLIENT);
    assert!(stats.handshake_millis > 0 && stats.rx_bytes > 2_000_000 && stats.tx_bytes > 2_000_000);
    assert_eq!(
        stats.endpoint_ip,
        Some(client.udp.local_addr().unwrap().ip())
    );
    assert!(
        stats
            .handshake_age
            .is_some_and(|age| age < Duration::from_secs(180))
    );
}

#[test]
fn reference_client_udp_echo_nat_expiry_spoof_and_peer_revocation() {
    let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
    echo.set_read_timeout(Some(TIMEOUT)).unwrap();
    let destination = echo.local_addr().unwrap();
    let echo_worker = thread::spawn(move || {
        for _ in 0..3 {
            let mut frame = [0; 1500];
            let (size, source) = echo.recv_from(&mut frame).unwrap();
            echo.send_to(&frame[..size], source).unwrap();
        }
    });
    let (server, mut client) = start(
        Policy {
            udp_idle: Duration::from_millis(150),
            ..loopback_policy()
        },
        Arc::new(|_| None),
    );
    let source = SocketAddr::new(peer_ip(CLIENT, false), 42354);
    let spoof = SocketAddr::new(peer_ip(CLIENT + 1, false), source.port());
    let mut datagram = vec![0x5a; 1320];
    datagram[..5].copy_from_slice(&[0xc0, 0, 0, 0, 1]);
    client.send_ip(&udp_packet(spoof, destination, &datagram).unwrap());
    client.no_non_tcp(Duration::from_millis(20));
    assert_eq!(server.peer_stats(CLIENT).rx_bytes, 0);

    for index in 0..3 {
        datagram[120] = index;
        client.send_ip(&udp_packet(source, destination, &datagram).unwrap());
        let response = client.next_non_tcp();
        let (from, to, bytes) = IpFrame::parse(&response).unwrap().udp().unwrap();
        assert_eq!(
            (from, to, bytes),
            (destination, source, datagram.as_slice())
        );
        if index == 1 {
            assert_eq!(server.call(Command::UdpFlows), Some(1));
            let deadline = Instant::now() + TIMEOUT;
            while server.call(Command::UdpFlows) != Some(0) {
                assert!(
                    Instant::now() < deadline,
                    "UDP session idle expiry deadline"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    echo_worker.join().unwrap();
    assert_eq!(server.call(Command::UdpFlows), Some(1));
    server.remove_peer(CLIENT);
    assert_eq!(server.call(Command::UdpFlows), Some(0));
    assert_eq!(server.peer_stats(CLIENT).handshake_millis, 0);
    client.send_ip(&udp_packet(source, destination, &datagram).unwrap());
    client.no_non_tcp(Duration::from_millis(100));
}

const DNS_QUERY: &[u8] = &[
    0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c',
    b'o', b'm', 0, 0, 1, 0, 1,
];

fn mock_dns_answer(query: &[u8]) -> Vec<u8> {
    let mut answer = query.to_vec();
    answer[2] |= 0x80;
    answer[3] = 0x80;
    answer[7] = 50;
    for address in 0..50 {
        answer.extend_from_slice(&[
            0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, address,
        ]);
    }
    answer
}

fn length_prefixed(bytes: &[u8]) -> Vec<u8> {
    [(bytes.len() as u16).to_be_bytes().as_slice(), bytes].concat()
}

#[test]
fn reference_client_dns_udp_truncation_and_tcp_retry() {
    let (_server, mut client) = start(
        Policy::default(),
        Arc::new(|query| Some(mock_dns_answer(query))),
    );
    let source = SocketAddr::new(peer_ip(CLIENT, false), 39153);
    let destination = SocketAddr::new(DNS_IP.into(), 53);
    client.send_ip(&udp_packet(source, destination, DNS_QUERY).unwrap());
    let response = client.next_non_tcp();
    let (from, to, reply) = IpFrame::parse(&response).unwrap().udp().unwrap();
    assert_eq!((from, to), (destination, source));
    assert_eq!(&reply[..2], &DNS_QUERY[..2]);
    assert_eq!(reply[2] & 0x82, 0x82);
    assert_eq!(&reply[12..], &DNS_QUERY[12..]);
    client.exchange_tcp(vec![(
        destination,
        length_prefixed(DNS_QUERY),
        length_prefixed(&mock_dns_answer(DNS_QUERY)),
    )]);
}

#[test]
fn reference_client_ipv6_udp_and_local_destination_rejection() {
    let echo = UdpSocket::bind("[::1]:0").unwrap();
    echo.set_read_timeout(Some(TIMEOUT)).unwrap();
    let destination = echo.local_addr().unwrap();
    let worker = thread::spawn(move || {
        let mut buffer = [0; 1500];
        let (size, source) = echo.recv_from(&mut buffer).unwrap();
        echo.send_to(&buffer[..size], source).unwrap();
    });
    let source = SocketAddr::new(peer_ip(CLIENT, true), 32600);
    let payload = vec![0x42; 1320];
    let (_server, mut client) = start(loopback_policy(), Arc::new(|_| None));
    client.send_ip(&udp_packet(source, destination, &payload).unwrap());
    let response = client.next_non_tcp();
    assert_eq!(
        IpFrame::parse(&response).unwrap().udp(),
        Some((destination, source, payload.as_slice()))
    );
    worker.join().unwrap();

    let (_other, mut client) = start(Policy::default(), Arc::new(|_| None));
    client.send_ip(&udp_packet(source, destination, &payload).unwrap());
    let response = client.next_non_tcp();
    let packet = IpFrame::parse(&response).unwrap();
    assert_eq!(packet.header.next_header(), IpProtocol::Icmpv6);
    assert_eq!(packet.header.dst_addr(), source.ip().into());
}

#[test]
fn reference_client_unreachable_ipv6_resets_during_connect_then_ipv4_works() {
    let refused = TcpListener::bind("[::1]:0").unwrap();
    let failed_address = refused.local_addr().unwrap();
    drop(refused);
    let echo4 = echo_listener("127.0.0.1:0", 1);
    let (_server, mut client) = start(loopback_policy(), Arc::new(|_| None));
    let handle = client.connect(failed_address, 42600);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        client.pump();
        match client.sockets.get::<tcp::Socket>(handle).state() {
            tcp::State::Closed => break,
            tcp::State::SynSent => {}
            state => panic!("unreachable upstream had acknowledged connection: {state:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "unreachable IPv6 SYN-RST deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }
    client.exchange_tcp(vec![(
        echo4,
        b"IPv4 fallback".to_vec(),
        b"IPv4 fallback".to_vec(),
    )]);
}

#[test]
fn reference_client_parallel_dns_requests_wait_for_workers() {
    let resolve = Arc::new(|query: &[u8]| {
        thread::sleep(Duration::from_millis(15));
        let mut answer = mock_dns_answer(query);
        answer[7] = 1;
        answer.truncate(query.len() + 16);
        Some(answer)
    });
    let (_server, mut client) = start(Policy::default(), resolve);
    let destination = SocketAddr::new(DNS_IP.into(), 53);
    for index in 0..40u8 {
        let mut query = DNS_QUERY.to_vec();
        query[1] = index;
        let source = SocketAddr::new(peer_ip(CLIENT, false), 45000 + u16::from(index));
        client.send_ip(&udp_packet(source, destination, &query).unwrap());
    }
    let mut answers = [false; 40];
    for _ in 0..answers.len() {
        let response = client.next_non_tcp();
        let (from, to, reply) = IpFrame::parse(&response).unwrap().udp().unwrap();
        assert_eq!(from, destination);
        let id = reply[1] as usize;
        assert_eq!(to.port(), 45000 + id as u16);
        assert!(!answers[id]);
        assert_eq!(reply[3] & 0x0f, 0, "unexpected DNS rcode");
        assert_eq!(reply[7], 1);
        answers[id] = true;
    }
    assert!(answers.into_iter().all(|answered| answered));
}

#[test]
fn test_peer_lease_isolated_from_regular_peers() {
    let server_key = private_key();
    let server_public = PublicKey::from(&server_key);
    let (server, address) = Server::start(
        "127.0.0.1:0".parse().unwrap(),
        server_key,
        Arc::new(|_| None),
    )
    .unwrap();
    let regular_key = private_key();
    let regular_public = *PublicKey::from(&regular_key).as_bytes();
    let temporary_key = private_key();
    let temporary_public = *PublicKey::from(&temporary_key).as_bytes();
    let regular = 3;

    assert!(server.set_peer(regular, regular_public));
    assert!(!server.add_test_peer(regular, temporary_public, TIMEOUT));
    assert!(!server.add_test_peer(CLIENT, regular_public, TIMEOUT));
    assert!(!server.add_test_peer(CLIENT, temporary_public, Duration::ZERO));
    assert!(!server.add_test_peer(CLIENT, temporary_public, Duration::from_secs(7201)));
    assert!(server.add_test_peer(CLIENT, temporary_public, TIMEOUT));
    assert!(!server.add_test_peer(4, *PublicKey::from(&private_key()).as_bytes(), TIMEOUT));
    assert!(!server.remove_test_peer(regular));
    assert!(!server.set_peer(CLIENT, regular_public));
    server.remove_peer(CLIENT); // The regular removal path cannot tear down the lease.
    Client::new(address, server_public, temporary_key).handshake();
    assert!(server.peer_stats(CLIENT).handshake_millis > 0);
    assert!(server.remove_test_peer(CLIENT));
    assert_eq!(server.peer_stats(CLIENT).handshake_millis, 0);

    // A different lease can occupy the slot; removal by the previous suffix cannot reach it.
    assert!(server.add_test_peer(4, temporary_public, Duration::from_millis(120)));
    assert!(!server.remove_test_peer(CLIENT));
    thread::sleep(Duration::from_millis(180));
    assert!(!server.remove_test_peer(4));
    assert!(server.add_test_peer(CLIENT, temporary_public, TIMEOUT));
    assert!(server.set_peer(regular, regular_public));
    assert!(!server.set_peer(4, regular_public)); // The regular peer is still registered.
}
