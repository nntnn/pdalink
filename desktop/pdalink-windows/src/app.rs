use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pdalink_core::{
    CheckState, ConnectionProfile, ConnectionState, DEFAULT_PROBE_TARGET, RetryPolicy,
    verified_probe,
};
use tokio_util::sync::CancellationToken;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::Win32::Foundation::{HWND, WAIT_FAILED};
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::UI::Shell::{
    NIF_GUID, NIF_INFO, NIIF_INFO, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, MsgWaitForMultipleObjects, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::{GUID, PCWSTR};

use crate::profile;
use crate::proxy::{self, ProxyLease};
use crate::runtime::{self, Action, AppPaths, Status, Watchdog};
use crate::tunnel::{AdapterCache, Tunnel, timed, timing};
use crate::wlan::WlanSession;

type AppResult<T> = Result<T, Box<dyn Error>>;
const STOP_LIMIT: Duration = Duration::from_secs(5);

pub fn run(args: &[OsString]) -> AppResult<()> {
    let started = Instant::now();
    let paths = AppPaths::discover()?;
    if args.first().is_some_and(|arg| arg == "run") {
        timing("process entry and app paths", started.elapsed());
    }
    match args {
        [] => run_tray(paths),
        [command, instance] if command == "--watchdog" => {
            let instance = instance.to_str().ok_or_else(|| io::Error::other("Invalid recovery instance"))?;
            Ok(runtime::watchdog(instance)?)
        }
        [command] if command == "import-stdin" => {
            let _lock = paths.lock()?;
            Ok(profile::save(&paths.profile, &profile::from_stdin()?)?)
        }
        [command, path] if command == "import-qr" => {
            let _lock = paths.lock()?;
            Ok(profile::save(&paths.profile, &profile::from_qr_file(Path::new(path))?)?)
        }
        [command, options @ ..] if command == "run" => run_headless(paths, options),
        [command] if command == "auto-off" => Ok(runtime::send(&paths, Action::AutoOff)?),
        [command] if command == "leave" => Ok(runtime::send(&paths, Action::Leave)?),
        [command] if command == "recover" => {
            let _lock = paths.lock()?;
            Ok(paths.recover()?)
        }
        [command] if command == "status" => {
            if let Ok(_lock) = paths.lock() {
                println!(r#"{{"phase":"Not running","active":false}}"#);
            } else {
                println!("{}", std::fs::read_to_string(&paths.status)?);
            }
            Ok(())
        }
        [command] if command == "check-wininet" => {
            let code = proxy::check_https(&paths.journal)?;
            println!("WinINET HTTPS status {code} via PAC proxy");
            Ok(())
        }
        _ => Err(io::Error::other(
            "Use import-stdin, import-qr FILE, run [--auto] [--tun] [--for-seconds N], auto-off, leave, status, check-wininet or recover",
        ).into()),
    }
}

fn run_headless(paths: AppPaths, mut options: &[OsString]) -> AppResult<()> {
    let mut auto = None;
    let mut tun = false;
    let mut duration = None;
    while let [flag, rest @ ..] = options {
        options = rest;
        if flag == "--auto" {
            auto = Some(true);
        } else if flag == "--tun" {
            tun = true;
        } else if flag == "--for-seconds" {
            let [value, rest @ ..] = rest else {
                return Err(io::Error::other("--for-seconds requires a positive integer").into());
            };
            let value: u32 = value.to_str().unwrap_or_default().parse()?;
            if value == 0 {
                return Err(io::Error::other("--for-seconds requires a positive integer").into());
            }
            duration = Some(Duration::from_secs(value.into()));
            options = rest;
        } else {
            return Err(io::Error::other("Unknown run option").into());
        }
    }
    let _lock = timed("controller lock", || paths.lock())?;
    let controller = Controller::new(paths, auto, tun)?;
    if controller.profile.is_none() {
        return Err(io::Error::other("Import a connection before starting PdaLink").into());
    }
    let mut watch = timed("watchdog handshake", || {
        Watchdog::start(&controller.instance)
    })?;
    // Controller destruction can still close the native adapter. The
    // watchdog must keep its pipe until the controller releases ownership.
    let mut controller = controller;
    controller.watched = true;
    controller.request_connect();
    let deadline = duration.map(|duration| Instant::now() + duration);
    loop {
        if let Err(error) = watch.check().and_then(|()| controller.tick()) {
            // Report the triggering failure before active-job ownership is
            // handed to the watchdog during controller destruction.
            eprintln!("PdaLink controller stopped: {error}");
            return Err(error.into());
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) && controller.desired {
            controller.stop();
        }
        if !controller.desired && controller.job.is_none() {
            controller.publish_status()?;
            return controller.stop_result();
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn run_tray(paths: AppPaths) -> AppResult<()> {
    let _lock = paths.lock()?;
    let controller = Controller::new(paths, None, false)?;
    let mut watch = timed("watchdog handshake", || {
        Watchdog::start(&controller.instance)
    })?;
    // Controller destruction can still close the native adapter. The
    // watchdog must keep its pipe until the controller releases ownership.
    let mut controller = controller;
    controller.watched = true;
    let tray = Tray::new()?;
    let mut shown = String::new();
    let mut was_live = false;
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
        if quitting && !was_quitting {
            controller.stop();
        }
        if let Err(error) = watch.check().and_then(|()| controller.tick()) {
            // Report the triggering failure before active-job ownership is
            // handed to the watchdog during controller destruction.
            eprintln!("PdaLink controller stopped: {error}");
            return Err(error.into());
        }
        if quitting && controller.job.is_none() {
            return controller.stop_result();
        }
        if shown != controller.status {
            tray.status(&controller.status)?;
            shown.clone_from(&controller.status);
        }
        if controller.live != was_live {
            tray.notify(if controller.live {
                if controller.tun {
                    "Wintun connected"
                } else {
                    "Wi-Fi Direct proxy connected"
                }
            } else {
                "Wi-Fi Direct proxy disconnected"
            });
            was_live = controller.live;
        }
        let idle = controller.job.is_none();
        tray.connect.set_enabled(idle);
        tray.clipboard.set_enabled(idle);
        tray.qr_file.set_enabled(idle);
        tray.wintun.set_enabled(idle && !controller.desired);
        tray.wintun.set_checked(controller.tun);
        tray.auto_connect.set_checked(controller.auto_connect);
        if unsafe { MsgWaitForMultipleObjects(None, false, 100, QS_ALLINPUT) } == WAIT_FAILED {
            return Err(io::Error::last_os_error().into());
        }
    }
}

pub fn show_error(message: &str) {
    let wide: Vec<_> = message.encode_utf16().chain([0]).collect();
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
    guid: GUID,
    status_line: MenuItem,
    clipboard: MenuItem,
    qr_file: MenuItem,
    connect: MenuItem,
    disconnect: MenuItem,
    auto_connect: CheckMenuItem,
    wintun: CheckMenuItem,
    quit: MenuItem,
}

impl Tray {
    fn new() -> AppResult<Self> {
        let menu = Menu::new();
        let status_line = MenuItem::new("Disconnected", false, None);
        let clipboard = MenuItem::new("Import connection from clipboard", true, None);
        let qr_file = MenuItem::new("Import connection from QR image", true, None);
        let connect = MenuItem::new("Connect", true, None);
        let disconnect = MenuItem::new("Disconnect", true, None);
        let auto_connect = CheckMenuItem::new("Auto-connect", true, false, None);
        let wintun = CheckMenuItem::new("Use Wintun (IPv4)", true, false, None);
        let quit = MenuItem::new("Quit", true, None);
        menu.append_items(&[
            &status_line,
            &PredefinedMenuItem::separator(),
            &clipboard,
            &qr_file,
            &connect,
            &disconnect,
            &auto_connect,
            &wintun,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let guid = GUID::from_u128(0x344ecea8_439a_4620_86fb_a8955335d738);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("PdaLink · Disconnected")
            .with_icon(tray_icon()?)
            .with_menu_on_left_click(true)
            .with_guid(guid.to_u128())
            .build()?;
        Ok(Self {
            icon,
            guid,
            status_line,
            clipboard,
            qr_file,
            connect,
            disconnect,
            auto_connect,
            wintun,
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

    fn hwnd(&self) -> HWND {
        HWND(self.icon.window_handle())
    }

    fn notify(&self, message: &str) {
        let mut notification = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd(),
            uFlags: NIF_GUID | NIF_INFO,
            guidItem: self.guid,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        for (target, source) in notification.szInfo.iter_mut().zip(message.encode_utf16()) {
            *target = source;
        }
        for (target, source) in notification
            .szInfoTitle
            .iter_mut()
            .zip("PdaLink".encode_utf16())
        {
            *target = source;
        }
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &notification) };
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

struct Controller {
    paths: AppPaths,
    instance: String,
    profile: Option<Arc<ConnectionProfile>>,
    job: Option<Job>,
    adapters: Arc<AdapterCache>,
    auto_connect: bool,
    desired: bool,
    tun: bool,
    failures: u32,
    next_attempt: Option<Instant>,
    status: String,
    published: Vec<u8>,
    live: bool,
    stop_error: Option<String>,
    stop_deadline: Option<Instant>,
    watched: bool,
}

impl Controller {
    fn new(paths: AppPaths, auto: Option<bool>, tun: bool) -> io::Result<Self> {
        let recovery = timed("controller startup recovery", || {
            proxy::recover(&paths.journal)?;
            Ok::<_, io::Error>(crate::wlan::recover(&paths.wlan_journal))
        })?;
        let auto_connect = auto.unwrap_or(paths.auto.try_exists()?);
        let profile = timed("load registration", || profile::load(&paths.profile))?.map(Arc::new);
        let instance = format!(
            "{:032x}",
            unsafe { CoCreateGuid() }
                .map_err(io::Error::other)?
                .to_u128()
        );
        let mut controller = Self {
            paths,
            instance,
            profile,
            job: None,
            adapters: Arc::new(AdapterCache::default()),
            auto_connect,
            desired: false,
            tun,
            failures: 0,
            next_attempt: None,
            status: recovery.err().map_or_else(
                || "Disconnected".to_owned(),
                |error| format!("WLAN recovery pending ({error})"),
            ),
            published: Vec::new(),
            live: false,
            stop_error: None,
            stop_deadline: None,
            watched: false,
        };
        if auto_connect && controller.profile.is_some() {
            controller.request_connect();
        }
        timed("initial status", || controller.publish_status())?;
        Ok(controller)
    }

    fn action(&mut self, tray: &Tray, event: &MenuEvent) {
        let result = if event.id == tray.connect.id() {
            if self.profile.is_none() {
                self.register(profile::from_clipboard())
            } else {
                Ok(())
            }
            .map(|()| self.request_connect())
        } else if event.id == tray.clipboard.id() {
            self.register(profile::from_clipboard())
        } else if event.id == tray.qr_file.id() {
            profile::choose_qr_file(tray.hwnd()).and_then(|file| {
                if let Some(file) = file {
                    self.register(profile::from_qr_file(&file))
                } else {
                    Ok(())
                }
            })
        } else if event.id == tray.disconnect.id() {
            self.set_auto(false)
        } else if event.id == tray.auto_connect.id() {
            self.set_auto(!self.auto_connect)
        } else if event.id == tray.wintun.id() {
            self.tun = !self.tun;
            if !self.tun {
                self.adapters.clear()
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if let Err(error) = result {
            self.status = error.to_string();
            tray.notify("PdaLink action failed. See the tray status.");
        }
    }

    fn register(&mut self, profile: io::Result<ConnectionProfile>) -> io::Result<()> {
        let profile = profile?;
        profile::save(&self.paths.profile, &profile)?;
        self.profile = Some(Arc::new(profile));
        self.status = "Phone registered".to_owned();
        if self.auto_connect {
            self.request_connect();
        }
        Ok(())
    }

    fn set_auto(&mut self, enable: bool) -> io::Result<()> {
        self.auto_connect = enable;
        if enable {
            runtime::replace(&self.paths.auto, b"enabled\n")?;
            if self.profile.is_some() && self.job.is_none() {
                self.request_connect();
            }
        } else {
            self.stop();
            match std::fs::remove_file(&self.paths.auto) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn request_connect(&mut self) {
        self.desired = true;
        self.failures = 0;
        self.next_attempt = Some(Instant::now());
        self.stop_error = None;
        self.stop_deadline = None;
    }

    fn stop(&mut self) {
        self.desired = false;
        self.next_attempt = None;
        if let Some(job) = &self.job {
            self.status = "Disconnecting".to_owned();
            if self.stop_deadline.is_none() {
                timing("stop accepted", Duration::ZERO);
                self.stop_deadline = Some(Instant::now() + STOP_LIMIT);
                job.cancel.cancel();
            }
        } else {
            self.stop_deadline = Some(Instant::now() + STOP_LIMIT);
            self.finish_stop(None);
        }
    }

    fn finish_stop(&mut self, error: Option<String>) {
        self.live = false;
        self.status = error.clone().unwrap_or_else(|| "Disconnected".to_owned());
        self.stop_error = error;
    }

    fn stop_result(&self) -> AppResult<()> {
        if let Some(error) = &self.stop_error {
            Err(io::Error::other(error.clone()).into())
        } else {
            Ok(())
        }
    }

    fn publish_status(&mut self) -> io::Result<()> {
        let status = serde_json::to_vec(&Status {
            instance: self.instance.clone(),
            pid: std::process::id(),
            phase: self.status.clone(),
            auto_connect: self.auto_connect,
            registered: self.profile.is_some(),
            active: self.live,
            tun: self.tun,
        })?;
        if status != self.published {
            match runtime::replace(&self.paths.status, &status) {
                Ok(()) => self.published = status,
                Err(error) if self.watched && matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                    // Status readers can temporarily block an atomic Windows
                    // rename. Retry the optional snapshot on the next tick.
                    timing("status snapshot temporarily locked", Duration::ZERO);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> io::Result<()> {
        if let Some(action) = runtime::receive(&self.paths, &self.instance) {
            self.set_auto(false)?;
            if matches!(action, Action::Leave) {
                self.status = "Disconnecting".to_owned();
                if self.job.is_none() {
                    self.status = "Disconnected".to_owned();
                }
            }
        }
        if self
            .stop_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            && self
                .job
                .as_ref()
                .is_some_and(|job| !job.thread.is_finished())
        {
            // A stuck native call cannot be interrupted safely in this process.
            // Exit without dropping the controller so the watchdog can acquire
            // the released lock and restore the recorded ownership journal.
            timing("stop handed to watchdog", STOP_LIMIT);
            std::process::exit(1);
        }
        if let Some(job) = &self.job {
            for update in job.status.try_iter() {
                if !job.cancel.is_cancelled() {
                    if update.ready {
                        self.failures = 0;
                        self.live = true;
                    }
                    self.status = update.message;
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
                if !self.tun {
                    self.adapters.clear()?;
                }
            }
        }
        if self.job.is_none()
            && !self.desired
            && self.stop_deadline.is_some()
            && (self.paths.wlan_journal.try_exists()? || self.paths.journal.try_exists()?)
        {
            // During retry backoff an earlier attempt may still have left
            // journals. Release the lock so the watchdog can retry.
            return Err(io::Error::other("Recovery pending in the PdaLink watchdog"));
        }
        if self.job.is_none()
            && self.desired
            && self
                .next_attempt
                .is_some_and(|start| start <= Instant::now())
        {
            self.next_attempt = None;
            if let Some(profile) = &self.profile {
                match Job::start(
                    profile.clone(),
                    &self.paths,
                    self.tun,
                    Arc::clone(&self.adapters),
                ) {
                    Ok(job) => {
                        self.status = "Joining Wi-Fi".to_owned();
                        self.job = Some(job);
                    }
                    Err(error) => self.finish_job(Err(SessionError::permanent(error))),
                }
            }
        }
        self.publish_status()
    }

    fn finish_job(&mut self, outcome: Result<(), SessionError>) {
        self.live = false;
        if !self.desired {
            self.finish_stop(outcome.err().map(|error| error.message));
            return;
        }
        let error = match outcome {
            Ok(()) => SessionError::retryable("Connection ended"),
            Err(error) => error,
        };
        self.failures = self.failures.saturating_add(1);
        if self.auto_connect
            && error.retry
            && let Some(delay) = RetryPolicy::AutoConnect.next_delay(self.failures)
        {
            self.status = format!("{} · retry in {} s", error.message, delay.as_secs());
            self.next_attempt = Some(Instant::now() + delay);
        } else {
            self.desired = false;
            self.next_attempt = None;
            self.stop_error = Some(error.message.clone());
            self.status = error.message;
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.cancel();
            if job.thread.is_finished() {
                let _ = job.thread.join();
            } else if self.watched {
                std::process::exit(1);
            }
        }
        // Keep final removal of the process-local adapter within the stop
        // deadline as well. The creator handle can block in Windows PnP.
        if self.watched {
            let adapters = Arc::clone(&self.adapters);
            let (done, completion) = mpsc::channel();
            let started = Instant::now();
            let deadline = self.stop_deadline.unwrap_or(started + STOP_LIMIT);
            let worker = thread::Builder::new()
                .name("pdalink-wintun-close".into())
                .spawn(move || {
                    let _ = done.send(adapters.clear());
                });
            if worker.is_err()
                || !matches!(
                    completion.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Ok(Ok(()))
                )
            {
                timing("adapter close handed to watchdog", started.elapsed());
                std::process::exit(1);
            }
            timing("owned adapter closed", started.elapsed());
        }
    }
}

struct SessionUpdate {
    message: String,
    ready: bool,
}

fn update(publisher: &mpsc::Sender<SessionUpdate>, message: impl Into<String>, ready: bool) {
    let _ = publisher.send(SessionUpdate {
        message: message.into(),
        ready,
    });
}

struct Job {
    cancel: CancellationToken,
    thread: JoinHandle<Result<(), SessionError>>,
    status: mpsc::Receiver<SessionUpdate>,
}

impl Job {
    fn start(
        profile: Arc<ConnectionProfile>,
        paths: &AppPaths,
        tun: bool,
        adapters: Arc<AdapterCache>,
    ) -> io::Result<Self> {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let journal = paths.journal.clone();
        let wlan_journal = paths.wlan_journal.clone();
        let legacy = paths.legacy.clone();
        let (publisher, status) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("pdalink-connection".to_owned())
            .spawn(move || {
                timing("connection worker started", Duration::ZERO);
                if legacy.try_exists().map_err(SessionError::permanent)? {
                    return Err(SessionError::permanent(
                        "Stop the legacy PdaLink Windows proxy first",
                    ));
                }
                timed("worker proxy recovery", || proxy::recover(&journal))
                    .map_err(SessionError::permanent)?;
                timed("worker WLAN recovery", || {
                    crate::wlan::recover(&wlan_journal)
                })
                .map_err(|error| {
                    SessionError::retryable(format!("WLAN recovery pending ({error})"))
                })?;
                if child.is_cancelled() {
                    return Ok(());
                }
                if tun {
                    adapters.prepare().map_err(SessionError::permanent)?;
                }
                let runtime_started = Instant::now();
                let mut runtime = if tun {
                    // The tunnel's TCP streams use block_in_place when calling or
                    // dropping a stream. They require a multi-threaded runtime.
                    let mut runtime = tokio::runtime::Builder::new_multi_thread();
                    runtime.worker_threads(2);
                    runtime
                } else {
                    tokio::runtime::Builder::new_current_thread()
                };
                let runtime = runtime
                    .enable_all()
                    .build()
                    .map_err(SessionError::permanent)?;
                timing("connection runtime ready", runtime_started.elapsed());
                let wlan_started = Instant::now();
                let mut wlan = WlanSession::start(&profile, &wlan_journal, tun)
                    .map_err(SessionError::retryable)?;
                if tun {
                    timing("WLAN request", wlan_started.elapsed());
                }
                let session = runtime.block_on(run_session(
                    &profile,
                    &mut wlan,
                    journal,
                    tun.then_some(adapters.as_ref()),
                    &child,
                    publisher,
                ));
                let cleaned = timed("WLAN stop", || wlan.stop());
                timed("connection runtime shutdown", || {
                    runtime.shutdown_timeout(Duration::from_millis(350))
                });
                match cleaned {
                    Ok(()) => session,
                    Err(error) => match session {
                        Err(session) if !session.retry => Err(SessionError::permanent(format!(
                            "{}. WLAN recovery pending ({error})",
                            session.message,
                        ))),
                        _ => Err(SessionError::retryable(format!(
                            "WLAN recovery pending ({error})"
                        ))),
                    },
                }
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
    wlan: &mut WlanSession,
    journal: PathBuf,
    adapters: Option<&AdapterCache>,
    cancel: &CancellationToken,
    publisher: mpsc::Sender<SessionUpdate>,
) -> Result<(), SessionError> {
    let address = *profile.proxy.address().ip();
    let start = Instant::now();
    let mut associated = false;
    let deadline = tokio::time::Instant::from_std(start + Duration::from_secs(25));
    loop {
        let change = wlan.listen();
        if wlan.associated().map_err(SessionError::retryable)? {
            if !associated {
                associated = true;
                update(&publisher, "Wi-Fi associated · waiting for route", false);
            }
            if wlan.has_direct_route(address).unwrap_or(false) {
                break;
            }
        }
        if !associated && let Some(reason) = wlan.terminal_failure() {
            timing("WLAN terminal failure", start.elapsed());
            return Err(SessionError::retryable(format!(
                "Wi-Fi association failed (WLAN reason {reason})"
            )));
        }
        if start.elapsed() >= Duration::from_secs(25) {
            let detail = if associated {
                "Wi-Fi associated but its direct proxy route did not become ready".to_owned()
            } else if let Some(reason) = wlan.failure_reason() {
                format!("Wi-Fi association failed (WLAN reason {reason})")
            } else {
                "Wi-Fi association did not become ready".to_owned()
            };
            return Err(SessionError::retryable(detail));
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            () = change => (),
            () = tokio::time::sleep_until(deadline) => (),
        }
    }

    if adapters.is_some() {
        timing("WLAN association and direct route", start.elapsed());
    }
    timed("WLAN Direct lease validation and journal", || {
        wlan.remember_addressing()
    })
    .map_err(SessionError::retryable)?;
    update(&publisher, "Wi-Fi ready · checking PAC and HTTPS", false);
    let verify_started = Instant::now();
    let verified = verify(profile, cancel).await;
    if adapters.is_some() {
        timing("pre-tunnel PAC and HTTPS", verify_started.elapsed());
    }
    let Some(state) = verified? else {
        return Ok(());
    };
    if !state.ready() {
        return Err(SessionError::retryable(health_status(&state)));
    }
    if adapters.is_some() {
        update(
            &publisher,
            "Wintun · HTTPS verified, checking the Direct route",
            false,
        );
    }
    timed("WLAN Direct route after proxy probe", || {
        assert_direct_route(wlan, address)
    })?;
    if cancel.is_cancelled() {
        return Ok(());
    }

    if let Some(adapters) = adapters {
        let Some(tunnel) = Tunnel::start(adapters, address, wlan.index(), cancel, |phase| {
            update(&publisher, phase, false);
        })
        .await
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotConnected {
                SessionError::retryable(error)
            } else {
                SessionError::permanent(error)
            }
        })?
        else {
            return Ok(());
        };
        if cancel.is_cancelled() {
            return Ok(());
        }
        let tunnel_cancel = cancel.child_token();
        let engine = tunnel.run(profile.proxy.address(), &tunnel_cancel, adapters, || {
            update(
                &publisher,
                format!("Wintun active · {}", health_status(&state)),
                true,
            );
        });
        tokio::pin!(engine);
        tokio::select! {
            biased;
            result = monitor(profile, wlan, None, cancel, &publisher) => {
                tunnel_cancel.cancel();
                with_cleanup(result, engine.await)
            }
            result = &mut engine => {
                result.map_err(SessionError::retryable)?;
                Err(SessionError::retryable("Wintun stopped"))
            }
        }
    } else {
        let mut lease =
            ProxyLease::install(&journal, profile.proxy).map_err(SessionError::permanent)?;
        update(
            &publisher,
            format!("WinINET PAC active · {}", health_status(&state)),
            true,
        );
        let result = monitor(profile, wlan, Some(&lease), cancel, &publisher).await;
        with_cleanup(result, lease.restore())
    }
}

async fn monitor(
    profile: &ConnectionProfile,
    wlan: &WlanSession,
    lease: Option<&ProxyLease>,
    cancel: &CancellationToken,
    publisher: &mpsc::Sender<SessionUpdate>,
) -> Result<(), SessionError> {
    let mut ticks: u32 = 0;
    while pause(Duration::from_secs(1), cancel).await {
        assert_direct_route(wlan, *profile.proxy.address().ip())?;
        ticks += 1;
        if ticks < 4 {
            continue;
        }
        ticks = 0;
        if let Some(lease) = lease {
            lease.verify().map_err(SessionError::permanent)?;
        }
        let Some(state) = verify(profile, cancel).await? else {
            break;
        };
        if !state.ready() {
            return Err(SessionError::retryable(health_status(&state)));
        }
        let mode = if lease.is_some() {
            "WinINET PAC active"
        } else {
            "Wintun active"
        };
        update(
            publisher,
            format!("{mode} · {}", health_status(&state)),
            true,
        );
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
    if wlan.associated().map_err(SessionError::retryable)?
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
        state.map(Some).map_err(SessionError::retryable)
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
        "Wi-Fi {} · PAC {} · HTTPS {} · upstream {}",
        word(state.link),
        word(state.proxy),
        word(state.https),
        word(state.upstream),
    )
}
