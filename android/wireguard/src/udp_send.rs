use crate::{TransportStats, tunnel::WIREGUARD_OVERHEAD};
use std::{
    collections::VecDeque,
    io,
    net::{SocketAddr, UdpSocket},
    time::Duration,
};
use tokio::time::Instant;

const MAX_QUEUED_DATAGRAMS: usize = 128;
const RETRY_DELAY: Duration = Duration::from_millis(1);
const MAX_QUEUE_AGE: Duration = Duration::from_millis(20);

struct Pending {
    peer_index: u32,
    destination: SocketAddr,
    ciphertext: Vec<u8>,
    expires: Instant,
}

pub(crate) struct UdpSend {
    socket: UdpSocket,
    pending: VecDeque<Pending>,
    next_retry: Option<Instant>,
    stats: TransportStats,
}

impl UdpSend {
    pub(crate) fn new(socket: UdpSocket) -> Self {
        Self {
            socket,
            pending: VecDeque::new(),
            next_retry: None,
            stats: TransportStats::default(),
        }
    }

    pub(crate) fn submit(
        &mut self,
        peer_index: u32,
        destination: SocketAddr,
        ciphertext: &[u8],
    ) -> bool {
        self.submit_with(peer_index, destination, ciphertext, UdpSocket::send_to)
    }

    fn submit_with(
        &mut self,
        peer_index: u32,
        destination: SocketAddr,
        ciphertext: &[u8],
        send: impl FnOnce(&UdpSocket, &[u8], SocketAddr) -> io::Result<usize>,
    ) -> bool {
        // Keep the normal path allocation-free. When the kernel signals pressure, retain
        // encrypted datagrams in order for a short time instead of forcing TCP to recover.
        if self.pending.is_empty() {
            match send(&self.socket, ciphertext, destination) {
                Ok(_) => return true,
                Err(error) if self.is_transient(&error) => {
                    self.next_retry = Some(Instant::now() + RETRY_DELAY);
                }
                Err(_) => {
                    self.stats.dropped += 1;
                    return false;
                }
            }
        }
        if self.pending.len() < MAX_QUEUED_DATAGRAMS {
            self.pending.push_back(Pending {
                peer_index,
                destination,
                ciphertext: ciphertext.to_vec(),
                expires: Instant::now() + MAX_QUEUE_AGE,
            });
        } else {
            self.stats.dropped += 1;
        }
        false
    }

    pub(crate) fn next_retry(&self) -> Option<Instant> {
        self.next_retry
    }

    pub(crate) fn flush_due(&mut self, on_sent: impl FnMut(u32, u64)) {
        self.flush_with(on_sent, UdpSocket::send_to);
    }

    fn flush_with(
        &mut self,
        mut on_sent: impl FnMut(u32, u64),
        mut send: impl FnMut(&UdpSocket, &[u8], SocketAddr) -> io::Result<usize>,
    ) {
        let Some(retry) = self.next_retry else { return };
        let now = Instant::now();
        if now < retry {
            return;
        }
        while let Some(packet) = self.pending.pop_front() {
            if now >= packet.expires {
                self.stats.dropped += 1;
                continue;
            }
            match send(&self.socket, &packet.ciphertext, packet.destination) {
                Ok(_) => {
                    self.stats.retried += 1;
                    if packet.ciphertext.first() == Some(&4) {
                        let bytes = packet.ciphertext.len().saturating_sub(WIREGUARD_OVERHEAD);
                        on_sent(packet.peer_index, bytes as u64);
                    }
                }
                Err(error) if self.is_transient(&error) => {
                    self.pending.push_front(packet);
                    self.next_retry = Some(Instant::now() + RETRY_DELAY);
                    return;
                }
                Err(_) => self.stats.dropped += 1,
            }
        }
        self.next_retry = None;
    }

    pub(crate) fn cancel_peer(&mut self, peer_index: u32) {
        self.pending
            .retain(|packet| packet.peer_index != peer_index);
        if self.pending.is_empty() {
            self.next_retry = None;
        }
    }

    pub(crate) fn cookie(&mut self, destination: SocketAddr, ciphertext: &[u8]) {
        // Do not give unauthenticated cookie requests space in the retry queue.
        if let Err(error) = self.socket.send_to(ciphertext, destination) {
            self.is_transient(&error);
            self.stats.dropped += 1;
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn stats(&self) -> TransportStats {
        self.stats
    }

    fn is_transient(&mut self, error: &io::Error) -> bool {
        if error.kind() == io::ErrorKind::WouldBlock {
            self.stats.would_block += 1;
            true
        } else if error.raw_os_error() == Some(libc::ENOBUFS) {
            self.stats.no_buffer += 1;
            true
        } else {
            self.stats.other_errors += 1;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_in_order_and_cancelled_peer_is_never_sent() {
        let mut queue = UdpSend::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let target = queue.socket.local_addr().unwrap();
        let mut first = [4u8; WIREGUARD_OVERHEAD + 1];
        first[1] = 1;
        let mut second = first;
        second[1] = 2;
        let mut cancelled = first;
        cancelled[1] = 3;
        assert!(!queue.submit_with(11, target, &first, |_, _, _| {
            Err(io::Error::from_raw_os_error(libc::ENOBUFS))
        }));
        assert!(!queue.submit_with(12, target, &cancelled, |_, _, _| panic!(
            "queue must not be bypassed"
        )));
        assert!(!queue.submit_with(11, target, &second, |_, _, _| panic!(
            "queue must not be bypassed"
        )));
        queue.cancel_peer(12);
        for packet in &mut queue.pending {
            packet.expires = Instant::now() + MAX_QUEUE_AGE;
        }
        queue.next_retry = Some(Instant::now());
        let mut order = Vec::new();
        let mut retries = Vec::new();
        queue.flush_with(
            |peer, bytes| retries.push((peer, bytes)),
            |_, data, to| {
                assert_eq!(to, target);
                order.push(data[1]);
                Ok(data.len())
            },
        );
        assert_eq!(order, [1, 2]);
        assert_eq!(retries, [(11, 1), (11, 1)]);
        assert_eq!(queue.stats.no_buffer, 1);
        assert_eq!(queue.stats.retried, 2);
        assert_eq!(queue.stats.dropped, 0);
        assert_eq!(queue.next_retry(), None);
    }

    #[test]
    fn drops_expired_packets_and_bounds_queue_on_congestion() {
        let mut queue = UdpSend::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let target = queue.socket.local_addr().unwrap();
        for _ in 0..=MAX_QUEUED_DATAGRAMS {
            assert!(!queue.submit_with(1, target, &[4], |_, _, _| {
                Err(io::ErrorKind::WouldBlock.into())
            }));
        }
        assert_eq!(queue.pending.len(), MAX_QUEUED_DATAGRAMS);
        let now = Instant::now();
        queue.next_retry = Some(now);
        for packet in &mut queue.pending {
            packet.expires = now;
        }
        queue.flush_with(
            |_, _| panic!("expired packet counted"),
            |_, _, _| panic!("expired packet sent"),
        );
        assert_eq!(queue.stats.would_block, 1);
        assert_eq!(queue.stats.dropped, (MAX_QUEUED_DATAGRAMS + 1) as u64);
        assert_eq!(queue.next_retry(), None);
    }
}
