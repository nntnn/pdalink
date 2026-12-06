#[cfg(target_os = "android")]
mod android;
mod dns;
mod packet;
mod relay;
mod tunnel;
mod udp_send;

#[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
mod test_peer;

#[cfg(test)]
mod tests;

use boringtun::x25519::StaticSecret;
use std::{
    io,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};
use tokio::sync::mpsc as async_mpsc;

const MTU: usize = 1400;
const UDP_SOCKET_BUFFER_SIZE: usize = 1024 * 1024;
const MAX_PEERS: usize = 16;
const DNS_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 66, 0, 1);

type DnsResolver = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

#[derive(Clone, Copy, Default)]
pub struct PeerStats {
    pub handshake_millis: u64,
    pub handshake_age: Option<Duration>,
    pub endpoint_ip: Option<IpAddr>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Clone, Copy, Default)]
struct TransportStats {
    would_block: u64,
    no_buffer: u64,
    retried: u64,
    dropped: u64,
    other_errors: u64,
}

enum Command {
    SetPeer(u8, [u8; 32], mpsc::SyncSender<bool>),
    RemovePeer(u8, mpsc::SyncSender<()>),
    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    AddTestPeer(u8, [u8; 32], Duration, mpsc::SyncSender<bool>),
    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    RemoveTestPeer(u8, mpsc::SyncSender<bool>),
    Stats(u8, mpsc::SyncSender<PeerStats>),
    #[cfg(target_os = "android")]
    TransportStats(mpsc::SyncSender<TransportStats>),
    #[cfg(test)]
    UdpFlows(mpsc::SyncSender<usize>),
    Stop,
}

pub struct Server {
    commands: async_mpsc::Sender<Command>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    pub fn start(
        address: SocketAddr,
        private_key: StaticSecret,
        resolve_dns: DnsResolver,
    ) -> io::Result<(Self, SocketAddr)> {
        Self::start_with_policy(address, private_key, resolve_dns, relay::Policy::default())
    }

    fn start_with_policy(
        address: SocketAddr,
        private_key: StaticSecret,
        resolve_dns: DnsResolver,
        policy: relay::Policy,
    ) -> io::Result<(Self, SocketAddr)> {
        let socket = UdpSocket::bind(address)?;
        socket.set_nonblocking(true)?;
        // Wide TCP windows can burst encrypted payloads and their returning ACKs.
        // Keep one fixed socket budget for the server, subject to the kernel caps.
        let buffers = socket2::SockRef::from(&socket);
        let _ = buffers.set_recv_buffer_size(UDP_SOCKET_BUFFER_SIZE);
        let _ = buffers.set_send_buffer_size(UDP_SOCKET_BUFFER_SIZE);
        let address = socket.local_addr()?;
        let sender = socket.try_clone()?;
        let relay = relay::Relay::new(resolve_dns, policy)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(4)
            .build()?;
        let (commands, receiver) = async_mpsc::channel(32);
        let worker = thread::Builder::new()
            .name("pdalink-wireguard".into())
            .spawn(move || {
                runtime.block_on(async {
                    if let Ok(socket) = tokio::net::UdpSocket::from_std(socket) {
                        tunnel::run(socket, sender, private_key, relay, receiver).await;
                    }
                });
                runtime.shutdown_timeout(Duration::from_millis(100));
            })?;
        Ok((
            Self {
                commands,
                worker: Some(worker),
            },
            address,
        ))
    }

    pub fn set_peer(&self, suffix: u8, key: [u8; 32]) -> bool {
        self.call(|reply| Command::SetPeer(suffix, key, reply))
            .unwrap_or(false)
    }

    pub fn remove_peer(&self, suffix: u8) {
        self.call(|reply| Command::RemovePeer(suffix, reply));
    }

    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    fn add_test_peer(&self, suffix: u8, key: [u8; 32], ttl: Duration) -> bool {
        self.call(|reply| Command::AddTestPeer(suffix, key, ttl, reply))
            .unwrap_or(false)
    }

    #[cfg(any(test, all(target_os = "android", feature = "test-peer")))]
    fn remove_test_peer(&self, suffix: u8) -> bool {
        self.call(|reply| Command::RemoveTestPeer(suffix, reply))
            .unwrap_or(false)
    }

    pub fn peer_stats(&self, suffix: u8) -> PeerStats {
        self.call(|reply| Command::Stats(suffix, reply))
            .unwrap_or_default()
    }

    #[cfg(target_os = "android")]
    fn transport_stats(&self) -> TransportStats {
        self.call(Command::TransportStats).unwrap_or_default()
    }

    fn call<T>(&self, command: impl FnOnce(mpsc::SyncSender<T>) -> Command) -> Option<T> {
        let (reply, result) = mpsc::sync_channel(1);
        self.commands.blocking_send(command(reply)).ok()?;
        result.recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.commands.blocking_send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
