use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use pdalink_core::{
    DEFAULT_PROBE_TARGET, HostUpdateStatus, LinkTransport, Paths, ProxyEndpoint, RuntimeState,
    verified_probe_on_interface,
};
use pdalink_tun::RouteDnsGuard;
use rustix::fs::{OFlags, major, minor};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    sync::watch,
    time::{Instant, MissedTickBehavior, interval_at, sleep, sleep_until, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    READY_PROBE_INTERVAL,
    app::{Result, problem},
    host_update,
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
// The USB supervisor retries a failed probe after 2 s. Allow a few retries
// through transient AOA slot saturation, with a hard cap on retaining the TUN.
const AOA_PROBE_RETRY: Duration = Duration::from_secs(2);
const AOA_GRACE: Duration = Duration::from_secs(10);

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

#[derive(PartialEq)]
struct ReadyLink {
    proxy: ProxyEndpoint,
    route: Route,
    aoa: bool,
}

// The USB status file predates session IDs. The live lock owner, its listening
// socket and its open USB device identify an AOA session without changing the pilot.
struct AoaSession {
    owner: u32,
    listener_fd: PathBuf,
    listener: PathBuf,
    usb_fd: PathBuf,
    usb_device: PathBuf,
    usb_identity: (u64, u64),
}

impl AoaSession {
    fn capture(state_file: &Path, proxy: ProxyEndpoint) -> Option<Self> {
        let owner = usb_lock_owner(state_file)?;
        let addr = proxy.address();
        let local = format!(
            "{:08X}:{:04X}",
            u32::from_le_bytes(addr.ip().octets()),
            addr.port()
        );
        let table = fs::read_to_string("/proc/net/tcp").ok()?;
        let inode = table.lines().skip(1).find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            (fields.nth(1)? == local && fields.nth(1)? == "0A")
                .then(|| fields.nth(5))
                .flatten()
        })?;
        let listener = PathBuf::from(format!("socket:[{inode}]"));
        let mut listener_fd = None;
        let mut usb = None;
        for entry in fs::read_dir(format!("/proc/{owner}/fd")).ok()?.flatten() {
            let fd = entry.path();
            let Ok(target) = fs::read_link(&fd) else {
                continue;
            };
            if target == listener {
                listener_fd = Some(fd);
            } else if target.starts_with("/dev/bus/usb") {
                if let Some(identity) = accessory_identity(&target) {
                    usb = Some((fd, target, identity));
                }
            }
        }
        let (usb_fd, usb_device, usb_identity) = usb?;
        let session = Self {
            owner,
            listener_fd: listener_fd?,
            listener,
            usb_fd,
            usb_device,
            usb_identity,
        };
        session.is_live(state_file).then_some(session)
    }

    fn is_live(&self, state_file: &Path) -> bool {
        usb_lock_owner(state_file) == Some(self.owner)
            && fs::read_link(&self.listener_fd).ok().as_ref() == Some(&self.listener)
            && fs::read_link(&self.usb_fd).ok().as_ref() == Some(&self.usb_device)
            && accessory_identity(&self.usb_device) == Some(self.usb_identity)
    }
}

fn usb_lock_owner(state_file: &Path) -> Option<u32> {
    let meta = fs::symlink_metadata(state::usb_lock_path(state_file)).ok()?;
    if !meta.is_file() {
        return None;
    }
    let id = format!(
        "{:02x}:{:02x}:{}",
        major(meta.dev()),
        minor(meta.dev()),
        meta.ino()
    );
    fs::read_to_string("/proc/locks")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.nth(1)? != "FLOCK" || fields.nth(1)? != "WRITE" {
                return None;
            }
            let owner = fields.next()?.parse().ok()?;
            (fields.next()? == id).then_some(owner)
        })
}

fn accessory_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.file_type().is_char_device() {
        return None;
    }
    let sys = PathBuf::from(format!(
        "/sys/dev/char/{}:{}",
        major(meta.rdev()),
        minor(meta.rdev())
    ));
    let vendor = fs::read_to_string(sys.join("idVendor")).ok()?;
    let product = fs::read_to_string(sys.join("idProduct")).ok()?;
    (vendor.trim() == "18d1" && matches!(product.trim(), "2d00" | "2d01"))
        .then_some((meta.dev(), meta.ino()))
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
    let state_file = options.state_file.unwrap_or_else(|| paths.state_file());
    let service = serve(listener, status, stop_signal.clone(), &state_file);
    let tunnel = supervise(state_file.clone(), options.routes, state, &stop_signal);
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
    state_file: &Path,
) -> Result<()> {
    let mut update = host_update::observe(None);
    let mut poll = tokio::time::interval(CHECK_INTERVAL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let (mut socket, _) = tokio::select! {
            _ = poll.tick() => {
                let found = system_update(state_file);
                if found.state == "available" && found.offered != update.offered {
                    eprintln!("PdaLink system host bundle update available: {}", found.offered.as_deref().unwrap_or_default());
                }
                update = found;
                continue;
            }
            accepted = listener.accept() => accepted?,
        };
        let credentials = socket.peer_cred()?;
        let mut mode = status.borrow().clone();
        mode["update"] = serde_json::to_value(&update)?;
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

fn system_update(state_file: &Path) -> HostUpdateStatus {
    let mut update = host_update::observe(None);
    if state::usb_state_is_live(state_file)
        && let Some(usb) = read_runtime_state(&state::usb_state_path(state_file))
        && usb.transport == LinkTransport::Aoa
        && let Some(offered) = usb.update.and_then(|status| status.offered)
    {
        if host_update::is_newer(&offered) {
            update.state = "available".into();
        }
        update.offered = Some(offered);
    }
    update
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
        let Some(link) = ready_link(&state_file).await else {
            if wait_or_stop(CHECK_INTERVAL, stop).await {
                break;
            }
            continue;
        };
        if Instant::now() < retry || !healthy(link.proxy, &link.route, stop).await {
            if wait_or_stop(CHECK_INTERVAL, stop).await {
                break;
            }
            continue;
        }
        let aoa = link
            .aoa
            .then(|| AoaSession::capture(&state_file, link.proxy))
            .flatten();
        if link.aoa && aoa.is_none() {
            eprintln!("AOA TUN session identity unavailable; using strict health checks");
        }
        let session = stop.child_token();
        match tokio::select! {
            biased;
            () = stop.cancelled() => break,
            result = open_tun(&routes, link.proxy, &link.route) => result,
        } {
            Ok(device) => {
                status.send_replace(json!({"mode":"active","interface":TUN_NAME}));
                let engine = pdalink_tun::run(
                    device,
                    MTU,
                    link.proxy.address(),
                    VIRTUAL_DNS,
                    RouteDnsGuard::default(),
                    &session,
                );
                tokio::pin!(engine);
                let result = tokio::select! {
                    result = &mut engine => result,
                    () = watch_link(&state_file, &link, aoa.as_ref(), stop) => {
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

fn read_runtime_state(state_file: &Path) -> Option<RuntimeState> {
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
    serde_json::from_slice(&data).ok()
}

fn ready_proxy(state: &RuntimeState) -> Option<ProxyEndpoint> {
    if state.mode != PROXY_READY || !state.connection.ready() {
        return None;
    }
    state.proxy_url.parse().ok()
}

async fn ready_link(state_file: &Path) -> Option<ReadyLink> {
    let usb = state::usb_state_is_live(state_file)
        .then(|| read_runtime_state(&state::usb_state_path(state_file)))
        .flatten();
    let usb_proxy = usb
        .as_ref()
        .and_then(ready_proxy)
        .filter(|proxy| proxy.address().ip().is_loopback());
    let aoa = usb_proxy.is_some() && usb.is_some_and(|usb| usb.transport == LinkTransport::Aoa);
    let proxy = usb_proxy.or_else(|| ready_proxy(&read_runtime_state(state_file)?))?;
    let route = route_to(proxy).await?;
    (route.gateway.is_none() && route.dev != TUN_NAME).then_some(ReadyLink { proxy, route, aoa })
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LinkObservation {
    Ready,
    Recovering,
    Changed,
}

#[derive(Debug, Eq, PartialEq)]
enum TunnelDecision {
    Keep(Option<Instant>),
    TearDown,
}

fn tunnel_decision(
    link: LinkObservation,
    probe_ok: bool,
    allow_grace: bool,
    failed_since: Option<Instant>,
    now: Instant,
) -> TunnelDecision {
    use TunnelDecision::{Keep, TearDown};
    if link == LinkObservation::Changed
        || failed_since.is_some_and(|start| now - start >= AOA_GRACE)
    {
        return TearDown;
    }
    if link == LinkObservation::Ready && probe_ok {
        return Keep(None);
    }
    if allow_grace {
        return Keep(Some(failed_since.unwrap_or(now)));
    }
    TearDown
}

async fn observe_link(
    state_file: &Path,
    link: &ReadyLink,
    aoa: Option<&AoaSession>,
) -> LinkObservation {
    use LinkObservation::{Changed, Ready};
    let Some(aoa) = aoa else {
        return if ready_link(state_file).await.as_ref() == Some(link) {
            Ready
        } else {
            Changed
        };
    };
    let Some(usb) = read_runtime_state(&state::usb_state_path(state_file)) else {
        return Changed;
    };
    let observed = observe_usb_state(&usb, link.proxy);
    if observed == Changed
        || !aoa.is_live(state_file)
        || route_to(link.proxy).await.as_ref() != Some(&link.route)
    {
        return Changed;
    }
    observed
}

fn observe_usb_state(usb: &RuntimeState, proxy: ProxyEndpoint) -> LinkObservation {
    use LinkObservation::{Changed, Ready, Recovering};
    if usb.transport != LinkTransport::Aoa
        || usb.proxy_url.parse().ok() != Some(proxy)
        || usb.local_port != proxy.address().port()
    {
        return Changed;
    }
    if ready_proxy(usb) == Some(proxy) {
        Ready
    } else if usb.mode == "recovering-usb" && usb.last_error_code == "usb-https-probe" {
        Recovering
    } else {
        Changed
    }
}

async fn watch_link(
    state_file: &Path,
    link: &ReadyLink,
    aoa: Option<&AoaSession>,
    stop: &CancellationToken,
) {
    let now = Instant::now();
    let mut check = interval_at(now + CHECK_INTERVAL, CHECK_INTERVAL);
    check.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut next_probe = now + READY_PROBE_INTERVAL;
    let mut probe = None;
    let mut probe_ok = true;
    let mut failed_since = None;

    loop {
        let deadline = failed_since.map(|start| start + AOA_GRACE);
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                eprintln!("AOA TUN health grace expired");
                return;
            }
            ok = async { probe.as_mut().unwrap().await }, if probe.is_some() => {
                probe = None;
                probe_ok = ok;
                next_probe = Instant::now() + if ok { READY_PROBE_INTERVAL } else { AOA_PROBE_RETRY };
            }
            _ = check.tick() => {}
            () = sleep_until(next_probe), if probe.is_none() => {
                probe = Some(Box::pin(healthy(link.proxy, &link.route, stop)));
                continue;
            }
        }

        let observation = observe_link(state_file, link, aoa);
        let observed = if let Some(deadline) = deadline {
            match timeout_at(deadline, observation).await {
                Ok(observed) => observed,
                Err(_) => {
                    eprintln!("AOA TUN health grace expired");
                    return;
                }
            }
        } else {
            observation.await
        };
        let now = Instant::now();
        let TunnelDecision::Keep(since) =
            tunnel_decision(observed, probe_ok, aoa.is_some(), failed_since, now)
        else {
            if failed_since.is_some() {
                eprintln!("AOA TUN link changed or health grace expired");
            }
            return;
        };
        if since.is_some() && failed_since.is_none() {
            eprintln!("AOA TUN health grace started ({observed:?}, system probe OK: {probe_ok})");
            next_probe = now + AOA_PROBE_RETRY;
        } else if since.is_none() && failed_since.is_some() {
            eprintln!("AOA TUN health recovered during grace");
        }
        failed_since = since;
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

#[cfg(test)]
mod tests {
    use super::{LinkObservation::*, TunnelDecision::*, *};

    #[test]
    fn first_probe_or_usb_failure_keeps_the_tunnel() {
        let now = Instant::now();
        assert_eq!(
            tunnel_decision(Ready, false, true, None, now),
            Keep(Some(now))
        );
        assert_eq!(
            tunnel_decision(Recovering, true, true, None, now),
            Keep(Some(now))
        );
        assert_eq!(tunnel_decision(Ready, false, false, None, now), TearDown);
    }

    #[test]
    fn continuous_failure_expires_the_grace() {
        let start = Instant::now();
        assert_eq!(
            tunnel_decision(
                Recovering,
                false,
                true,
                Some(start),
                start + Duration::from_secs(9)
            ),
            Keep(Some(start))
        );
        assert_eq!(
            tunnel_decision(Recovering, false, true, Some(start), start + AOA_GRACE),
            TearDown
        );
        assert_eq!(
            tunnel_decision(
                Ready,
                false,
                true,
                Some(start),
                start + Duration::from_secs(11)
            ),
            TearDown
        );
    }

    #[test]
    fn replacement_port_tears_down_immediately() {
        let start = Instant::now();
        let proxy: ProxyEndpoint = "http://127.0.0.1:38515".parse().unwrap();
        let replacement = RuntimeState {
            transport: LinkTransport::Aoa,
            proxy_url: "http://127.0.0.1:38516".into(),
            local_port: 38516,
            mode: "recovering-usb".into(),
            last_error_code: "usb-https-probe".into(),
            ..RuntimeState::default()
        };
        let observed = observe_usb_state(&replacement, proxy);
        assert_eq!(
            tunnel_decision(observed, true, true, Some(start), start),
            TearDown
        );
    }

    #[test]
    fn success_clears_the_grace() {
        let start = Instant::now();
        let now = start + AOA_PROBE_RETRY;
        assert_eq!(
            tunnel_decision(Ready, true, true, Some(start), now),
            Keep(None)
        );
        assert_eq!(
            tunnel_decision(Ready, false, true, None, now),
            Keep(Some(now))
        );
    }
}
