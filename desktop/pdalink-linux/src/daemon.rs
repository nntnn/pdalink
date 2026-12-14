use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use pdalink_core::{Paths, Transport};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use zbus::{fdo, object_server::SignalEmitter};

use crate::{
    app::{Error, Result, problem},
    auto,
    host_update::Store,
    state, usb,
    wifi::{DEFAULT_TIMEOUT, JoinOptions, Wifi, load_profile},
};

const BUS_NAME: &str = "dev.pdalink.Client1";
const OBJECT_PATH: &str = "/dev/pdalink/Client1";

struct Supervisor {
    paths: Paths,
    cancel: CancellationToken,
    wake: Arc<Notify>,
    actions: Arc<Mutex<()>>,
    usb_requested: Arc<AtomicBool>,
}

#[zbus::interface(name = "dev.pdalink.Client1")]
impl Supervisor {
    fn get_state(&self) -> fdo::Result<String> {
        status(&self.paths).map_err(action_failed)
    }

    fn get_diagnostics(&self) -> fdo::Result<String> {
        self.get_state()
    }

    fn connect_usb(&self) -> fdo::Result<()> {
        self.usb_requested.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn connect_hotspot(&self) -> fdo::Result<()> {
        self.join(Some(Transport::LocalHotspot))
            .map_err(action_failed)
    }

    fn disconnect(&self) -> fdo::Result<()> {
        self.set_auto_connect(false)
    }

    fn retry(&self) -> fdo::Result<()> {
        if auto::enabled(&self.paths).map_err(action_failed)? {
            self.wake.notify_one();
            Ok(())
        } else {
            self.join(None).map_err(action_failed)
        }
    }

    fn set_auto_connect(&self, enabled: bool) -> fdo::Result<()> {
        auto::set_enabled(&self.paths, enabled).map_err(action_failed)?;
        self.wake.notify_one();
        if !enabled {
            self.usb_requested.store(false, Ordering::Relaxed);
            let paths = self.paths.clone();
            let actions = self.actions.clone();
            let cancel = self.cancel.clone();
            tokio::spawn(async move {
                let _action = actions.lock().await;
                let result = async {
                    let wifi = Wifi::wait_for_lock(&paths, &cancel).await?;
                    if !auto::enabled(&paths)? {
                        wifi.leave(None).await?;
                    }
                    Ok::<(), Error>(())
                }
                .await;
                if let Err(error) = result {
                    eprintln!("Wi-Fi disconnect: {error}");
                }
            });
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn state_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;
}

impl Supervisor {
    fn join(&self, transport: Option<Transport>) -> Result<()> {
        let profile = load_profile(&self.paths)?;
        if transport.is_some_and(|transport| transport != profile.transport) {
            return Err(problem("the saved profile is for a different transport"));
        }
        let action = self.actions.clone().try_lock_owned()?;
        let paths = self.paths.clone();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let _action = action;
            let result = async {
                Wifi::wait_for_lock(&paths, &cancel)
                    .await?
                    .join(
                        &profile,
                        JoinOptions {
                            iface: None,
                            timeout: DEFAULT_TIMEOUT,
                            cancel: &cancel,
                            background: false,
                            recycle_native_link: true,
                            discovered: None,
                            peer_recovery: None,
                        },
                    )
                    .await
            }
            .await;
            if let Err(error) = result {
                eprintln!("Wi-Fi join: {error}");
            }
        });
        Ok(())
    }
}

fn status(paths: &Paths) -> Result<String> {
    Ok(serde_json::to_string(&state::gtk(
        &state::active(paths)?,
        auto::enabled(paths)?,
    ))?)
}

fn action_failed(error: Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

pub async fn run(
    paths: Paths,
    usb_transport: usb::Preference,
    update: Option<&Store>,
    cancel: &CancellationToken,
) -> Result<()> {
    let actions = Arc::new(Mutex::new(()));
    let wake = Arc::new(Notify::new());
    let checking_candidate = update
        .and_then(|store| store.status(None, true).ok())
        .is_some_and(|status| status.state == "pending");
    let usb_requested = Arc::new(AtomicBool::new(checking_candidate));
    let bus = zbus::connection::Builder::session()?
        .serve_at(
            OBJECT_PATH,
            Supervisor {
                paths: paths.clone(),
                cancel: cancel.clone(),
                wake: Arc::clone(&wake),
                actions: Arc::clone(&actions),
                usb_requested: Arc::clone(&usb_requested),
            },
        )?
        .method_timeout(Duration::from_secs(5))
        .build()
        .await?;
    match bus
        .request_name_with_flags(BUS_NAME, fdo::RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(fdo::RequestNameReply::PrimaryOwner | fdo::RequestNameReply::AlreadyOwner) => {}
        Ok(_) | Err(zbus::Error::NameTaken) => {
            return Err(problem(
                "another PdaLink supervisor owns the session bus name",
            ));
        }
        Err(error) => return Err(error.into()),
    }
    let interface = bus
        .object_server()
        .interface::<_, Supervisor>(OBJECT_PATH)
        .await?;
    let mut previous = status(&paths)?;
    let mut interval = tokio::time::interval(Duration::from_millis(200));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let control = cancel.child_token();
    let worker = auto::supervise(&paths, &control, &wake);
    let usb = usb::watch(&paths, usb_transport, update, &control, || {
        Ok(usb_requested.load(Ordering::Relaxed) || auto::enabled(&paths)?)
    });
    let workers = async {
        tokio::pin!(worker, usb);
        tokio::select! {
            biased;
            result = &mut usb => {
                control.cancel();
                if result? {
                    let _ = tokio::time::timeout(Duration::from_secs(3), worker).await;
                    return Ok(true);
                }
                worker.await.map(|()| false)
            }
            result = &mut worker => {
                control.cancel();
                if usb.await? {
                    return Ok(true);
                }
                result.map(|()| false)
            }
        }
    };
    tokio::pin!(workers);
    let result = loop {
        tokio::select! {
            result = &mut workers => {
                if matches!(result, Ok(true)) {
                    eprintln!("PdaLink host bundle staged. Restarting user pilot");
                    // Exit with the bus name still owned so systemd sees the failure status.
                    std::process::exit(1);
                }
                let _finished = actions.lock().await;
                return result.map(|_| ());
            }
            _ = interval.tick() => {
                let current = match status(&paths) {
                    Ok(current) => current,
                    Err(error) => break Err(error),
                };
                if current != previous {
                    if let Err(error) = Supervisor::state_changed(interface.signal_emitter(), &current).await {
                        break Err(error.into());
                    }
                    previous = current;
                }
            }
        }
    };
    control.cancel();
    let _ = workers.await;
    let _finished = actions.lock().await;
    result
}
