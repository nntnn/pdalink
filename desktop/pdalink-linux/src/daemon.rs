use std::{sync::Arc, time::Duration};

use pdalink_core::{Paths, RuntimeState, Transport};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zbus::{fdo, object_server::SignalEmitter};

use crate::{
    app::{Error, Result, problem},
    state,
    wifi::{DEFAULT_TIMEOUT, JoinOptions, Wifi, load_profile},
};

const BUS_NAME: &str = "dev.pdalink.Client1";
const OBJECT_PATH: &str = "/dev/pdalink/Client1";

struct Supervisor {
    paths: Paths,
    cancel: CancellationToken,
    actions: Arc<Mutex<()>>,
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
        Err(fdo::Error::NotSupported(
            "Rust USB supervision is deferred to Phase B".into(),
        ))
    }

    async fn connect_hotspot(&self) -> fdo::Result<()> {
        self.join(Some(Transport::LocalHotspot))
            .await
            .map_err(action_failed)
    }

    async fn disconnect(&self) -> fdo::Result<()> {
        self.leave().await.map_err(action_failed)
    }

    async fn retry(&self) -> fdo::Result<()> {
        self.join(None).await.map_err(action_failed)
    }

    async fn set_auto_connect(&self, enabled: bool) -> fdo::Result<()> {
        if enabled {
            return Err(fdo::Error::NotSupported(
                "Linux background auto-connect is deferred to Phase B".into(),
            ));
        }
        self.disconnect().await
    }

    #[zbus(signal)]
    async fn state_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;
}

impl Supervisor {
    async fn join(&self, transport: Option<Transport>) -> Result<()> {
        let _action = self.actions.try_lock()?;
        if self.cancel.is_cancelled() {
            return Err(problem("the supervisor is shutting down"));
        }
        let wifi = Wifi::lock(&self.paths)?;
        let profile = load_profile(&self.paths)?;
        if transport.is_some_and(|transport| transport != profile.transport) {
            return Err(problem("the saved profile is for a different transport"));
        }
        wifi.join(
            &profile,
            JoinOptions {
                iface: None,
                timeout: DEFAULT_TIMEOUT,
                cancel: &self.cancel,
                persist: false,
            },
        )
        .await?;
        Ok(())
    }

    async fn leave(&self) -> Result<()> {
        let _action = self.actions.try_lock()?;
        if self.cancel.is_cancelled() {
            return Err(problem("the supervisor is shutting down"));
        }
        Wifi::lock(&self.paths)?.leave(None).await
    }
}

fn status(paths: &Paths) -> Result<String> {
    Ok(serde_json::to_string(&state::public(&RuntimeState::load(
        &paths.state_file(),
    )?))?)
}

fn action_failed(error: Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

pub async fn run(paths: Paths, cancel: &CancellationToken) -> Result<()> {
    let actions = Arc::new(Mutex::new(()));
    let bus = zbus::connection::Builder::session()?
        .serve_at(
            OBJECT_PATH,
            Supervisor {
                paths: paths.clone(),
                cancel: cancel.clone(),
                actions: Arc::clone(&actions),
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
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _finished = actions.lock().await;
                return Ok(());
            },
            _ = interval.tick() => {
                let current = status(&paths)?;
                if current != previous {
                    Supervisor::state_changed(interface.signal_emitter(), &current).await?;
                    previous = current;
                }
            }
        }
    }
}
