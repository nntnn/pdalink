use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub struct AppPaths {
    pub profile: PathBuf,
    pub auto: PathBuf,
    pub journal: PathBuf,
    pub wlan_journal: PathBuf,
    pub legacy: PathBuf,
    pub control: PathBuf,
    pub status: PathBuf,
    pub recovery: PathBuf,
    directory: PathBuf,
}

impl AppPaths {
    pub fn discover() -> io::Result<Self> {
        let local = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("LOCALAPPDATA is unavailable"))?;
        let directory = local.join("PdaLink-rust-test");
        fs::create_dir_all(&directory)?;
        Ok(Self {
            profile: directory.join("phone.dpapi"),
            auto: directory.join("auto-connect"),
            journal: directory.join("wininet-restore.json"),
            wlan_journal: directory.join("wlan-restore.json"),
            legacy: local
                .join("PdaLink")
                .join("runtime")
                .join("windows-wifi-direct-internet.json"),
            control: directory.join("control.json"),
            status: directory.join("status.json"),
            recovery: directory.join("restore-result.txt"),
            directory,
        })
    }

    pub fn lock(&self) -> io::Result<File> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join("tray.lock"))?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::WouldBlock, "PdaLink tray is already open")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        Ok(lock)
    }

    pub fn recover(&self) -> io::Result<()> {
        let proxy = crate::proxy::recover(&self.journal);
        let wlan = crate::wlan::recover(&self.wlan_journal);
        proxy.and(wlan)
    }
}

pub fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Invalid state path"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
pub struct Status {
    pub instance: String,
    pub pid: u32,
    pub phase: String,
    pub auto_connect: bool,
    pub registered: bool,
    pub active: bool,
    pub tun: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Control {
    pub instance: String,
    pub action: Action,
}

#[derive(Deserialize, Serialize)]
pub enum Action {
    AutoOff,
    Leave,
}

pub fn send(paths: &AppPaths, action: Action) -> io::Result<()> {
    match paths.lock() {
        Ok(_) => return Err(io::Error::other("PdaLink is not running")),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }
    let status: Status = serde_json::from_reader(File::open(&paths.status)?)?;
    let control = Control {
        instance: status.instance,
        action,
    };
    replace(&paths.control, &serde_json::to_vec(&control)?)
}

pub fn receive(paths: &AppPaths, instance: &str) -> Option<Action> {
    let file = File::open(&paths.control).ok()?;
    let control = serde_json::from_reader::<_, Control>(file).ok();
    let _ = fs::remove_file(&paths.control);
    control
        .filter(|control| control.instance == instance)
        .map(|control| control.action)
}

pub struct Watchdog {
    child: Child,
    _link: ChildStdin,
    instance: String,
}

impl Watchdog {
    pub fn start(instance: &str) -> io::Result<Self> {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let spawn = Instant::now();
        let mut child = Command::new(env::current_exe()?)
            .args(["--watchdog", instance])
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        crate::tunnel::timing("watchdog process spawn", spawn.elapsed());
        let ack = Instant::now();
        let link = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Recovery pipe is unavailable"))?;
        let mut reply = [0];
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Recovery acknowledgement is unavailable"))?
            .read_exact(&mut reply)?;
        crate::tunnel::timing("watchdog acknowledgement", ack.elapsed());
        if reply[0] != 1 {
            return Err(io::Error::other("Recovery process did not start"));
        }
        Ok(Self {
            child,
            _link: link,
            instance: instance.to_owned(),
        })
    }

    pub fn check(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_some() {
            *self = Self::start(&self.instance)?;
        }
        Ok(())
    }
}

pub fn watchdog(instance: &str) -> io::Result<()> {
    let paths = AppPaths::discover()?;
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    let _ = io::copy(&mut io::stdin(), &mut io::sink());

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut published = String::new();
    loop {
        let lock_deadline = Instant::now() + Duration::from_secs(3);
        let lock = loop {
            match paths.lock() {
                Ok(lock) => break lock,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // A new controller owns this instance while it holds the lock.
                    if Instant::now() >= lock_deadline {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error),
            }
        };
        let status = File::open(&paths.status)
            .ok()
            .and_then(|file| serde_json::from_reader::<_, Status>(file).ok());
        if status.is_some_and(|status| status.instance != instance) {
            return Ok(());
        }

        // Restore WinINET even if the WLAN adapter is temporarily unavailable.
        let proxy = crate::proxy::recover(&paths.journal);
        let wlan = crate::wlan::recover(&paths.wlan_journal);
        let retry = wlan
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
            && Instant::now() < deadline;
        let result = proxy.and(wlan);
        let detail = match result.as_ref() {
            Ok(()) => "Recovered".to_owned(),
            Err(error) if retry => format!("Recovery pending ({error})"),
            Err(error) => error.to_string(),
        };
        if detail != published {
            replace(&paths.recovery, detail.as_bytes())?;
            published = detail;
        }
        drop(lock);
        if !retry {
            return result;
        }
        // A re-enabled adapter may take a moment to appear to WLAN and IP Helper.
        thread::sleep(Duration::from_secs(1));
    }
}
