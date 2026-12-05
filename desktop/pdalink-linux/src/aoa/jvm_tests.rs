use std::{env, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::Session;

const LIMIT: Duration = Duration::from_secs(30);

#[tokio::test]
#[ignore = "requires the desktop JDK and Android mux test classpath"]
async fn rust_proxy_and_android_mux_exchange_connect_data() {
    let java = env::var_os("PDALINK_AOA_TEST_JAVA").expect("set PDALINK_AOA_TEST_JAVA");
    let classpath =
        env::var_os("PDALINK_AOA_TEST_CLASSPATH").expect("set PDALINK_AOA_TEST_CLASSPATH");
    let link = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut android = Command::new(java)
        .arg("-cp")
        .arg(classpath)
        .arg("dev.pdalink.prototype.ProductUsbMuxTest")
        .arg(link.local_addr().unwrap().port().to_string())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let stop = CancellationToken::new();
    let (wire, _) = timeout(LIMIT, link.accept()).await.unwrap().unwrap();
    wire.set_nodelay(true).unwrap();
    let session = timeout(
        LIMIT,
        Session::start_on_wire(wire, stop.clone(), "test-host", "test-host"),
    )
    .await
    .unwrap()
    .unwrap();
    let address = session.endpoint().address();

    timeout(LIMIT, async {
        let mut pac = TcpStream::connect(address).await.unwrap();
        pac.write_all(b"GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        pac.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains(&format!("PROXY {address}")));

        let mut tunnels = JoinSet::new();
        for stream in 0..20_usize {
            tunnels.spawn(async move {
                let socket = TcpStream::connect(address).await.unwrap();
                let (mut input, mut output) = socket.into_split();
                output
                    .write_all(b"CONNECT echo.test:443 HTTP/1.1\r\nHost: echo.test:443\r\n\r\n")
                    .await
                    .unwrap();
                assert_connect_ok(&mut input).await;
                let data: Vec<_> = (0..524_417)
                    .map(|offset| (offset ^ (offset >> 7) ^ stream) as u8)
                    .collect();
                let ((), response) = tokio::join!(
                    async {
                        output.write_all(&data).await.unwrap();
                        output.shutdown().await.unwrap();
                    },
                    async {
                        let mut response = Vec::new();
                        input.read_to_end(&mut response).await.unwrap();
                        response
                    },
                );
                let Some(echo) = response.strip_suffix(b"upstream-eof") else {
                    panic!("missing reply sent after upstream observed FIN");
                };
                assert_eq!(echo, data);
            });
        }
        while let Some(result) = tunnels.join_next().await {
            result.unwrap();
        }

        let mut reset = TcpStream::connect(address).await.unwrap();
        reset
            .write_all(b"CONNECT reset.test:443 HTTP/1.1\r\nHost: reset.test:443\r\n\r\n")
            .await
            .unwrap();
        assert_connect_ok(&mut reset).await;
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

async fn assert_connect_ok(input: &mut (impl AsyncReadExt + Unpin)) {
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        assert!(response.len() < 8192);
        response.push(input.read_u8().await.unwrap());
    }
    assert!(response.starts_with(b"HTTP/1.1 200"));
}
