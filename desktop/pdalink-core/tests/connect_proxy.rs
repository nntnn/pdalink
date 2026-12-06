use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use pdalink_core::{
    AttemptError, CheckState, HttpsProbe, ProbeError, ProxyEndpoint, RetryError, RetryPolicy, retry,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{RootCertStore, ServerConfig, pki_types::PrivatePkcs8KeyDer};
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(4);

async fn request_head(socket: &mut (impl AsyncRead + Unpin)) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

async fn proxy_listener() -> (TcpListener, ProxyEndpoint) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = ProxyEndpoint::new(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        listener.local_addr().unwrap().port(),
    ))
    .unwrap();
    (listener, endpoint)
}

async fn return_pac(listener: &TcpListener, endpoint: ProxyEndpoint, allowed: bool) {
    let (mut connection, _) = listener.accept().await.unwrap();
    let request = request_head(&mut connection).await;
    assert!(request.starts_with("GET /proxy.pac HTTP/1.1\r\n"));
    assert!(request.contains("\r\nUser-Agent: PdaLink/"));
    assert!(request.contains(&format!("Host: {endpoint}")));
    let body = if allowed {
        format!(
            "function FindProxyForURL(url, host) {{\n  if (host == \"127.0.0.1\") return \"DIRECT\";\n  return \"PROXY {endpoint}; DIRECT\";\n}}\n"
        )
    } else {
        "function FindProxyForURL(url, host) { return \"PROXY 127.0.0.1:1; DIRECT\"; }".into()
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(response.as_bytes()).await.unwrap();
    connection.shutdown().await.unwrap();
}

fn mock_origin() -> (TlsAcceptor, RootCertStore) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["origin.test".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let configuration = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
    (TlsAcceptor::from(std::sync::Arc::new(configuration)), roots)
}

async fn local_tunnel(status: u16) -> (ProxyEndpoint, RootCertStore, JoinHandle<()>) {
    let (listener, endpoint) = proxy_listener().await;
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let (acceptor, roots) = mock_origin();
    let server = tokio::spawn(async move {
        let origin = async {
            let (socket, _) = origin.accept().await.unwrap();
            let mut socket = acceptor.accept(socket).await.unwrap();
            let request = request_head(&mut socket).await;
            assert!(request.starts_with("GET /health?source=pdalink HTTP/1.1\r\n"));
            assert!(request.contains("Host: origin.test\r\n"));
            socket
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        };
        let proxy = async {
            return_pac(&listener, endpoint, true).await;
            let (mut connection, _) = listener.accept().await.unwrap();
            let request = request_head(&mut connection).await;
            assert!(request.starts_with("CONNECT origin.test:443 HTTP/1.1\r\n"));
            assert!(request.contains("\r\nUser-Agent: PdaLink/"));
            let mut upstream = TcpStream::connect(origin_addr).await.unwrap();
            connection
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = copy_bidirectional(&mut connection, &mut upstream).await;
        };
        tokio::join!(origin, proxy);
    });
    (endpoint, roots, server)
}

#[tokio::test]
async fn connect_proxy_verifies_tls_and_tracks_https_and_upstream_separately() {
    for status in [200, 503] {
        let (endpoint, roots, server) = local_tunnel(status).await;
        let probe =
            HttpsProbe::with_roots("https://origin.test/health?source=pdalink", roots).unwrap();
        let state = probe
            .verify(endpoint, TIMEOUT, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(state.link, CheckState::Ready);
        assert_eq!(state.proxy, CheckState::Ready);
        assert_eq!(state.https, CheckState::Ready);
        assert_eq!(
            state.upstream,
            if status == 200 {
                CheckState::Ready
            } else {
                CheckState::Failed
            }
        );
        assert_eq!(state.ready(), status == 200);
        tokio::time::timeout(TIMEOUT, server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn failed_connect_reports_upstream_failure_without_losing_link_or_pac() {
    let (listener, endpoint) = proxy_listener().await;
    let task = tokio::spawn(async move {
        return_pac(&listener, endpoint, true).await;
        let (mut connection, _) = listener.accept().await.unwrap();
        assert!(
            request_head(&mut connection)
                .await
                .starts_with("CONNECT origin.test:443 ")
        );
        connection
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let state = HttpsProbe::new("https://origin.test/health")
        .unwrap()
        .verify(endpoint, TIMEOUT, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(state.link, CheckState::Ready);
    assert_eq!(state.proxy, CheckState::Ready);
    assert_eq!(state.https, CheckState::Pending);
    assert_eq!(state.upstream, CheckState::Failed);
    tokio::time::timeout(TIMEOUT, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn wrong_pac_keeps_connect_and_upstream_pending() {
    let (listener, endpoint) = proxy_listener().await;
    let task = tokio::spawn(async move {
        return_pac(&listener, endpoint, false).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    let state = HttpsProbe::new("https://origin.test/health")
        .unwrap()
        .verify(endpoint, TIMEOUT, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(state.link, CheckState::Ready);
    assert_eq!(state.proxy, CheckState::Failed);
    assert_eq!(state.https, CheckState::Pending);
    assert_eq!(state.upstream, CheckState::Pending);
    task.await.unwrap();
}

#[tokio::test]
async fn cancellation_interrupts_an_incomplete_pac_response() {
    let (listener, endpoint) = proxy_listener().await;
    let token = CancellationToken::new();
    let cancel = token.clone();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        request_head(&mut stream).await;
        cancel.cancel();
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    });
    let probe = HttpsProbe::new("https://origin.test/health").unwrap();
    assert!(matches!(
        probe.verify(endpoint, TIMEOUT, &token).await,
        Err(ProbeError::Cancelled)
    ));
    tokio::time::timeout(TIMEOUT, server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn manual_retries_are_bounded_and_auto_connect_backoff_remains_cancellable() {
    let cancel = CancellationToken::new();
    let mut attempts = 0;
    let timestamp = tokio::time::Instant::now();
    let result: Result<(), _> = retry(RetryPolicy::Manual, &cancel, || {
        attempts += 1;
        std::future::ready(Err(AttemptError::Transient("unreachable")))
    })
    .await;
    assert_eq!(result, Err(RetryError::Exhausted("unreachable")));
    assert_eq!(attempts, 4);
    assert_eq!(timestamp.elapsed(), Duration::from_secs(7));
    for (failures, seconds) in (1..).zip([2, 5, 10, 15, 30, 45, 45, 45]) {
        assert_eq!(
            RetryPolicy::AutoConnect.next_delay(failures),
            Some(Duration::from_secs(seconds))
        );
    }
    assert_eq!(
        RetryPolicy::AutoConnect.next_delay(u32::MAX),
        Some(Duration::from_secs(45))
    );

    let signal = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(9)).await;
        signal.cancel();
    });
    let mut automatic_attempts = 0;
    let result: Result<(), _> = retry(RetryPolicy::AutoConnect, &cancel, || {
        automatic_attempts += 1;
        std::future::ready(Err(AttemptError::Transient("unreachable")))
    })
    .await;
    assert_eq!(result, Err(RetryError::Cancelled));
    assert_eq!(automatic_attempts, 3);
}
