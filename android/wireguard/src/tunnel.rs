use crate::{Command, MAX_PEERS, MTU, PeerStats, packet::peer_ip, relay::Relay, udp_send::UdpSend};
use boringtun::{
    noise::{Packet, Tunn, TunnResult, handshake::parse_handshake_anon, rate_limiter::RateLimiter},
    x25519::{PublicKey, StaticSecret},
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::mpsc,
    time::{Instant, MissedTickBehavior, interval, sleep},
};

pub(crate) const WIREGUARD_OVERHEAD: usize = 32;
const MAX_DATAGRAM: usize = MTU.next_multiple_of(16) + WIREGUARD_OVERHEAD;
const HANDSHAKES_PER_SECOND: u64 = 64;
const MAX_RX_BATCH: usize = 32;

struct Peer {
    index: u32,
    key: PublicKey,
    tunnel: Tunn,
    endpoint: Option<SocketAddr>,
    last_handshake: Option<Instant>,
    stats: PeerStats,
}

struct Peers {
    private_key: StaticSecret,
    public_key: PublicKey,
    rate_limiter: Arc<RateLimiter>,
    peers: HashMap<u8, Peer>,
    next_index: u32,
    attempted_handshakes: u64,
}

impl Peers {
    fn new(private_key: StaticSecret) -> Self {
        let public_key = PublicKey::from(&private_key);
        Self {
            private_key,
            public_key,
            rate_limiter: Arc::new(RateLimiter::new(&public_key, HANDSHAKES_PER_SECOND)),
            peers: HashMap::new(),
            next_index: 1,
            attempted_handshakes: 0,
        }
    }

    fn set_peer(
        &mut self,
        suffix: u8,
        key: [u8; 32],
        relay: &mut Relay,
        send: &mut UdpSend,
    ) -> bool {
        if !(2..=254).contains(&suffix) {
            return false;
        }
        let key = PublicKey::from(key);
        if key == self.public_key
            || !self.private_key.diffie_hellman(&key).was_contributory()
            || self
                .peers
                .iter()
                .any(|(existing, peer)| *existing != suffix && peer.key == key)
        {
            return false;
        }
        if let Some(existing) = self.peers.get(&suffix) {
            if existing.key == key {
                return true;
            }
            self.remove_peer(suffix, relay, send);
        } else if self.peers.len() == MAX_PEERS {
            return false;
        }
        let index = self.next_index;
        self.next_index = (index % 0x00ff_ffff) + 1;
        let tunnel = Tunn::new(
            self.private_key.clone(),
            key,
            None,
            None,
            index,
            Some(self.rate_limiter.clone()),
        );
        self.peers.insert(
            suffix,
            Peer {
                index,
                key,
                tunnel,
                endpoint: None,
                last_handshake: None,
                stats: PeerStats::default(),
            },
        );
        true
    }

    fn remove_peer(&mut self, suffix: u8, relay: &mut Relay, send: &mut UdpSend) {
        if let Some(peer) = self.peers.remove(&suffix) {
            send.cancel_peer(peer.index);
        }
        relay.remove_peer(suffix);
    }

    fn ingress(
        &mut self,
        send: &mut UdpSend,
        relay: &mut Relay,
        from: SocketAddr,
        ciphertext: &[u8],
    ) {
        if ciphertext.len() > MAX_DATAGRAM {
            return;
        }
        let mut buffer = [0u8; MAX_DATAGRAM];
        let init = ciphertext.first() == Some(&1);
        let parsed = if init {
            match self
                .rate_limiter
                .verify_packet(Some(from.ip()), ciphertext, &mut buffer)
            {
                Ok(packet) => packet,
                Err(TunnResult::WriteToNetwork(cookie)) => {
                    send.cookie(from, cookie);
                    return;
                }
                Err(_) => return,
            }
        } else {
            let Ok(packet) = Tunn::parse_incoming_packet(ciphertext) else {
                return;
            };
            packet
        };

        let match_index = match parsed {
            Packet::HandshakeInit(init) => {
                if self.attempted_handshakes >= 2 * HANDSHAKES_PER_SECOND {
                    return;
                }
                self.attempted_handshakes += 1;
                let Ok(handshake) =
                    parse_handshake_anon(&self.private_key, &self.public_key, &init)
                else {
                    return;
                };
                let address = PublicKey::from(handshake.peer_static_public);
                self.peers
                    .iter()
                    .find_map(|(&suffix, peer)| (peer.key == address).then_some(suffix))
            }
            Packet::HandshakeResponse(response) => self.find_index(response.receiver_idx),
            Packet::PacketCookieReply(cookie) => self.find_index(cookie.receiver_idx),
            Packet::PacketData(data) => self.find_index(data.receiver_idx),
        };
        let Some(suffix) = match_index else { return };
        let Some(peer) = self.peers.get_mut(&suffix) else {
            return;
        };
        let mut flush = false;
        match peer
            .tunnel
            .decapsulate(Some(from.ip()), ciphertext, &mut buffer)
        {
            TunnResult::WriteToNetwork(packet) => {
                if (init && packet.first() == Some(&2))
                    || (ciphertext.first() == Some(&2) && packet.first() == Some(&4))
                {
                    peer.stats.handshake_millis = unix_millis();
                    peer.last_handshake = Some(Instant::now());
                    peer.update_endpoint(from, send);
                    flush = true;
                }
                peer.send(send, from, packet);
            }
            TunnResult::WriteToTunnelV4(ip, source)
                if IpAddr::V4(source) == peer_ip(suffix, false) =>
            {
                peer.update_endpoint(from, send);
                peer.stats.rx_bytes = peer.stats.rx_bytes.saturating_add(ip.len() as u64);
                relay.ingress(suffix, ip);
            }
            TunnResult::WriteToTunnelV6(ip, source)
                if IpAddr::V6(source) == peer_ip(suffix, true) =>
            {
                peer.update_endpoint(from, send);
                peer.stats.rx_bytes = peer.stats.rx_bytes.saturating_add(ip.len() as u64);
                relay.ingress(suffix, ip);
            }
            TunnResult::Done
                if ciphertext.first() == Some(&4) && ciphertext.len() == WIREGUARD_OVERHEAD =>
            {
                // A zero-length data message still authenticated the peer.
                peer.update_endpoint(from, send);
            }
            _ => {}
        }
        if flush {
            while let TunnResult::WriteToNetwork(packet) =
                peer.tunnel.decapsulate(None, &[], &mut buffer)
            {
                peer.send(send, from, packet);
            }
        }
    }

    fn find_index(&self, receiver: u32) -> Option<u8> {
        self.peers
            .iter()
            .find_map(|(&suffix, peer)| (peer.index == receiver >> 8).then_some(suffix))
    }

    fn egress(&mut self, send: &mut UdpSend, packet: &[u8]) {
        let Some(destination) = Tunn::dst_address(packet) else {
            return;
        };
        let Some(peer) = self.peers.iter_mut().find_map(|(&suffix, peer)| {
            (peer_ip(suffix, destination.is_ipv6()) == destination).then_some(peer)
        }) else {
            return;
        };
        let Some(endpoint) = peer.endpoint else {
            return;
        };
        let mut buffer = [0u8; MAX_DATAGRAM];
        if let TunnResult::WriteToNetwork(packet) = peer.tunnel.encapsulate(packet, &mut buffer) {
            peer.send(send, endpoint, packet);
        }
    }

    fn tick(&mut self, send: &mut UdpSend) {
        self.rate_limiter.reset_count();
        self.attempted_handshakes = 0;
        let mut buffer = [0u8; MAX_DATAGRAM];
        for peer in self.peers.values_mut() {
            if let Some(endpoint) = peer.endpoint
                && let TunnResult::WriteToNetwork(packet) = peer.tunnel.update_timers(&mut buffer)
            {
                peer.send(send, endpoint, packet);
            }
        }
    }
}

impl Peer {
    fn update_endpoint(&mut self, from: SocketAddr, send: &mut UdpSend) {
        if self.endpoint != Some(from) {
            send.cancel_peer(self.index);
            self.endpoint = Some(from);
        }
    }

    fn send(&mut self, send: &mut UdpSend, destination: SocketAddr, ciphertext: &[u8]) {
        if send.submit(self.index, destination, ciphertext) && ciphertext.first() == Some(&4) {
            self.record_tx(ciphertext.len().saturating_sub(WIREGUARD_OVERHEAD) as u64);
        }
    }

    fn record_tx(&mut self, bytes: u64) {
        self.stats.tx_bytes = self.stats.tx_bytes.saturating_add(bytes);
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn run(
    socket: tokio::net::UdpSocket,
    send_socket: UdpSocket,
    private_key: StaticSecret,
    mut relay: Relay,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut peers = Peers::new(private_key);
    let mut send = UdpSend::new(send_socket);
    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    let mut test_peer: Option<crate::test_peer::TestPeer> = None;
    let notify = relay.notifier();
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ciphertext = [0u8; MAX_DATAGRAM + 1];
    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    macro_rules! expire_test_peer {
        () => {
            if test_peer.as_ref().is_some_and(|peer| peer.expired()) {
                let peer = test_peer.take().unwrap();
                peers.remove_peer(peer.suffix, &mut relay, &mut send);
            }
        };
    }
    loop {
        let next_poll = Instant::now() + relay.next_poll();
        let next_poll = send
            .next_retry()
            .map_or(next_poll, |retry| next_poll.min(retry));
        tokio::select! {
            command = commands.recv() => {
                #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                expire_test_peer!();
                match command {
                Some(Command::SetPeer(suffix, key, reply)) => {
                    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                    if test_peer.as_ref().is_some_and(|peer| peer.suffix == suffix) {
                        let _ = reply.send(false);
                        continue;
                    }
                    let _ = reply.send(peers.set_peer(suffix, key, &mut relay, &mut send));
                }
                Some(Command::RemovePeer(suffix, reply)) => {
                    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                    if test_peer.as_ref().is_some_and(|peer| peer.suffix == suffix) {
                        let _ = reply.send(());
                        continue;
                    }
                    peers.remove_peer(suffix, &mut relay, &mut send);
                    let _ = reply.send(());
                }
                #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                Some(Command::AddTestPeer(suffix, key, ttl, reply)) => {
                    let accepted = test_peer.is_none() && !peers.peers.contains_key(&suffix)
                        && crate::test_peer::TestPeer::new(suffix, ttl).is_some_and(|lease| {
                            if peers.set_peer(suffix, key, &mut relay, &mut send) {
                                test_peer = Some(lease);
                                true
                            } else {
                                false
                            }
                        });
                    let _ = reply.send(accepted);
                }
                #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                Some(Command::RemoveTestPeer(suffix, reply)) => {
                    let owned = test_peer.as_ref().is_some_and(|peer| peer.suffix == suffix);
                    if owned {
                        test_peer = None;
                        peers.remove_peer(suffix, &mut relay, &mut send);
                    }
                    let _ = reply.send(owned);
                }
                Some(Command::Stats(suffix, reply)) => {
                    let stats = peers.peers.get(&suffix).map_or_else(PeerStats::default, |peer| PeerStats {
                        handshake_age: peer.last_handshake.map(|time| time.elapsed()),
                        endpoint_ip: peer.endpoint.map(|endpoint| endpoint.ip()),
                        ..peer.stats
                    });
                    let _ = reply.send(stats);
                }
                #[cfg(target_os = "android")]
                Some(Command::TransportStats(reply)) => { let _ = reply.send(send.stats()); }
                #[cfg(test)]
                Some(Command::UdpFlows(reply)) => { let _ = reply.send(relay.udp_flows()); }
                Some(Command::Stop) | None => break,
                }
            },
            datagram = socket.recv_from(&mut ciphertext) => {
                match datagram {
                    Ok((size, source)) => {
                        #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                        expire_test_peer!();
                        peers.ingress(&mut send, &mut relay, source, &ciphertext[..size]);
                        for _ in 1..MAX_RX_BATCH {
                            let Ok((size, source)) = socket.try_recv_from(&mut ciphertext) else { break };
                            peers.ingress(&mut send, &mut relay, source, &ciphertext[..size]);
                        }
                    }
                    Err(_) => sleep(Duration::from_millis(100)).await,
                }
            }
            Some(event) = relay.udp_event() => relay.accept_udp_event(event),
            _ = notify.notified() => {}
            _ = tick.tick() => {
                #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
                expire_test_peer!();
                peers.tick(&mut send)
            },
            _ = tokio::time::sleep_until(next_poll) => {}
        }
        #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
        expire_test_peer!();
        send.flush_due(|index, bytes| {
            if let Some(suffix) = peers.find_index(index << 8)
                && let Some(peer) = peers.peers.get_mut(&suffix)
            {
                peer.record_tx(bytes);
            }
        });
        relay.drive();
        while let Some(packet) = relay.take_packet() {
            peers.egress(&mut send, &packet);
        }
    }
}
