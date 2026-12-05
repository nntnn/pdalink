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
use crate::aoa::wire::{DATA_SIZE, WINDOW};

const TEST_TIMEOUT: Duration = Duration::from_secs(12);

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
        let peer = tokio::spawn(async move { emulate_phone(phone, result).await });
        let session = Session::start_on_wire(host, cancel.clone(), "fake-fingerprint", "test")
            .await
            .unwrap();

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
                let data: Vec<u8> = (0..WINDOW * 2 + 29).map(|i| (i + id) as u8).collect();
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
async fn uploader_waits_until_peer_returns_credit() {
    check(async {
        let (host, mut phone) = tokio::io::duplex(32 * 1024);
        let cancel = CancellationToken::new();
        let mux = Mux::start(host, cancel.clone(), 0);
        let opening = tokio::spawn(async move { mux.connect("window.example:443").await });
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        control(&mut phone, id, "stream-opened", json!({}))
            .await
            .unwrap();
        let stream = opening.await.unwrap().unwrap();
        let (mut client, proxy) = tokio::io::duplex(WINDOW * 2);
        let (read, write) = tokio::io::split(proxy);
        let relay = tokio::spawn(async move { stream.relay(read, write).await });
        client.write_all(&vec![22; WINDOW + 1]).await.unwrap();
        client.shutdown().await.unwrap();

        let mut first = 0;
        while first < WINDOW {
            first += read_data(&mut phone, id).await.unwrap().len();
        }
        assert_eq!(first, WINDOW);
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
    check(async {
        let (host, mut phone) = tokio::io::duplex(32 * 1024);
        let cancel = CancellationToken::new();
        let mux = Mux::start(host, cancel.clone(), 0);
        let opening = tokio::spawn(async move { mux.connect("window.example:443").await });
        let id = read_control(&mut phone, "stream-open")
            .await
            .unwrap()
            .stream_id;
        control(&mut phone, id, "stream-opened", json!({}))
            .await
            .unwrap();
        let _stalled = opening.await.unwrap().unwrap();

        for _ in 0..WINDOW / DATA_SIZE {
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
    let mut stream = TcpStream::connect(endpoint.address()).await?;
    let mut request =
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").into_bytes();
    request.extend_from_slice(first_data);
    stream.write_all(&request).await?;
    let mut reply = [0; b"HTTP/1.1 200 Connection Established\r\n\r\n".len()];
    stream.read_exact(&mut reply).await?;
    assert_eq!(&reply, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    Ok(stream)
}

struct SimStream {
    authority: String,
    credit: usize,
    received: VecDeque<u8>,
    peer_fin: bool,
    upload: usize,
}

async fn emulate_phone(mut io: DuplexStream, half_closed: Arc<AtomicUsize>) -> io::Result<()> {
    let intro = read_control(&mut io, "hello").await?;
    let mut last_id = intro.stream_id;
    control(
        &mut io,
        intro.stream_id,
        "hello",
        json!({
            "version": 1,
            "permission": "granted",
            "host_trust": "trusted",
            "fingerprint": intro.fields["fingerprint"],
            "capabilities": [CAPABILITY]
        }),
    )
    .await?;

    let mut streams = HashMap::new();
    loop {
        let frame = wire::read(&mut io).await?;
        let id = frame.stream_id();
        let stream = match frame {
            Frame::Control(message) => match message.kind.as_str() {
                "stream-open" => {
                    assert!(id > last_id);
                    last_id = id;
                    match message.fields["target"].as_str() {
                        Some("proxy-pac") => {
                            query_result(&mut io, id, b"function FindProxyForURL(url, host) { return \"PROXY 127.0.0.1:8787; DIRECT\"; }").await?;
                        }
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
                                            credit: WINDOW,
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
                    assert!(stream.credit <= WINDOW);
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
