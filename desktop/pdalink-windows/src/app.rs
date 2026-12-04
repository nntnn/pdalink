use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pdalink_core::{
    CheckState, ConnectionProfile, ConnectionState, DEFAULT_PROBE_TARGET, RetryPolicy,
    parse_connection_uri, verified_probe,
};
use tokio_util::sync::CancellationToken;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::Win32::Foundation::WAIT_FAILED;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, MsgWaitForMultipleObjects, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::PCWSTR;
use zeroize::Zeroizing;

use crate::proxy::{self, ProxyLease};
use crate::wlan::WlanSession;

type AppResult<T> = Result<T, Box<dyn Error>>;

pub fn run() -> AppResult<()> {
    let paths = AppPaths::discover()?;
    let _lock = paths.lock()?;
    let mut controller = Controller::new(paths);
    let tray = Tray::new()?;
    let mut shown = String::new();
    let mut quitting = false;
    loop {
        let was_quitting = quitting;
        let mut message = MSG::default();
        // The tray and menu windows are serviced on the thread that created them.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                quitting = true;
            } else {
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == tray.quit.id() {
                quitting = true;
            } else if !quitting {
                controller.action(&tray, &event);
            }
        }
        if quitting && !was_quitting && controller.job.is_some() {
            controller.stop();
        }
        controller.tick();
        if quitting && controller.job.is_none() {
            if let Some(error) = controller.stop_error.take() {
                return Err(io::Error::other(error).into());
            }
            return Ok(());
        }
        if shown != controller.status {
            tray.status(&controller.status)?;
            shown.clone_from(&controller.status);
        }
        tray.connect.set_enabled(controller.job.is_none());
        tray.import.set_enabled(controller.job.is_none());
        tray.auto_connect.set_checked(controller.auto_connect);
        // Wake for Windows messages or to check the background job's channel.
        if unsafe { MsgWaitForMultipleObjects(None, false, 100, QS_ALLINPUT) } == WAIT_FAILED {
            return Err(io::Error::last_os_error().into());
        }
    }
}

pub fn show_error(message: &str) {
    let wide: Vec<_> = message.encode_utf16().chain([0]).collect();
    // Both strings are NUL-terminated and valid throughout this call.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide.as_ptr()),
            windows::core::w!("PdaLink"),
            MB_OK | MB_ICONERROR,
        );
    }
}

struct Tray {
    icon: TrayIcon,
    status_line: MenuItem,
    import: MenuItem,
    connect: MenuItem,
    disconnect: MenuItem,
    auto_connect: CheckMenuItem,
    quit: MenuItem,
}

impl Tray {
    fn new() -> AppResult<Self> {
        let menu = Menu::new();
        let status_line = MenuItem::new("Disconnected", false, None);
        let import = MenuItem::new("Import connection from clipboard", true, None);
        let connect = MenuItem::new("Connect", true, None);
        let disconnect = MenuItem::new("Disconnect", true, None);
        let auto_connect = CheckMenuItem::new("Auto-connect", true, false, None);
        let wintun = MenuItem::new("Wintun mode (Phase B)", false, None);
        let quit = MenuItem::new("Quit", true, None);
        menu.append_items(&[
            &status_line,
            &PredefinedMenuItem::separator(),
            &import,
            &connect,
            &disconnect,
            &auto_connect,
            &wintun,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("PdaLink · Disconnected")
            .with_icon(tray_icon()?)
            .with_menu_on_left_click(true)
            .build()?;
        Ok(Self {
            icon,
            status_line,
            import,
            connect,
            disconnect,
            auto_connect,
            quit,
        })
    }

    fn status(&self, status: &str) -> AppResult<()> {
        self.status_line.set_text(status);
        let tooltip: String = format!("PdaLink · {status}")
            .chars()
            .scan(0, |units, character| {
                *units += character.len_utf16();
                (*units <= 127).then_some(character)
            })
            .collect();
        self.icon.set_tooltip(Some(tooltip))?;
        Ok(())
    }
}

fn tray_icon() -> Result<Icon, tray_icon::BadIcon> {
    let mut pixels = Vec::with_capacity(16 * 16 * 4);
    for y in 0_i32..16 {
        for x in 0_i32..16 {
            let radius = (2 * x - 15).pow(2) + (2 * y - 15).pow(2);
            let center = (2 * x - 15).abs();
            let rgba = if radius > 220 {
                [0, 0, 0, 0]
            } else if (y == 5 && center <= 9) || (y == 8 && center <= 5) || (y == 11 && center <= 1)
            {
                [255, 255, 255, 255]
            } else {
                [26, 103, 192, 255]
            };
            pixels.extend(rgba);
        }
    }
    Icon::from_rgba(pixels, 16, 16)
}

struct AppPaths {
    directory: PathBuf,
    journal: PathBuf,
    legacy: PathBuf,
}

impl AppPaths {
    fn discover() -> io::Result<Self> {
        let local = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("LOCALAPPDATA is unavailable"))?;
        let root = local.join("PdaLink");
        let directory = root.join("rust");
        fs::create_dir_all(&directory)?;
        Ok(Self {
            journal: directory.join("wininet-restore.json"),
            legacy: root
                .join("runtime")
                .join("windows-wifi-direct-internet.json"),
            directory,
        })
    }

    fn lock(&self) -> AppResult<File> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join("tray.lock"))?;
        lock.try_lock().map_err(|_| {
            io::Error::other("PdaLink tray is already open or its lock is unavailable")
        })?;
        Ok(lock)
    }
}

struct Controller {
    paths: AppPaths,
    profile: Option<Arc<ConnectionProfile>>,
    job: Option<Job>,
    auto_connect: bool,
    desired: bool,
    failures: u32,
    next_attempt: Option<Instant>,
    status: String,
    stop_error: Option<String>,
}

impl Controller {
    fn new(paths: AppPaths) -> Self {
        let status = if paths.journal.exists() {
            "Previous WinINET session needs recovery"
        } else {
            "Disconnected"
        };
        Self {
            paths,
            profile: None,
            job: None,
            auto_connect: false,
            desired: false,
            failures: 0,
            next_attempt: None,
            status: status.to_owned(),
            stop_error: None,
        }
    }

    fn action(&mut self, tray: &Tray, event: &MenuEvent) {
        if event.id == tray.connect.id() {
            if self.profile.is_none() && !self.import_profile() {
                return;
            }
            self.request_connect();
        } else if event.id == tray.import.id() {
            if self.import_profile() && self.auto_connect {
                self.request_connect();
            }
        } else if event.id == tray.disconnect.id() {
            self.stop();
        } else if event.id == tray.auto_connect.id() {
            self.auto_connect = !self.auto_connect;
            if self.auto_connect && self.profile.is_some() {
                self.request_connect();
            } else if self.job.is_none() {
                self.next_attempt = None;
                self.desired = false;
            }
        }
    }

    fn import_profile(&mut self) -> bool {
        let result = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text());
        let Ok(text) = result else {
            self.status = "Copy the connection URI to the clipboard first".to_owned();
            return false;
        };
        let text = Zeroizing::new(text);
        match parse_connection_uri(&text) {
            Ok(profile) => {
                self.profile = Some(Arc::new(profile));
                self.status = "Connection imported".to_owned();
                true
            }
            Err(error) => {
                self.status = error.to_string();
                false
            }
        }
    }

    fn request_connect(&mut self) {
        self.desired = true;
        self.failures = 0;
        self.next_attempt = Some(Instant::now());
        self.stop_error = None;
    }

    fn stop(&mut self) {
        self.desired = false;
        self.next_attempt = None;
        if let Some(job) = &self.job {
            self.status = "Disconnecting".to_owned();
            job.cancel.cancel();
        } else {
            let result = proxy::recover(&self.paths.journal);
            self.finish_stop(result.err().map(|error| error.to_string()));
        }
    }

    fn finish_stop(&mut self, error: Option<String>) {
        if let Some(error) = &error {
            self.status.clone_from(error);
        } else {
            self.status = "Disconnected".to_owned();
        }
        self.stop_error = error;
    }

    fn tick(&mut self) {
        if let Some(job) = &self.job {
            for status in job.status.try_iter() {
                if !job.cancel.is_cancelled() {
                    self.status = status;
                }
            }
            if job.thread.is_finished() {
                let job = self.job.take().expect("the current job is present");
                let outcome = job.thread.join().unwrap_or_else(|_| {
                    Err(SessionError::permanent(
                        "Connection task ended unexpectedly",
                    ))
                });
                self.finish_job(outcome);
            }
        }
        if self.job.is_none()
            && self.desired
            && self
                .next_attempt
                .is_some_and(|start| start <= Instant::now())
        {
            self.next_attempt = None;
            if let Some(profile) = &self.profile {
                match Job::start(profile.clone(), &self.paths) {
                    Ok(job) => {
                        self.status = "Joining Wi-Fi".to_owned();
                        self.job = Some(job);
                    }
                    Err(error) => self.finish_job(Err(SessionError::permanent(error))),
                }
            }
        }
    }

    fn finish_job(&mut self, outcome: Result<(), SessionError>) {
        if !self.desired {
            self.finish_stop(outcome.err().map(|error| error.message));
            return;
        }
        let error = match outcome {
            Ok(()) => SessionError::retryable("Connection ended"),
            Err(error) => error,
        };
        self.status = error.message;
        self.failures = self.failures.saturating_add(1);
        if self.auto_connect
            && error.retry
            && let Some(delay) = RetryPolicy::AutoConnect.next_delay(self.failures)
        {
            self.next_attempt = Some(Instant::now() + delay);
        } else {
            self.desired = false;
            self.next_attempt = None;
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.cancel();
            let _ = job.thread.join();
        }
    }
}

struct Job {
    cancel: CancellationToken,
    thread: JoinHandle<Result<(), SessionError>>,
    status: mpsc::Receiver<String>,
}

impl Job {
    fn start(profile: Arc<ConnectionProfile>, paths: &AppPaths) -> io::Result<Self> {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let journal = paths.journal.clone();
        let legacy = paths.legacy.clone();
        let (publisher, status) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("pdalink-connection".to_owned())
            .spawn(move || {
                if legacy.try_exists().map_err(SessionError::permanent)? {
                    return Err(SessionError::permanent(
                        "Stop the legacy PdaLink Windows proxy first",
                    ));
                }
                proxy::recover(&journal).map_err(SessionError::permanent)?;
                if child.is_cancelled() {
                    return Ok(());
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(SessionError::permanent)?;
                let mut wlan = WlanSession::start(&profile).map_err(SessionError::permanent)?;
                let session =
                    runtime.block_on(run_session(&profile, &wlan, journal, &child, publisher));
                with_cleanup(session, wlan.stop())
            })?;
        Ok(Self {
            cancel,
            thread,
            status,
        })
    }
}

struct SessionError {
    message: String,
    retry: bool,
}

impl SessionError {
    fn permanent(error: impl ToString) -> Self {
        Self {
            message: error.to_string(),
            retry: false,
        }
    }

    fn retryable(error: impl ToString) -> Self {
        Self {
            message: error.to_string(),
            retry: true,
        }
    }
}

async fn run_session(
    profile: &ConnectionProfile,
    wlan: &WlanSession,
    journal: PathBuf,
    cancel: &CancellationToken,
    publisher: mpsc::Sender<String>,
) -> Result<(), SessionError> {
    let address = *profile.proxy.address().ip();
    let start = Instant::now();
    let mut associated = false;
    loop {
        if wlan.associated().map_err(SessionError::permanent)? {
            if !associated {
                associated = true;
                let _ = publisher.send("Wi-Fi associated · waiting for route".to_owned());
            }
            if wlan.has_direct_route(address).unwrap_or(false) {
                break;
            }
        }
        if start.elapsed() >= Duration::from_secs(25) {
            return Err(SessionError::retryable(
                "Wi-Fi or the direct proxy route did not become ready",
            ));
        }
        if !pause(Duration::from_millis(350), cancel).await {
            return Ok(());
        }
    }

    let _ = publisher.send("Wi-Fi ready · checking PAC and HTTPS".to_owned());
    let Some(state) = verify(profile, cancel).await? else {
        return Ok(());
    };
    let _ = publisher.send(health_status(&state));
    if !state.ready() {
        return Err(SessionError::retryable(health_status(&state)));
    }
    if cancel.is_cancelled() {
        return Ok(());
    }
    assert_direct_route(wlan, address)?;
    let mut lease =
        ProxyLease::install(&journal, profile.proxy).map_err(SessionError::permanent)?;
    let result = monitor(profile, wlan, &lease, cancel, &publisher).await;
    with_cleanup(result, lease.restore())
}

async fn monitor(
    profile: &ConnectionProfile,
    wlan: &WlanSession,
    lease: &ProxyLease,
    cancel: &CancellationToken,
    publisher: &mpsc::Sender<String>,
) -> Result<(), SessionError> {
    while pause(Duration::from_secs(8), cancel).await {
        assert_direct_route(wlan, *profile.proxy.address().ip())?;
        lease.verify().map_err(SessionError::permanent)?;
        let Some(state) = verify(profile, cancel).await? else {
            break;
        };
        let status = health_status(&state);
        if state.proxy != CheckState::Ready {
            return Err(SessionError::retryable(status));
        }
        let _ = publisher.send(status);
    }
    Ok(())
}

fn with_cleanup(
    session: Result<(), SessionError>,
    cleanup: io::Result<()>,
) -> Result<(), SessionError> {
    match (session, cleanup) {
        (result, Ok(())) => result,
        (Ok(()), Err(error)) => Err(SessionError::permanent(error)),
        (Err(session), Err(cleanup)) => Err(SessionError::permanent(format!(
            "{}. Cleanup failed ({cleanup})",
            session.message,
        ))),
    }
}

fn assert_direct_route(
    wlan: &WlanSession,
    address: std::net::Ipv4Addr,
) -> Result<(), SessionError> {
    if wlan.associated().map_err(SessionError::permanent)?
        && wlan.has_direct_route(address).unwrap_or(false)
    {
        Ok(())
    } else {
        Err(SessionError::retryable(
            "Wi-Fi or the direct PdaLink proxy route was lost",
        ))
    }
}

async fn verify(
    profile: &ConnectionProfile,
    cancel: &CancellationToken,
) -> Result<Option<ConnectionState>, SessionError> {
    let state = verified_probe(
        profile.proxy,
        DEFAULT_PROBE_TARGET,
        Duration::from_secs(8),
        cancel,
    )
    .await;
    if cancel.is_cancelled() {
        Ok(None)
    } else {
        state.map(Some).map_err(SessionError::permanent)
    }
}

async fn pause(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(duration) => true,
    }
}

fn health_status(state: &ConnectionState) -> String {
    fn word(check: CheckState) -> &'static str {
        match check {
            CheckState::Pending => "pending",
            CheckState::Ready => "ready",
            CheckState::Failed => "failed",
        }
    }
    format!(
        "Wi-Fi {} · proxy {} · HTTPS {} · upstream {}",
        word(state.link),
        word(state.proxy),
        word(state.https),
        word(state.upstream),
    )
}
