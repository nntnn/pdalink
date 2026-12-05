use std::{
    fs::{self, File, OpenOptions},
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

use pdalink_core::{
    DEFAULT_PROBE_TARGET, LinkTransport, Paths, ProxyEndpoint, RuntimeState, verified_probe,
};
use rustix::fs::OFlags;
use tokio::{process::Command, time};
use tokio_util::sync::CancellationToken;

use crate::{
    aoa,
    app::{Result, problem},
    state::{self, PROXY_READY},
};

const ADB_REMOTE_PORT: u16 = 8000;
const ADB_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(2);
const CHECK: Duration = Duration::from_millis(400);
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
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

async fn monitor(
    link: &Link,
    preference: Preference,
    state_file: &Path,
    cancel: &CancellationToken,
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
        if now >= next_probe {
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
            state::publish_at(state_file, &mut status)?;
            next_probe = time::Instant::now()
                + if status.connection.ready() {
                    PROBE_INTERVAL
                } else {
                    RETRY
                };
        }
        if sleep(CHECK, cancel).await {
            break;
        }
    }
    Ok(())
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

pub async fn run(paths: &Paths, preference: Preference, cancel: &CancellationToken) -> Result<()> {
    let state_file = paths.state_file();
    let _owner = owner(&state_file)?;
    let state_file = state::usb_state_path(&state_file);
    let mut waiting = RuntimeState {
        mode: "waiting-usb".into(),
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
                    ..RuntimeState::default()
                },
            )?,
            Start::Connected(link) => {
                let result = monitor(&link, preference, &state_file, cancel).await;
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
    Ok(())
}

pub async fn watch(
    paths: &Paths,
    cancel: &CancellationToken,
    requested: impl Fn() -> Result<bool>,
) -> Result<()> {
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
        let run = run(paths, Preference::Auto, &child);
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result,
            () = disable => run.await,
        };
        if let Err(error) = result
            && !error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
            eprintln!("USB supervision: {error}");
        }
        sleep(RETRY, cancel).await;
    }
    Ok(())
}

async fn sleep(delay: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = time::sleep(delay) => false,
    }
}
