use std::{env, io, net::SocketAddr, process::Stdio, time::Duration};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional, duplex},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    task::JoinSet,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    HOST_BUNDLE_CHUNK_SIZE, HostBundleItem, Session,
    wire::{self, Frame, MuxLimits},
};

const LIMIT: Duration = Duration::from_secs(45);
const EOF_MARKER: &[u8] = b"upstream-eof";
const COMPARE: &[(usize, usize)] = &[(1, 16 * 1024 * 1024), (20, 524_417)];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the desktop JDK and Android mux test classpath"]
async fn rust_proxy_and_android_mux_exchange_connect_data() {
    run_case(
        "new host + NIO phone",
        true,
        false,
        MuxLimits::CURRENT,
        COMPARE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "also requires the Android mux test classpath from fffaebd"]
async fn rust_proxy_and_legacy_android_mux_exchange_connect_data() {
    run_case(
        "new host + old phone",
        false,
        false,
        MuxLimits::LEGACY,
        COMPARE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the desktop JDK and Android mux test classpath"]
async fn legacy_hello_and_android_nio_mux_exchange_connect_data() {
    run_case(
        "old host hello + NIO phone",
        true,
        true,
        MuxLimits::LEGACY,
        &[(20, 524_417)],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the desktop JDK and Android mux test classpath"]
async fn rust_and_android_share_250_nio_streams() {
    run_case(
        "250 NIO streams",
        true,
        false,
        MuxLimits::CURRENT,
        &[(250, 262_683)],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the desktop JDK and Android mux test classpath"]
async fn rust_pulls_host_bundle_from_android_assets() {
    let stop = CancellationToken::new();
    let _guard = stop.clone().drop_guard();
    let (wire, mut android) = start_android_peer(true, "ProductUsbHostBundleTest", []).await;
    let session = Session::start_on_wire(wire, stop.clone(), "test-host", "test-host")
        .await
        .unwrap();
    let bundle = session.host_bundle().unwrap();
    let offer = bundle.offer();
    assert_eq!(offer.version, "9.8.7");
    let digest = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    assert_eq!(offer.sha256, digest);
    assert_eq!(offer.size, 17_011);

    let (manifest, signature, binary) = (
        format!("{{\"bundle_version\":\"9.8.7\",\"sha256\":\"{digest}\",\"size\":17011}}\n")
            .into_bytes(),
        (0..64).collect::<Vec<u8>>(),
        (0..offer.size)
            .map(|index| (index * 37 + 7) as u8)
            .collect::<Vec<_>>(),
    );
    for (item, expected) in [
        (HostBundleItem::Manifest, manifest),
        (HostBundleItem::Signature, signature),
        (HostBundleItem::Binary, binary),
    ] {
        for (index, chunk) in expected.chunks(HOST_BUNDLE_CHUNK_SIZE).enumerate() {
            let offset = (index * HOST_BUNDLE_CHUNK_SIZE) as u64;
            assert_eq!(
                bundle
                    .read(item, offset, HOST_BUNDLE_CHUNK_SIZE)
                    .await
                    .unwrap()
                    .unwrap(),
                chunk
            );
        }
        assert!(
            bundle
                .read(item, expected.len() as u64, 1)
                .await
                .unwrap()
                .is_none()
        );
    }

    stop.cancel();
    drop(session);
    assert!(
        timeout(LIMIT, android.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn run_case(
    label: &str,
    nio_phone: bool,
    legacy_hello: bool,
    expected_limits: MuxLimits,
    workloads: &[(usize, usize)],
) {
    let stop = CancellationToken::new();
    let _guard = stop.clone().drop_guard();
    let (wire, mut android) = start_android(nio_phone, &stop).await;
    let session = if legacy_hello {
        let (host, relay) = duplex(64 * 1024);
        tokio::spawn(relay_legacy_hello(relay, wire));
        Session::start_on_wire(host, stop.clone(), "test-host", "test-host").await
    } else {
        Session::start_on_wire(wire, stop.clone(), "test-host", "test-host").await
    }
    .unwrap();
    assert_eq!(session.limits(), expected_limits);
    assert_eq!(session.host_bundle().is_some(), nio_phone);
    let address = SocketAddr::V4(session.endpoint().address());

    timeout(LIMIT, async {
        let mut pac = TcpStream::connect(address).await.unwrap();
        pac.write_all(b"GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        pac.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains(&format!("PROXY {address}")));

        for &(streams, size) in workloads {
            exercise_tunnels(label, address, streams, size, nio_phone).await;
        }

        let mut reset = open_tunnel(address, "reset.test:443").await;
        reset.write_all(b"trigger reset").await.unwrap();
        let mut after_reset = [0];
        assert!(matches!(reset.read(&mut after_reset).await, Ok(0) | Err(_)));
        assert!(!session.is_closed());
    })
    .await
    .unwrap();

    stop.cancel();
    drop(session);
    assert!(
        timeout(LIMIT, android.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn start_android(nio: bool, stop: &CancellationToken) -> (TcpStream, Child) {
    if nio {
        let echo = start_upstream(false, stop.clone()).await;
        let reset = start_upstream(true, stop.clone()).await;
        start_android_peer(nio, "ProductUsbMuxTest", [echo.port(), reset.port()]).await
    } else {
        start_android_peer(nio, "ProductUsbMuxTest", []).await
    }
}

async fn start_android_peer(
    nio: bool,
    class: &str,
    upstream_ports: impl IntoIterator<Item = u16>,
) -> (TcpStream, Child) {
    let java = env::var_os("PDALINK_AOA_TEST_JAVA").expect("set PDALINK_AOA_TEST_JAVA");
    let classpath_var = if nio {
        "PDALINK_AOA_TEST_CLASSPATH"
    } else {
        "PDALINK_AOA_LEGACY_TEST_CLASSPATH"
    };
    let classpath = env::var_os(classpath_var).unwrap_or_else(|| panic!("set {classpath_var}"));
    let link = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut command = Command::new(java);
    command
        .arg("-cp")
        .arg(classpath)
        .arg(format!("dev.pdalink.prototype.{class}"))
        .arg(link.local_addr().unwrap().port().to_string())
        .args(upstream_ports.into_iter().map(|port| port.to_string()));
    let android = command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (wire, _) = timeout(LIMIT, link.accept()).await.unwrap().unwrap();
    wire.set_nodelay(true).unwrap();
    (wire, android)
}

// Negotiate the old CONNECT profile and leave optional offer fields intact.
// After this exchange the relay copies both peers' frames unmodified.
async fn relay_legacy_hello(
    mut host: impl AsyncRead + AsyncWrite + Unpin,
    mut phone: TcpStream,
) -> io::Result<()> {
    host.write_all(&wire::read_raw(&mut phone).await?).await?;
    copy_legacy_hello(&mut host, &mut phone).await?;
    copy_legacy_hello(&mut phone, &mut host).await?;
    copy_bidirectional(&mut host, &mut phone).await?;
    Ok(())
}

async fn copy_legacy_hello(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let Frame::Control(mut hello) = wire::read(read).await? else {
        return Err(wire::invalid("expected hello control frame"));
    };
    assert_eq!(hello.kind, "hello");
    let fields = hello.fields.as_object_mut().unwrap();
    fields.remove("mux_version");
    fields.remove("max_streams");
    fields.remove("host_bundle_protocol");
    wire::write(write, &hello.into()).await
}

async fn exercise_tunnels(
    label: &str,
    address: SocketAddr,
    count: usize,
    size: usize,
    expect_upstream_digest: bool,
) {
    let mut opening = JoinSet::new();
    for stream in 0..count {
        opening.spawn(async move { (stream, open_tunnel(address, "echo.test:443").await) });
    }
    let mut sockets = Vec::with_capacity(count);
    while let Some(result) = opening.join_next().await {
        sockets.push(result.unwrap());
    }
    // Every tunnel has reached its upstream and remains open before any data is sent.
    assert_eq!(sockets.len(), count);
    let start = Instant::now();
    let mut tunnels = JoinSet::new();
    for (stream, socket) in sockets {
        tunnels.spawn(async move { transfer(socket, stream, size, expect_upstream_digest).await });
    }
    while let Some(result) = tunnels.join_next().await {
        result.unwrap();
    }
    let seconds = start.elapsed().as_secs_f64();
    eprintln!(
        "{label}: {count} concurrent, {size} bytes/stream/direction in {:.3}s, {:.1} MiB/s sum",
        seconds,
        2.0 * (count * size) as f64 / 1_048_576.0 / seconds,
    );
}

async fn transfer(socket: TcpStream, stream: usize, size: usize, expect_upstream_digest: bool) {
    let (mut input, mut output) = socket.into_split();
    let data: Vec<_> = (0..size)
        .map(|offset| (offset ^ (offset >> 7) ^ stream) as u8)
        .collect();
    let sent: [u8; 32] = Sha256::digest(&data).into();
    tokio::join!(
        async {
            output.write_all(&data).await.unwrap();
            output.shutdown().await.unwrap();
        },
        async {
            let mut digest = Sha256::new();
            let mut echo = (&mut input).take(size as u64);
            let mut buffer = [0; 8192];
            loop {
                let read = echo.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                digest.update(&buffer[..read]);
            }
            assert_eq!(echo.limit(), 0, "short echo on stream {stream}");
            let echoed: [u8; 32] = digest.finalize().into();
            assert_eq!(echoed, sent, "echo digest on stream {stream}");
            let mut marker = [0; EOF_MARKER.len()];
            input.read_exact(&mut marker).await.unwrap();
            assert_eq!(marker, EOF_MARKER, "upstream did not observe FIN");
            if expect_upstream_digest {
                let mut received = [0; 32];
                input.read_exact(&mut received).await.unwrap();
                assert_eq!(received, sent, "upstream digest on stream {stream}");
            }
            assert_eq!(input.read(&mut buffer).await.unwrap(), 0);
        },
    );
}

async fn open_tunnel(address: SocketAddr, authority: &str) -> TcpStream {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        assert!(response.len() < 8192);
        response.push(socket.read_u8().await.unwrap());
    }
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "CONNECT reply {response:?}"
    );
    socket
}

async fn start_upstream(reset: bool, stop: CancellationToken) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                result = listener.accept() => {
                    let (socket, _) = result.unwrap();
                    clients.spawn(upstream(socket, reset));
                }
                result = clients.join_next(), if !clients.is_empty() => {
                    result.unwrap().unwrap().unwrap();
                }
            }
        }
    });
    address
}

async fn upstream(mut socket: TcpStream, reset: bool) -> io::Result<()> {
    socket.set_nodelay(true)?;
    if reset {
        socket.read_u8().await?;
        socket.set_zero_linger()?;
        return Ok(());
    }
    let mut digest = Sha256::new();
    let mut data = [0; 8192];
    loop {
        let read = socket.read(&mut data).await?;
        if read == 0 {
            break;
        }
        digest.update(&data[..read]);
        socket.write_all(&data[..read]).await?;
    }
    socket.write_all(EOF_MARKER).await?;
    socket.write_all(&digest.finalize()).await?;
    socket.shutdown().await
}
