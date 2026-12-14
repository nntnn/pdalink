use std::{
    fs::{self, File, OpenOptions},
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

use pdalink_core::{
    DEFAULT_PROBE_TARGET, HostUpdateStatus, LinkTransport, Paths, ProxyEndpoint, RuntimeState,
    UserConfig, verified_probe,
};
use rustix::fs::OFlags;
use tokio::{process::Command, sync::watch, time};
use tokio_util::sync::CancellationToken;

use crate::{
    READY_PROBE_INTERVAL, aoa,
    app::{Result, problem},
    host_update::{self, Store},
    state::{self, PROXY_READY},
};

const ADB_REMOTE_PORT: u16 = 8000;
const ADB_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(2);
const CHECK: Duration = Duration::from_millis(400);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum Preference {
    #[default]
    Auto,
    Adb,
    Aoa,
}

enum Link {
    Adb(Forward),
    Aoa(aoa::Session),
}

impl Link {
    fn endpoint(&self) -> ProxyEndpoint {
        match self {
            Self::Adb(forward) => forward.endpoint,
            Self::Aoa(session) => session.endpoint(),
        }
    }

    fn transport(&self) -> LinkTransport {
        match self {
            Self::Adb(_) => LinkTransport::Adb,
            Self::Aoa(_) => LinkTransport::Aoa,
        }
    }

    async fn close(self) {
        if let Self::Adb(forward) = self {
            forward.close().await;
        }
    }
}

struct Forward {
    endpoint: ProxyEndpoint,
    device: String,
}

impl Forward {
    async fn start(device: String) -> Result<Self> {
        let remote = format!("tcp:{ADB_REMOTE_PORT}");
        let port = adb(&["-s", &device, "forward", "tcp:0", &remote])
            .await?
            .parse::<u16>()?;
        Ok(Self {
            endpoint: ProxyEndpoint::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))?,
            device,
        })
    }

    async fn close(self) {
        let local = format!("tcp:{}", self.endpoint.address().port());
        let remote = format!("tcp:{ADB_REMOTE_PORT}");
        let listed = adb(&["forward", "--list"]).await;
        if listed.is_ok_and(|list| {
            list.lines().any(|line| {
                line.split_ascii_whitespace()
                    .eq([self.device.as_str(), &local, &remote])
            })
        }) {
            let _ = adb(&["-s", &self.device, "forward", "--remove", &local]).await;
        }
    }
}

async fn adb(args: &[&str]) -> Result<String> {
    let output = time::timeout(
        ADB_TIMEOUT,
        Command::new("adb").args(args).kill_on_drop(true).output(),
    )
    .await??;
    if !output.status.success() {
        return Err(problem("ADB command failed"));
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn authorized_usb_device() -> Option<String> {
    if adb(&["-d", "get-state"]).await.ok().as_deref() != Some("device") {
        return None;
    }
    let serial = adb(&["-d", "get-serialno"]).await.ok()?;
    (!serial.is_empty() && !serial.chars().any(char::is_whitespace)).then_some(serial)
}

enum Start {
    Waiting,
    Failed(LinkTransport, &'static str, String),
    Connected(Link),
}

async fn connect(preference: Preference, cancel: &CancellationToken) -> Start {
    if preference != Preference::Aoa {
        if let Some(device) = authorized_usb_device().await {
            if cancel.is_cancelled() {
                return Start::Waiting;
            }
            return match Forward::start(device).await {
                Ok(forward) => Start::Connected(Link::Adb(forward)),
                Err(_) => Start::Failed(
                    LinkTransport::Adb,
                    "adb-forward",
                    "Could not create an ADB USB forward".into(),
                ),
            };
        }
        if preference == Preference::Adb {
            return Start::Waiting;
        }
    }
    match aoa::Session::start(cancel).await {
        Ok(Some(session)) => Start::Connected(Link::Aoa(session)),
        Ok(None) => Start::Waiting,
        Err(error) => Start::Failed(LinkTransport::Aoa, "aoa-link", error.to_string()),
    }
}

fn link_state(link: &Link) -> RuntimeState {
    let endpoint = link.endpoint();
    RuntimeState {
        mode: "starting".into(),
        transport: link.transport(),
        device_state: match link {
            Link::Adb(_) => "device",
            Link::Aoa(_) => "accessory",
        }
        .into(),
        forward_owned: matches!(link, Link::Adb(_)),
        local_port: endpoint.address().port(),
        proxy_url: endpoint.url(),
        ..RuntimeState::default()
    }
}

async fn monitor_link(
    link: &Link,
    preference: Preference,
    state_file: &Path,
    cancel: &CancellationToken,
    ready: watch::Sender<bool>,
    mut update: watch::Receiver<HostUpdateStatus>,
) -> Result<()> {
    let mut status = link_state(link);
    let mut next_probe = time::Instant::now();
    let mut next_adb = next_probe + RETRY;
    loop {
        let now = time::Instant::now();
        if cancel.is_cancelled() || matches!(link, Link::Aoa(session) if session.is_closed()) {
            break;
        }
        if now >= next_adb {
            match link {
                Link::Adb(forward) => {
                    if authorized_usb_device().await.as_ref() != Some(&forward.device) {
                        break;
                    }
                }
                Link::Aoa(_) if preference == Preference::Auto => {
                    if authorized_usb_device().await.is_some() {
                        break;
                    }
                }
                Link::Aoa(_) => {}
            }
            next_adb = now + RETRY;
        }
        let probed = now >= next_probe;
        if probed {
            status.connection =
                match verified_probe(link.endpoint(), DEFAULT_PROBE_TARGET, PROBE_TIMEOUT, cancel)
                    .await
                {
                    Ok(health) if !cancel.is_cancelled() => health,
                    Ok(_) | Err(pdalink_core::ProbeError::Cancelled) => break,
                    Err(error) => return Err(error.into()),
                };
            status.mode = if status.connection.ready() {
                PROXY_READY
            } else {
                "recovering-usb"
            }
            .into();
            status.last_error = status.connection.last_error.clone().unwrap_or_default();
            status.last_error_code = if status.connection.ready() {
                ""
            } else {
                "usb-https-probe"
            }
            .into();
            next_probe = time::Instant::now()
                + if status.connection.ready() {
                    READY_PROBE_INTERVAL
                } else {
                    RETRY
                };
        }
        let observed = matches!(link, Link::Aoa(_)).then(|| update.borrow_and_update().clone());
        if probed || status.update != observed {
            status.update = observed;
            state::publish_at(state_file, &mut status)?;
        }
        ready.send_if_modified(|previous| {
            let verified = status.connection.ready() && status.mode == PROXY_READY;
            std::mem::replace(previous, verified) != verified
        });
        tokio::select! {
            () = cancel.cancelled() => break,
            () = time::sleep(CHECK) => {},
            Ok(()) = update.changed() => {},
        }
    }
    Ok(())
}

fn update_enabled(paths: &Paths) -> Result<bool> {
    Ok(UserConfig::load(&paths.config_file())?.auto_update)
}

fn update_status(
    tx: &watch::Sender<HostUpdateStatus>,
    mut status: HostUpdateStatus,
    error: Option<String>,
) {
    if let Some(error) = error {
        status.state = "error".into();
        status.last_error = Some(error);
    }
    if *tx.borrow() != status {
        tx.send_replace(status);
    }
}

async fn monitor_update(
    session: &aoa::Session,
    paths: &Paths,
    store: Option<&Store>,
    cancel: &CancellationToken,
    mut ready: watch::Receiver<bool>,
    tx: &watch::Sender<HostUpdateStatus>,
) -> bool {
    let bundle = session.host_bundle();
    let offer = bundle.as_ref().map(|bundle| bundle.offer());
    let observed = host_update::observe(offer);
    if observed.state == "available" {
        eprintln!(
            "PdaLink host bundle update available: {}",
            observed.offered.as_deref().unwrap_or_default()
        );
    }
    let Some(store) = store else {
        update_status(tx, observed, None);
        return std::future::pending().await;
    };
    loop {
        let verified = *ready.borrow_and_update();
        let result = (|| -> Result<HostUpdateStatus> {
            if verified && store.confirm()? {
                eprintln!("PdaLink host bundle confirmed after verified CONNECT");
            }
            Ok(store.status(offer, update_enabled(paths)?)?)
        })();
        match result {
            Ok(mut status) => {
                let eligible = verified && status.state == "eligible";
                if let (true, Some(bundle)) = (eligible, session.host_bundle()) {
                    status.state = "downloading".into();
                    update_status(tx, status, None);
                    match store
                        .download_and_stage(bundle, || {
                            !cancel.is_cancelled()
                                && !session.is_closed()
                                && *ready.borrow()
                                && update_enabled(paths).unwrap_or(false)
                        })
                        .await
                    {
                        Ok(true) => {
                            if let Ok(status) = store.status(offer, true) {
                                update_status(tx, status, None);
                            }
                            return true;
                        }
                        Ok(false) => {}
                        Err(error) => eprintln!("PdaLink host bundle rejected: {error}"),
                    }
                    if let Ok(status) = store.status(offer, update_enabled(paths).unwrap_or(false))
                    {
                        update_status(tx, status, None);
                    }
                } else {
                    update_status(tx, status, None);
                }
            }
            Err(error) => update_status(tx, observed.clone(), Some(error.to_string())),
        }
        tokio::select! {
            () = time::sleep(RETRY) => {},
            Ok(()) = ready.changed() => {},
        }
    }
}

async fn monitor(
    link: &Link,
    preference: Preference,
    paths: &Paths,
    state_file: &Path,
    store: Option<&Store>,
    cancel: &CancellationToken,
) -> Result<bool> {
    let (ready_tx, ready) = watch::channel(false);
    let (tx, update) = watch::channel(host_update::observe(None));
    let link_monitor = monitor_link(link, preference, state_file, cancel, ready_tx, update);
    let Link::Aoa(session) = link else {
        return link_monitor.await.map(|()| false);
    };
    tokio::select! {
        biased;
        applied = monitor_update(session, paths, store, cancel, ready, &tx) => Ok(applied),
        result = link_monitor => {
            let current = tx.borrow();
            if current.state == "downloading" && session.is_closed() && !cancel.is_cancelled()
                && let (Some(store), Some(version)) = (store, current.offered.as_deref())
                && let Err(error) = store.record_failure(version, &io::Error::new(
                    io::ErrorKind::UnexpectedEof, "AOA session closed during host bundle download",
                ))
            {
                eprintln!("PdaLink host update could not record interrupted download: {error}");
            }
            result.map(|()| false)
        },
    }
}

fn owner(state_file: &Path) -> Result<File> {
    let lock = state::usb_lock_path(state_file);
    if let Some(directory) = lock.parent() {
        fs::create_dir_all(directory)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(lock)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.uid() != uzers::get_effective_uid()
    {
        return Err(problem("USB lock must be a private owner file"));
    }
    file.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another PdaLink USB supervisor is running",
        ),
        fs::TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

pub async fn run(
    paths: &Paths,
    preference: Preference,
    store: Option<&Store>,
    cancel: &CancellationToken,
) -> Result<bool> {
    let state_file = paths.state_file();
    let _owner = owner(&state_file)?;
    let state_file = state::usb_state_path(&state_file);
    let mut waiting = RuntimeState {
        mode: "waiting-usb".into(),
        update: store.and_then(|store| {
            store
                .status(None, update_enabled(paths).unwrap_or(false))
                .ok()
        }),
        ..RuntimeState::default()
    };
    waiting.save(&state_file)?;
    while !cancel.is_cancelled() {
        match connect(preference, cancel).await {
            Start::Waiting => state::publish_at(&state_file, &mut waiting)?,
            Start::Failed(transport, code, detail) => state::publish_at(
                &state_file,
                &mut RuntimeState {
                    mode: "recovering-usb".into(),
                    transport,
                    last_error_code: code.into(),
                    last_error: detail,
                    update: waiting.update.clone(),
                    ..RuntimeState::default()
                },
            )?,
            Start::Connected(link) => {
                let result = monitor(&link, preference, paths, &state_file, store, cancel).await;
                if matches!(result, Ok(true)) {
                    return Ok(true);
                }
                waiting.update = store.and_then(|store| {
                    store
                        .status(None, update_enabled(paths).unwrap_or(false))
                        .ok()
                });
                let unpublished = state::publish_at(&state_file, &mut waiting);
                link.close().await;
                result?;
                unpublished?;
            }
        }
        if sleep(RETRY, cancel).await {
            break;
        }
    }
    Ok(false)
}

pub async fn watch(
    paths: &Paths,
    preference: Preference,
    store: Option<&Store>,
    cancel: &CancellationToken,
    requested: impl Fn() -> Result<bool>,
) -> Result<bool> {
    while !cancel.is_cancelled() {
        if !requested()? {
            sleep(CHECK, cancel).await;
            continue;
        }
        let child = cancel.child_token();
        let disable = async {
            loop {
                if !requested().unwrap_or(false) || sleep(CHECK, &child).await {
                    child.cancel();
                    break;
                }
            }
        };
        let run = run(paths, preference, store, &child);
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result,
            () = disable => run.await,
        };
        if matches!(result, Ok(true)) {
            return Ok(true);
        }
        if let Err(error) = result
            && !error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
            eprintln!("USB supervision: {error}");
        }
        sleep(RETRY, cancel).await;
    }
    Ok(false)
}

async fn sleep(delay: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = time::sleep(delay) => false,
    }
}
