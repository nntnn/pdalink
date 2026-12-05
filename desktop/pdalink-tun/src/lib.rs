//! Embedded tunnel for an OS-owned TUN device.

mod restore;

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};

pub use restore::RouteDnsGuard;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use tun2proxy::{ArgDns, Args, ProxyParameters, ProxyType};

#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    #[error("tunnel engine failed: {0}")]
    Engine(#[source] tun2proxy::Error),
    #[error("route or DNS restoration failed: {0}")]
    Restore(#[source] io::Error),
    #[error("tunnel engine failed: {engine}; route or DNS restoration also failed: {restore}")]
    EngineAndRestore {
        engine: tun2proxy::Error,
        restore: io::Error,
    },
}

/// Carry IPv4 traffic from an already configured TUN to the PdaLink HTTP proxy.
///
/// The caller supplies the DNS address it routed into this TUN, a proxy route
/// that bypasses the TUN, and the guard for its OS changes. Cancellation and
/// engine errors both restore owned settings. Dropping the future also invokes
/// the guard. Process death requires separate persistent recovery at the OS layer.
pub async fn run<D>(
    device: D,
    mtu: u16,
    proxy: SocketAddrV4,
    dns: Ipv4Addr,
    mut network: RouteDnsGuard,
    cancel: &CancellationToken,
) -> Result<usize, TunnelError>
where
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let child = cancel.child_token();
    let on_drop = child.clone().drop_guard();
    let result = if child.is_cancelled() {
        drop(device);
        Ok(0)
    } else {
        tun2proxy::run(device, mtu, tunnel_args(proxy, dns), child).await
    };
    drop(on_drop);

    match (result, network.restore()) {
        (Ok(sessions), Ok(())) => Ok(sessions),
        (Err(engine), Ok(())) => Err(TunnelError::Engine(engine)),
        (Ok(_), Err(restore)) => Err(TunnelError::Restore(restore)),
        (Err(engine), Err(restore)) => Err(TunnelError::EngineAndRestore { engine, restore }),
    }
}

fn tunnel_args(proxy: SocketAddrV4, dns: Ipv4Addr) -> Args {
    let mut args = Args::default();
    args.proxy(ProxyParameters {
        proxy_type: ProxyType::Http,
        addr: Some(std::net::SocketAddr::V4(proxy).into()),
        credentials: None,
    })
    .dns(ArgDns::Virtual)
    .dns_addr(dns.into())
    .ipv6_enabled(false)
    .setup(false);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_http_connect_and_virtual_dns_over_the_supplied_tun() {
        let proxy = "192.168.49.1:8001".parse().unwrap();
        let dns = "10.0.0.1".parse().unwrap();
        let args = tunnel_args(proxy, dns);
        assert_eq!(
            args.proxy.addr,
            Some(std::net::SocketAddr::V4(proxy).into())
        );
        assert_eq!(args.proxy.proxy_type, ProxyType::Http);
        assert_eq!(args.dns, ArgDns::Virtual);
        assert_eq!(args.dns_addr, std::net::IpAddr::V4(dns));
        assert!(!args.setup);
    }

    #[tokio::test]
    async fn already_cancelled_run_restores_network_without_opening_a_tun() {
        let mut network = RouteDnsGuard::default();
        let restored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = restored.clone();
        network
            .apply(
                || Ok(()),
                move || {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                },
            )
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (device, _peer) = tokio::io::duplex(1500);
        assert_eq!(
            run(
                device,
                1500,
                "192.168.49.1:8001".parse().unwrap(),
                "10.0.0.1".parse().unwrap(),
                network,
                &cancel
            )
            .await
            .unwrap(),
            0
        );
        assert!(restored.load(std::sync::atomic::Ordering::Relaxed));
    }
}
