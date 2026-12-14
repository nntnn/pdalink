use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine, engine::general_purpose::STANDARD};
use pdalink_core::fetch_pac;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio::task::JoinSet;

use super::*;
use crate::aoa::wire::{BundleFrame, BundleMessage, DATA_SIZE};

const TEST_TIMEOUT: Duration = Duration::from_secs(12);
const BUNDLE_DIGEST: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[test]
fn negotiates_v2_only_when_both_peer_fields_are_supported() {
    let current = MuxLimits::CURRENT;
    assert_eq!(
        MuxLimits::from_peer(&json!({ "mux_version": 2, "max_streams": 900 })),
        current
    );
    assert_eq!(
        MuxLimits::from_peer(&json!({ "mux_version": 2, "max_streams": 33 })),
        MuxLimits {
            max_streams: 33,
            ..current
        }
    );
    for fields in [
        json!({}),
        json!({"mux_version": 2}),
        json!({"max_streams": 256}),
        json!({"mux_version": 3, "max_streams": 256}),
        json!({"mux_version": "2", "max_streams": 256}),
        json!({"mux_version": 2.0, "max_streams": 256}),
        json!({"mux_version": 2, "max_streams": "256"}),
        json!({"mux_version": 2, "max_streams": 256.0}),
        json!({"mux_version": 2, "max_streams": 2}),
        json!({"mux_version": 2, "max_streams": -1}),
        json!({"mux_version": 2, "max_streams": 2147483648_u64}),
    ] {
        assert_eq!(MuxLimits::from_peer(&fields), MuxLimits::LEGACY, "{fields}");
    }
}

#[tokio::test]
async fn framing_preserves_fragmented_controls_and_binary_data() {
    check(async {
        let (mut host, mut phone) = tokio::io::duplex(11);
        let data = vec![0xa5; DATA_SIZE];
        tokio::try_join!(
            async {
                wire::write(
                    &mut host,
                    &Control::new("stream-window", 42, json!({ "credit": 8192 })).into(),
                )
                .await?;
                send_data(&mut host, 42, data.clone()).await
            },
            async {
                let control = read_control(&mut phone, "stream-window").await?;
                assert_eq!(control.stream_id, 42);
                assert_eq!(control.fields["credit"], 8192);
                match wire::read(&mut phone).await? {
                    Frame::Data {
                        stream_id,
                        data: actual,
                    } => {
                        assert_eq!(stream_id, 42);
                        assert_eq!(actual, data);
                    }
                    _ => panic!("expected binary data"),
                }
                Ok(())
            }
        )
        .unwrap();
        let (mut sender, mut receiver) = tokio::io::duplex(5);
        sender
            .write_all(&((wire::TRANSFER_SIZE + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        assert_eq!(
            wire::read(&mut receiver).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
    })
    .await;
}

#[test]
fn validates_connect_target_before_open() {
    for valid in ["example.com:443", "192.0.2.1:443", "[2001:db8::1]:443"] {
        let request = format!("CONNECT {valid} HTTP/1.1\r\n");
        assert_eq!(
            parse_request(request.as_bytes()).unwrap(),
            Request::Connect(valid.into())
        );
    }
    for invalid in [
        "http://example.com:443",
        "user@example.com:443",
        "[2001:db8::1]:0",
        "1.1.1.1:65536",
        "bad\r\nhost:443",
    ] {
        let request = format!("CONNECT {invalid} HTTP/1.1\r\n");
        assert!(parse_request(request.as_bytes()).is_err());
    }
}

#[tokio::test]
async fn loopback_connect_pac_twenty_parallel_streams_and_half_closes() {
    check(async {
        let cancel = CancellationToken::new();
        let (host, phone) = tokio::io::duplex(32 * 1024);
        let phone_half_closed = Arc::new(AtomicUsize::new(0));
        let result = Arc::clone(&phone_half_closed);
        let peer = tokio::spawn(emulate_phone(phone, result, MuxLimits::LEGACY));
        let session = Session::start_on_wire(host, cancel.clone(), "fake-fingerprint", "test")
            .await
            .unwrap();
        assert!(session.host_bundle().is_none());

        let pac = fetch_pac(session.endpoint(), TEST_TIMEOUT, &cancel)
            .await
            .unwrap();
        assert!(pac.contains(&session.endpoint().to_string()));
        assert!(!pac.contains("127.0.0.1:8787"));
        assert!(!pac.contains("DIRECT"));

        let mut tasks = JoinSet::new();
        for id in 0..20 {
            let endpoint = session.endpoint();
            tasks.spawn(async move {
                let stream = tunnel(endpoint, "echo.example:443", b"Buffered payload").await?;
                let (mut read, mut write) = stream.into_split();
                let data: Vec<u8> = (0..MuxLimits::LEGACY.window * 2 + 29)
                    .map(|i| (i + id) as u8)
                    .collect();
                let mut response = Vec::new();
                tokio::try_join!(
                    async {
                        write.write_all(&data).await?;
                        write.shutdown().await
                    },
                    read.read_to_end(&mut response),
                )?;
                assert_eq!(&response[..16], b"Buffered payload");
                assert_eq!(&response[16..], data);
                Ok::<_, io::Error>(())
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }

        // The phone can close its sending half first. It must still receive
        // the desktop's payload and later FIN on the independent upload half.
        let mut stream = tunnel(session.endpoint(), "server-fin.example:443", b"")
            .await
            .unwrap();
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        stream.write_all(b"after the peer FIN").await.unwrap();
        stream.shutdown().await.unwrap();
        while phone_half_closed.load(Ordering::Relaxed) != 18 {
            sleep(Duration::from_millis(10)).await;
        }

        let mut reset = tunnel(session.endpoint(), "reset.example:443", b"")
            .await
            .unwrap();
        reset.write_all(b"peer should reset").await.unwrap();
        assert_eq!(reset.read(&mut [0]).await.unwrap(), 0);
        assert!(!session.is_closed());
        fetch_pac(session.endpoint(), TEST_TIMEOUT, &cancel)
            .await
            .unwrap();
        drop(session);
        assert!(peer.await.unwrap().is_err());
    })
    .await;
}

#[tokio::test]
async fn saturated_listener_queues_connects_and_still_serves_checks() {
    check_saturated_listener(MuxLimits::LEGACY).await;
}

#[tokio::test]
async fn v2_saturated_listener_still_serves_checks() {
    check_saturated_listener(MuxLimits::CURRENT).await;
}

#[test]
fn ignores_invalid_bundle_offers() {
    let valid = json!({"version": "0.2.0", "sha256": BUNDLE_DIGEST, "size": 64});
    assert!(HostBundleOffer::from_hello(&json!({"host_bundle": valid})).is_some());
    assert!(HostBundleOffer::from_hello(&json!({})).is_none());
    for (field, malformed) in [
        ("version", json!("bad\nversion")),
        ("version", json!("x".repeat(129))),
        ("sha256", json!(BUNDLE_DIGEST.to_uppercase())),
        ("size", json!(0)),
        ("size", json!(1.0)),
        ("size", json!(HOST_BUNDLE_SIZE_LIMIT + 1)),
    ] {
        let mut offer = valid.clone();
        offer[field] = malformed;
        assert!(HostBundleOffer::from_hello(&json!({"host_bundle": offer})).is_none());
    }
}

#[tokio::test]
async fn bundle_pull_and_health_work_with_all_connect_slots_held() {
    check(async {
        let cancel = CancellationToken::new();
        let (host, phone) = tokio::io::duplex(32 * 1024);
        let data: Vec<u8> = (0..DATA_SIZE * 2 + 17).map(|i| i as u8).collect();
        let limits = MuxLimits {
            max_streams: 3,
            ..MuxLimits::CURRENT
        };
        let peer = tokio::spawn(emulate_phone_with_bundle(
            phone,
            Arc::new(AtomicUsize::new(0)),
            limits,
            Some(data.clone()),
        ));
        let session = Session::start_on_wire(host, cancel, "fake-fingerprint", "test")
            .await
            .unwrap();
        let endpoint = session.endpoint();
        let _ordinary = tunnel(endpoint, "held.example:443", b"").await.unwrap();
        let _probe = tunnel(endpoint, "www.cloudflare.com:443", b"")
            .await
            .unwrap();
        let bundle = session.host_bundle().unwrap();
        assert_eq!(bundle.offer().version, "0.2.0");
        assert_eq!(bundle.offer().sha256, BUNDLE_DIGEST);
        assert_eq!(bundle.offer().size, data.len() as u64);
        let (downloaded, probe) = tokio::join!(
            bundle.read(HostBundleItem::Binary, DATA_SIZE as u64, DATA_SIZE),
            health(&session.mux),
        );
        assert_eq!(downloaded.unwrap().unwrap(), data[DATA_SIZE..DATA_SIZE * 2]);
        assert!(probe.is_ok());
        assert_eq!(
            bundle
                .read(HostBundleItem::Binary, (DATA_SIZE * 2) as u64, DATA_SIZE)
                .await
                .unwrap()
                .unwrap(),
            data[DATA_SIZE * 2..]
        );
        assert!(
            bundle
                .read(HostBundleItem::Binary, data.len() as u64, DATA_SIZE)
                .await
                .unwrap()
                .is_none()
        );
        drop(session);
        assert!(peer.await.unwrap().is_err());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn bundle_reply_is_bound_to_hello_request_and_credit() {
    let (host, mut phone) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let mux = Mux::start(host, cancel.clone(), 9, MuxLimits::CURRENT);
    let _stop = cancel.clone().drop_guard();
    let (expired, expired_id) =
        tokio::join!(mux.read_bundle(HostBundleItem::Manifest, 0, 4), async {
            read_bundle_request(&mut phone).await.request_id
        },);
    assert_eq!(expired.unwrap_err().kind(), io::ErrorKind::TimedOut);

    let (reply, valid_request) =
        tokio::join!(mux.read_bundle(HostBundleItem::Signature, 256, 3), async {
            let request = read_bundle_request(&mut phone).await;
            assert_eq!(request.hello_id, 9);
            assert_ne!(request.request_id, expired_id);
            assert!(matches!(
                request.message,
                BundleMessage::Get {
                    item: HostBundleItem::Signature,
                    offset: 256,
                    length: 3,
                }
            ));
            for (hello_id, request_id, data) in [
                (request.hello_id, expired_id, b"old"),
                (8, request.request_id, b"old"),
                (request.hello_id, request.request_id, b"new"),
            ] {
                let frame = Frame::Bundle(BundleFrame {
                    hello_id,
                    request_id,
                    message: BundleMessage::Data(data.to_vec()),
                });
                wire::write(&mut phone, &frame).await.unwrap();
            }
            request.request_id
        },);
    assert_eq!(reply.unwrap().unwrap(), b"new");

    let (oversized, ()) = tokio::join!(mux.read_bundle(HostBundleItem::Binary, 3, 2), async {
        let request = read_bundle_request(&mut phone).await;
        assert!(request.request_id > valid_request);
        let frame = Frame::Bundle(BundleFrame {
            hello_id: request.hello_id,
            request_id: request.request_id,
            message: BundleMessage::Data(vec![0; 3]),
        });
        wire::write(&mut phone, &frame).await.unwrap();
    },);
    assert_eq!(oversized.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(!cancel.is_cancelled());
}

async fn read_bundle_request(io: &mut DuplexStream) -> BundleFrame {
    match wire::read(io).await.unwrap() {
        Frame::Bundle(frame) => frame,
        unexpected => panic!("expected a bundle request, got {unexpected:?}"),
    }
}

async fn check_saturated_listener(limits: MuxLimits) {
    check(async {
        let cancel = CancellationToken::new();
        let (host, phone) = tokio::io::duplex(32 * 1024);
        let peer = tokio::spawn(emulate_phone(phone, Arc::new(AtomicUsize::new(0)), limits));
        let session = Session::start_on_wire(host, cancel.clone(), "fake-fingerprint", "test")
            .await
            .unwrap();
        assert_eq!(session.limits(), limits);
        let endpoint = session.endpoint();

        // Further ordinary clients wait in order while all data slots are held.
        let mut active = Vec::new();
        for _ in 0..limits.max_streams - RESERVED_STREAMS {
            active.push(tunnel(endpoint, "held.example:443", b"").await.unwrap());
        }
        let mut first = send_request(
            endpoint,
            b"CONNECT held.example:443 HTTP/1.1\r\nHost: held.example:443\r\n\r\nqueued payload",
        )
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(50), first.readable())
                .await
                .is_err()
        );
        let mut next = send_request(
            endpoint,
            b"CONNECT held.example:443 HTTP/1.1\r\nHost: held.example:443\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(50), next.readable())
                .await
                .is_err()
        );

        let mut last = send_request(
            endpoint,
            b"CONNECT held.example:443 HTTP/1.1\r\nHost: held.example:443\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(50), last.readable())
                .await
                .is_err()
        );

        let pac = fetch_pac(endpoint, DIAL_TIMEOUT, &cancel).await.unwrap();
        assert!(pac.contains(&endpoint.to_string()));

        let modern_probe = [
            &b"CONNECT www.cloudflare.com:443 HTTP/1.1\r\n"[..],
            PROBE_HOST,
            PROBE_AGENT,
            b"\r\n",
        ]
        .concat();
        let mut probe = send_request(endpoint, &modern_probe).await.unwrap();
        expect_connected(&mut probe).await.unwrap();
        let mut health = send_request(endpoint, b"GET /health HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        health.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(answer.ends_with("\r\n\r\nok"));
        probe.shutdown().await.unwrap();
        assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);

        // This is the exact CONNECT format from the installed system build.
        let mut legacy = tunnel(endpoint, "www.cloudflare.com:443", b"")
            .await
            .unwrap();
        legacy.shutdown().await.unwrap();
        assert_eq!(legacy.read(&mut [0]).await.unwrap(), 0);

        let mut released = active.pop().unwrap();
        released.shutdown().await.unwrap();
        assert_eq!(released.read(&mut [0]).await.unwrap(), 0);
        expect_connected(&mut first).await.unwrap();
        let mut buffered = [0; 14];
        first.read_exact(&mut buffered).await.unwrap();
        assert_eq!(&buffered, b"queued payload");

        assert_eq!(next.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(last.read(&mut [0]).await.unwrap(), 0);
        assert!(!session.is_closed());
        drop(session);
        assert!(peer.await.unwrap().is_err());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_bounds_waiters_and_counts_overflow_and_timeouts() {
    let max_data_streams = MuxLimits::CURRENT.max_streams - RESERVED_STREAMS;
    let lane = Lane::new(max_data_streams, MAX_WAITING);
    let active = lane
        .active
        .acquire_many(max_data_streams as u32)
        .await
        .unwrap();
    let deadline = Instant::now() + QUEUE_TIMEOUT;

    let mut waiting = Vec::new();
    for _ in 0..MAX_WAITING {
        let mut request = Box::pin(lane.acquire(deadline));
        assert!(futures_util::poll!(&mut request).is_pending());
        waiting.push(request);
    }
    assert!(lane.acquire(deadline).await.is_none());
    assert_eq!(lane.counts(), [33, 32, 1, 0]);
    tokio::time::advance(QUEUE_TIMEOUT).await;
    for request in waiting {
        assert!(request.await.is_none());
    }
    assert_eq!(lane.counts(), [33, 32, 1, 32]);
    drop(active);
    assert!(lane.acquire(Instant::now() + QUEUE_TIMEOUT).await.is_some());
    assert_eq!(lane.waiting.available_permits(), MAX_WAITING);
}

#[tokio::test(start_paused = true)]
async fn unopened_connect_resets_after_fifteen_seconds() {
    let (host, mut phone) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let mux = Mux::start(host, cancel.clone(), 0, MuxLimits::CURRENT);
    let start = Instant::now();
    let (failed, id) = tokio::join!(mux.connect("unresponsive.example:443", None), async {
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        assert_eq!(
            read_control(&mut phone, "stream-error")
                .await
                .unwrap()
                .stream_id,
            id
        );
        id
    });
    assert!(matches!(failed, Err(error) if error.kind() == io::ErrorKind::TimedOut));
    assert_eq!(start.elapsed(), Duration::from_secs(15));

    // A late OPENED may already be on the wire. The next stream still opens normally.
    control(&mut phone, id, "stream-opened", json!({}))
        .await
        .unwrap();
    let (connected, ()) = tokio::join!(mux.connect("ready.example:443", None), async {
        let next = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        assert!(next > id);
        control(&mut phone, next, "stream-opened", json!({}))
            .await
            .unwrap();
    });
    assert!(connected.is_ok());
    assert!(!cancel.is_cancelled());
    cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn resets_both_kinds_of_stranded_half_closed_streams() {
    for local_fin in [true, false] {
        let (host, mut phone) = tokio::io::duplex(32 * 1024);
        let cancel = CancellationToken::new();
        let mux = Mux::start(host, cancel.clone(), 0, MuxLimits::LEGACY);
        let opening =
            tokio::spawn(async move { mux.connect("half-close.example:443", None).await });
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        control(&mut phone, id, "stream-opened", json!({}))
            .await
            .unwrap();
        let stream = opening.await.unwrap().unwrap();

        let (mut client, proxy) = tokio::io::duplex(32 * 1024);
        let (read, write) = tokio::io::split(proxy);
        let relay = tokio::spawn(async move { stream.relay(read, write, None).await });
        if local_fin {
            client.shutdown().await.unwrap();
            assert_eq!(
                read_control(&mut phone, "stream-close")
                    .await
                    .unwrap()
                    .stream_id,
                id
            );
        } else {
            control(&mut phone, id, "stream-close", json!({}))
                .await
                .unwrap();
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        }
        let start = Instant::now();
        assert_eq!(
            read_control(&mut phone, "stream-error")
                .await
                .unwrap()
                .stream_id,
            id
        );
        assert_eq!(start.elapsed(), Duration::from_secs(60));
        assert_eq!(
            relay.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        assert!(!cancel.is_cancelled());
        cancel.cancel();
    }
}

#[tokio::test(start_paused = true)]
async fn payload_activity_postpones_idle_reaping() {
    let (host, mut phone) = tokio::io::duplex(32 * 1024);
    let cancel = CancellationToken::new();
    let mux = Mux::start(host, cancel.clone(), 0, MuxLimits::LEGACY);
    let opening = tokio::spawn(async move { mux.connect("idle.example:443", None).await });
    let id = read_control(&mut phone, "stream-open")
        .await
        .unwrap()
        .stream_id;
    control(&mut phone, id, "stream-opened", json!({}))
        .await
        .unwrap();
    let stream = opening.await.unwrap().unwrap();
    let (mut client, proxy) = tokio::io::duplex(32 * 1024);
    let (read, write) = tokio::io::split(proxy);
    let relay = tokio::spawn(async move { stream.relay(read, write, None).await });

    tokio::time::advance(Duration::from_secs(59 * 60)).await;
    client.write_all(b"still active").await.unwrap();
    assert_eq!(read_data(&mut phone, id).await.unwrap(), b"still active");
    let activity = Instant::now();
    assert_eq!(
        read_control(&mut phone, "stream-error")
            .await
            .unwrap()
            .stream_id,
        id
    );
    assert_eq!(activity.elapsed(), Duration::from_secs(60 * 60));
    assert_eq!(
        relay.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(!cancel.is_cancelled());
    cancel.cancel();
}

#[tokio::test]
async fn uploader_waits_until_peer_returns_credit() {
    for limits in [MuxLimits::LEGACY, MuxLimits::CURRENT] {
        check_send_window(limits).await;
    }
}

async fn check_send_window(limits: MuxLimits) {
    check(async {
        let (host, mut phone) = tokio::io::duplex(32 * 1024);
        let cancel = CancellationToken::new();
        let mux = Mux::start(host, cancel.clone(), 0, limits);
        let opening = tokio::spawn(async move { mux.connect("window.example:443", None).await });
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        control(&mut phone, id, "stream-opened", json!({}))
            .await
            .unwrap();
        let stream = opening.await.unwrap().unwrap();
        let (mut client, proxy) = tokio::io::duplex(limits.window * 2);
        let (read, write) = tokio::io::split(proxy);
        let relay = tokio::spawn(async move { stream.relay(read, write, None).await });
        client
            .write_all(&vec![22; limits.window + 1])
            .await
            .unwrap();
        client.shutdown().await.unwrap();

        let mut first = 0;
        while first < limits.window {
            first += read_data(&mut phone, id).await.unwrap().len();
        }
        assert_eq!(first, limits.window);
        assert!(
            timeout(Duration::from_millis(100), wire::read(&mut phone))
                .await
                .is_err()
        );
        control(&mut phone, id, "stream-window", json!({ "credit": 1 }))
            .await
            .unwrap();
        assert_eq!(read_data(&mut phone, id).await.unwrap(), vec![22]);
        assert_eq!(
            read_control(&mut phone, "stream-close")
                .await
                .unwrap()
                .stream_id,
            id
        );
        control(&mut phone, id, "stream-close", json!({}))
            .await
            .unwrap();
        relay.await.unwrap().unwrap();
        cancel.cancel();
    })
    .await;
}

#[tokio::test]
async fn rejects_data_after_receive_credit_is_exhausted() {
    for limits in [MuxLimits::LEGACY, MuxLimits::CURRENT] {
        check_receive_window(limits).await;
    }
}

async fn check_receive_window(limits: MuxLimits) {
    check(async {
        let (host, mut phone) = tokio::io::duplex(32 * 1024);
        let cancel = CancellationToken::new();
        let mux = Mux::start(host, cancel.clone(), 0, limits);
        let opening = tokio::spawn(async move { mux.connect("window.example:443", None).await });
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        control(&mut phone, id, "stream-opened", json!({}))
            .await
            .unwrap();
        let _stalled = opening.await.unwrap().unwrap();

        for _ in 0..limits.window / DATA_SIZE {
            send_data(&mut phone, id, vec![19; DATA_SIZE])
                .await
                .unwrap();
        }
        send_data(&mut phone, id, vec![1]).await.unwrap();
        assert_eq!(
            read_control(&mut phone, "stream-error")
                .await
                .unwrap()
                .stream_id,
            id
        );
        assert!(!cancel.is_cancelled());
        cancel.cancel();
    })
    .await;
}

async fn check(test: impl Future<Output = ()>) {
    timeout(TEST_TIMEOUT, test)
        .await
        .expect("AOA loopback test timed out");
}

async fn tunnel(
    endpoint: ProxyEndpoint,
    authority: &str,
    first_data: &[u8],
) -> io::Result<TcpStream> {
    let mut request =
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").into_bytes();
    request.extend_from_slice(first_data);
    let mut stream = send_request(endpoint, &request).await?;
    expect_connected(&mut stream).await?;
    Ok(stream)
}

async fn send_request(endpoint: ProxyEndpoint, request: &[u8]) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect(endpoint.address()).await?;
    stream.write_all(request).await?;
    Ok(stream)
}

async fn expect_connected(stream: &mut TcpStream) -> io::Result<()> {
    let mut reply = [0; b"HTTP/1.1 200 Connection Established\r\n\r\n".len()];
    stream.read_exact(&mut reply).await?;
    assert_eq!(&reply, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    Ok(())
}

struct SimStream {
    authority: String,
    credit: usize,
    received: VecDeque<u8>,
    peer_fin: bool,
    upload: usize,
}

async fn emulate_phone(
    io: DuplexStream,
    half_closed: Arc<AtomicUsize>,
    limits: MuxLimits,
) -> io::Result<()> {
    emulate_phone_with_bundle(io, half_closed, limits, None).await
}

async fn emulate_phone_with_bundle(
    mut io: DuplexStream,
    half_closed: Arc<AtomicUsize>,
    limits: MuxLimits,
    bundle: Option<Vec<u8>>,
) -> io::Result<()> {
    let intro = read_control(&mut io, "hello").await?;
    let mut last_id = intro.stream_id;
    assert_eq!(MuxLimits::from_peer(&intro.fields), MuxLimits::CURRENT);
    let mut fields = json!({
        "version": 1,
        "permission": "granted",
        "host_trust": "trusted",
        "fingerprint": intro.fields["fingerprint"],
        "capabilities": [CAPABILITY]
    });
    if limits.version == MuxLimits::CURRENT.version {
        fields["mux_version"] = json!(limits.version);
        fields["max_streams"] = json!(limits.max_streams);
    }
    if let Some(bundle) = &bundle {
        assert_eq!(intro.fields["host_bundle_protocol"], 1);
        fields["host_bundle"] = json!({
            "version": "0.2.0", "sha256": BUNDLE_DIGEST, "size": bundle.len()
        });
    }
    control(&mut io, intro.stream_id, "hello", fields).await?;

    let mut streams = HashMap::new();
    loop {
        let frame = wire::read(&mut io).await?;
        let id = frame.stream_id();
        let stream = match frame {
            Frame::Bundle(BundleFrame {
                hello_id,
                request_id,
                message,
            }) => {
                assert_eq!(hello_id, intro.stream_id);
                let data = bundle.as_deref().expect("no bundle requests to old phone");
                let BundleMessage::Get {
                    item: HostBundleItem::Binary,
                    offset,
                    length,
                } = message
                else {
                    panic!("unexpected bundle frame {message:?}");
                };
                let offset = usize::try_from(offset).unwrap();
                let message = if offset < data.len() {
                    BundleMessage::Data(data[offset..data.len().min(offset + length)].to_vec())
                } else {
                    BundleMessage::End {
                        ok: offset == data.len(),
                    }
                };
                wire::write(
                    &mut io,
                    &Frame::Bundle(BundleFrame {
                        hello_id,
                        request_id,
                        message,
                    }),
                )
                .await?;
                continue;
            }
            Frame::Control(message) => match message.kind.as_str() {
                "stream-open" => {
                    assert!(id > last_id);
                    last_id = id;
                    assert!(streams.len() < limits.max_streams);
                    match message.fields["target"].as_str() {
                        Some("health") => query_result(&mut io, id, b"ok").await?,
                        Some("connect") => {
                            let authority =
                                message.fields["authority"].as_str().unwrap().to_owned();
                            control(&mut io, id, "stream-opened", json!({})).await?;
                            if authority == "server-fin.example:443" {
                                control(&mut io, id, "stream-close", json!({})).await?;
                            }
                            assert!(
                                streams
                                    .insert(
                                        id,
                                        SimStream {
                                            authority,
                                            credit: limits.window,
                                            received: VecDeque::new(),
                                            peer_fin: false,
                                            upload: 0,
                                        }
                                    )
                                    .is_none()
                            );
                        }
                        Some(unexpected) => panic!("unsupported open target {unexpected}"),
                        None => unreachable!("open without target"),
                    }
                    continue;
                }
                "stream-window" => {
                    let Some(stream) = streams.get_mut(&id) else {
                        continue;
                    };
                    stream.credit += message.fields["credit"].as_u64().unwrap() as usize;
                    assert!(stream.credit <= limits.window);
                    stream
                }
                "stream-close" => {
                    let stream = streams.get_mut(&id).unwrap();
                    if stream.authority == "server-fin.example:443" {
                        half_closed.store(stream.upload, Ordering::Relaxed);
                        streams.remove(&id);
                        continue;
                    }
                    stream.peer_fin = true;
                    stream
                }
                kind => panic!("unexpected control {kind}"),
            },
            Frame::Data { data, .. } => {
                let stream = streams.get_mut(&id).unwrap();
                if stream.authority == "reset.example:443" {
                    control(&mut io, id, "stream-error", json!({})).await?;
                    streams.remove(&id);
                    continue;
                }
                stream.upload += data.len();
                control(&mut io, id, "stream-window", json!({"credit": data.len()})).await?;
                if stream.authority != "server-fin.example:443" {
                    stream.received.extend(data);
                }
                stream
            }
        };

        while stream.credit > 0 && !stream.received.is_empty() {
            let len = stream.credit.min(DATA_SIZE).min(stream.received.len());
            stream.credit -= len;
            send_data(&mut io, id, stream.received.drain(..len).collect()).await?;
        }
        if stream.peer_fin && stream.received.is_empty() {
            control(&mut io, id, "stream-close", json!({})).await?;
            streams.remove(&id);
        }
    }
}

async fn read_control(io: &mut (impl AsyncRead + Unpin), kind: &str) -> io::Result<Control> {
    match wire::read(io).await? {
        Frame::Control(control) => {
            assert_eq!(control.kind, kind);
            Ok(control)
        }
        _ => panic!("expected {kind}"),
    }
}

async fn read_data(io: &mut (impl AsyncRead + Unpin), id: u32) -> io::Result<Vec<u8>> {
    match wire::read(io).await? {
        Frame::Data { stream_id, data } => {
            assert_eq!(stream_id, id);
            Ok(data)
        }
        _ => panic!("expected data"),
    }
}

async fn control(
    io: &mut (impl AsyncWrite + Unpin),
    id: u32,
    kind: &str,
    fields: serde_json::Value,
) -> io::Result<()> {
    wire::write(io, &Control::new(kind, id, fields).into()).await
}

async fn send_data(io: &mut (impl AsyncWrite + Unpin), id: u32, data: Vec<u8>) -> io::Result<()> {
    wire::write(
        io,
        &Frame::Data {
            stream_id: id,
            data,
        },
    )
    .await
}

async fn query_result(io: &mut (impl AsyncWrite + Unpin), id: u32, body: &[u8]) -> io::Result<()> {
    let mut response = Control::new("stream-data", id, json!({}));
    response.payload = STANDARD.encode(body);
    wire::write(io, &response.into()).await?;
    control(io, id, "stream-close", json!({})).await
}
