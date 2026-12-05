use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use pdalink_core::{
    DEFAULT_PROBE_TARGET, Paths, ProxyEndpoint, RuntimeState, verified_probe_on_interface,
};
use pdalink_tun::RouteDnsGuard;
use rustix::fs::OFlags;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    READY_PROBE_INTERVAL,
    app::{Result, problem},
    state::{self, PROXY_READY},
};

const RUNTIME_DIR: &str = "/run/pdalink-rust";
const METHOD_SOCKET: &str = "/run/pdalink-rust/system.sock";
const TUN_NAME: &str = "pdalink-rust0";
const TUN_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 54);
const VIRTUAL_DNS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
const MTU: u16 = 1400;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(clap::Args)]
pub struct StartOptions {
    /// Rust desktop client's status file, specified explicitly when running under sudo
    #[arg(long)]
    state_file: Option<PathBuf>,
    /// Route only these IPv4 prefixes, plus virtual DNS (for scoped testing)
    #[arg(long = "route", value_parser = ipv4_prefix)]
    routes: Vec<String>,
}

#[derive(Clone, Eq, PartialEq, Deserialize)]
struct Route {
    dev: String,
    gateway: Option<Ipv4Addr>,
}

fn ipv4_prefix(raw: &str) -> std::result::Result<String, &'static str> {
    let (address, bits) = raw.split_once('/').ok_or("expected IPv4 CIDR notation")?;
    let address: Ipv4Addr = address.parse().map_err(|_| "expected an IPv4 address")?;
    let bits: u32 = bits
        .parse()
        .map_err(|_| "expected a prefix length from 1 to 32")?;
    let host_mask = u32::MAX.checked_shr(bits).unwrap_or(0);
    if !(1..=32).contains(&bits) || (u32::from(address) & host_mask) != 0 {
        return Err("expected an aligned IPv4 network with prefix length from 1 to 32");
    }
    Ok(format!("{address}/{bits}"))
}

pub async fn start(paths: &Paths, options: StartOptions, cancel: &CancellationToken) -> Result<()> {
    if uzers::get_effective_uid() != 0 {
        return Err(problem(
            "system start requires root for TUN, routes and systemd-resolved",
        ));
    }
    let _owner = lock_runtime()?;
    let listener = UnixListener::bind(METHOD_SOCKET)?;
    let _socket = SocketFile;
    fs::set_permissions(METHOD_SOCKET, fs::Permissions::from_mode(0o666))?;
    let (state, status) = watch::channel(json!({"mode":"parked","interface":TUN_NAME}));
    let stop_signal = cancel.child_token();
    let service = serve(listener, status, stop_signal.clone());
    let tunnel = supervise(
        options.state_file.unwrap_or_else(|| paths.state_file()),
        options.routes,
        state,
        &stop_signal,
    );
    // Keep serving the stop request until the tunnel has closed and the kernel
    // has removed its routes, including when the CLI is interrupted.
    tokio::pin!(service, tunnel);
    tokio::select! {
        biased;
        result = &mut tunnel => result,
        result = &mut service => {
            stop_signal.cancel();
            tunnel.await?;
            result
        }
    }
}

pub async fn status() -> Result<Value> {
    query(false).await
}

pub async fn stop() -> Result<()> {
    query(true).await?;
    Ok(())
}

async fn query(stop: bool) -> Result<Value> {
    let mut socket = match UnixStream::connect(METHOD_SOCKET).await {
        Ok(socket) => socket,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(json!({"mode":"stopped"}));
        }
        Err(error) => return Err(error.into()),
    };
    timeout(Duration::from_secs(10), async {
        socket.write_all(&[u8::from(stop)]).await?;
        let mut response = Vec::new();
        socket.take(4096).read_to_end(&mut response).await?;
        if stop && response.is_empty() {
            wait_for_tunnel_stop().await?;
            return Ok(json!({"mode":"stopped"}));
        }
        let result: Value = serde_json::from_slice(&response)?;
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            return Err(problem(error));
        }
        Ok(result)
    })
    .await?
}

async fn wait_for_tunnel_stop() -> Result<()> {
    let owner = File::open(Path::new(RUNTIME_DIR).join("system.lock"))?;
    loop {
        match owner.try_lock_shared() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(50)).await,
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

async fn serve(
    listener: UnixListener,
    status: watch::Receiver<Value>,
    stop: CancellationToken,
) -> Result<()> {
    loop {
        let (mut socket, credentials) = {
            let (socket, _) = listener.accept().await?;
            let credentials = socket.peer_cred()?;
            (socket, credentials)
        };
        let mode = status.borrow().clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = timeout(Duration::from_secs(2), async {
                let action = socket.read_u8().await?;
                let response = match action {
                    1 if credentials.uid() == 0 => {
                        stop.cancel();
                        return Ok(());
                    }
                    1 => json!({"error":"system stop requires root"}),
                    0 => mode,
                    _ => json!({"error":"unknown system request"}),
                };
                socket.write_all(response.to_string().as_bytes()).await
            })
            .await;
        });
    }
}

fn lock_runtime() -> Result<File> {
    match fs::DirBuilder::new().mode(0o755).create(RUNTIME_DIR) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(RUNTIME_DIR)?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(problem(
            "system tunnel needs a root-owned private-writer runtime directory",
        ));
    }
    let owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(Path::new(RUNTIME_DIR).join("system.lock"))?;
    owner
        .try_lock()
        .map_err(|error| problem(format!("cannot lock system tunnel: {error}")))?;
    match fs::remove_file(METHOD_SOCKET) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(owner)
}

struct SocketFile;

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(METHOD_SOCKET);
    }
}

async fn supervise(
    state_file: PathBuf,
    routes: Vec<String>,
    status: watch::Sender<Value>,
    stop: &CancellationToken,
) -> Result<()> {
    let mut retry = Instant::now();
    while !stop.is_cancelled() {
        let Some((proxy, route)) = ready_link(&state_file).await else {
            if wait_or_stop(CHECK_INTERVAL, stop).await {
                break;
            }
            continue;
        };
        if Instant::now() < retry || !healthy(proxy, &route, stop).await {
            if wait_or_stop(CHECK_INTERVAL, stop).await {
                break;
            }
            continue;
        }
        let session = stop.child_token();
        match tokio::select! {
            biased;
            () = stop.cancelled() => break,
            result = open_tun(&routes, proxy, &route) => result,
        } {
            Ok(device) => {
                status.send_replace(json!({"mode":"active","interface":TUN_NAME}));
                let engine = pdalink_tun::run(
                    device,
                    MTU,
                    proxy.address(),
                    VIRTUAL_DNS,
                    RouteDnsGuard::default(),
                    &session,
                );
                tokio::pin!(engine);
                let result = tokio::select! {
                    result = &mut engine => result,
                    () = watch_link(&state_file, proxy, &route, stop) => {
                        session.cancel();
                        engine.await
                    }
                };
                let detail = result.err().map(|error| error.to_string());
                status.send_replace(json!({"mode":"parked","interface":TUN_NAME,"detail":detail}));
            }
            Err(error) => {
                status.send_replace(
                    json!({"mode":"parked","interface":TUN_NAME,"detail":error.to_string()}),
                );
            }
        }
        retry = Instant::now() + RETRY_INTERVAL;
        if wait_or_stop(CHECK_INTERVAL, stop).await {
            break;
        }
    }
    Ok(())
}

fn read_ready_proxy(state_file: &Path) -> Option<ProxyEndpoint> {
    // A privileged reader follows a regular, bounded file atomically replaced by the client.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(state_file)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut data = Vec::new();
    file.take(65_537).read_to_end(&mut data).ok()?;
    if data.len() > 65_536 {
        return None;
    }
    let state: RuntimeState = serde_json::from_slice(&data).ok()?;
    if state.mode != PROXY_READY || !state.connection.ready() {
        return None;
    }
    state.proxy_url.parse().ok()
}

async fn ready_link(state_file: &Path) -> Option<(ProxyEndpoint, Route)> {
    let usb = if state::usb_state_is_live(state_file) {
        read_ready_proxy(&state::usb_state_path(state_file))
            .filter(|proxy| proxy.address().ip().is_loopback())
    } else {
        None
    };
    let proxy = usb.or_else(|| read_ready_proxy(state_file))?;
    let route = route_to(proxy).await?;
    (route.gateway.is_none() && route.dev != TUN_NAME).then_some((proxy, route))
}

async fn route_to(proxy: ProxyEndpoint) -> Option<Route> {
    let host = proxy.address().ip().to_string();
    let output = network("ip", &["-j", "-4", "route", "get", &host])
        .await
        .ok()?;
    serde_json::from_slice::<Vec<Route>>(&output)
        .ok()?
        .into_iter()
        .next()
}

async fn healthy(proxy: ProxyEndpoint, route: &Route, stop: &CancellationToken) -> bool {
    verified_probe_on_interface(proxy, DEFAULT_PROBE_TARGET, PROBE_TIMEOUT, stop, &route.dev)
        .await
        .is_ok_and(|state| state.ready())
}

async fn watch_link(
    state_file: &Path,
    proxy: ProxyEndpoint,
    route: &Route,
    stop: &CancellationToken,
) {
    let mut next_probe = Instant::now() + READY_PROBE_INTERVAL;
    while !wait_or_stop(CHECK_INTERVAL, stop).await {
        if ready_link(state_file).await.as_ref() != Some(&(proxy, route.clone())) {
            return;
        }
        if Instant::now() >= next_probe {
            if !healthy(proxy, route, stop).await {
                return;
            }
            next_probe = Instant::now() + READY_PROBE_INTERVAL;
        }
    }
}

async fn wait_or_stop(delay: Duration, stop: &CancellationToken) -> bool {
    tokio::select! {
        () = stop.cancelled() => true,
        () = sleep(delay) => false,
    }
}

async fn open_tun(
    routes: &[String],
    proxy: ProxyEndpoint,
    upstream: &Route,
) -> Result<tun::AsyncDevice> {
    if Path::new("/sys/class/net").join(TUN_NAME).exists() {
        return Err(problem(
            "the system tunnel interface name is already in use",
        ));
    }
    let mut config = tun::Configuration::default();
    config
        .tun_name(TUN_NAME)
        .address(TUN_ADDRESS)
        .destination(VIRTUAL_DNS)
        .netmask(Ipv4Addr::new(255, 255, 255, 252))
        .mtu(MTU)
        .up();
    let device = tun::create_as_async(&config)?;

    // Attach every change to the nonpersistent interface. Its fd owns the
    // interface, routes and resolved link DNS even if the process is killed.
    let full = ["0.0.0.0/1", "128.0.0.0/1"];
    let scoped: Vec<_> = routes.iter().map(String::as_str).collect();
    let prefixes = if routes.is_empty() {
        &full[..]
    } else {
        &scoped
    };
    for prefix in prefixes.iter().copied().chain(["198.18.0.0/15"]) {
        network("ip", &["-4", "route", "add", prefix, "dev", TUN_NAME]).await?;
    }
    if route_to(proxy).await.as_ref() != Some(upstream) {
        return Err(problem(
            "the system routes interfere with the proxy's upstream route",
        ));
    }
    network("resolvectl", &["dns", TUN_NAME, &VIRTUAL_DNS.to_string()]).await?;
    network("resolvectl", &["dnssec", TUN_NAME, "no"]).await?;
    network("resolvectl", &["dnsovertls", TUN_NAME, "no"]).await?;
    network("resolvectl", &["domain", TUN_NAME, "~."]).await?;
    Ok(device)
}

async fn network(program: &str, args: &[&str]) -> Result<Vec<u8>> {
    let output = timeout(
        Duration::from_secs(3),
        Command::new(program).args(args).kill_on_drop(true).output(),
    )
    .await??;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(problem(format!(
            "{program} {}: {}",
            args.join(" "),
            detail.trim()
        )));
    }
    Ok(output.stdout)
}
