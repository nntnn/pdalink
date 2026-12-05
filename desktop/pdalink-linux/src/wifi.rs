use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io,
    net::Ipv4Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};

use futures_util::{StreamExt, TryStreamExt};
use pdalink_core::{
    CheckState, ConnectionProfile, Paths, RuntimeState, Secret, Security, Transport,
    parse_connection_uri, verified_probe_on_interface,
};
use rtnetlink::{
    RouteMessageBuilder,
    packet_route::route::{RouteAddress, RouteAttribute, RouteType},
};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    app::{Result, problem},
    network_manager::NetworkManager,
    radio::{self, Peer},
    state::{self, PROXY_READY, RECOVERING},
    supplicant,
};

pub const DEFAULT_TEST_URL: &str = "https://example.com/";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

pub struct JoinOptions<'a> {
    pub iface: Option<&'a str>,
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
    /// The watcher preserves a native link through one failed PAC.
    pub background: bool,
    pub recycle_native_link: bool,
    pub discovered: Option<RegisteredPeer>,
    pub peer_recovery: Option<&'a mut PeerRecovery>,
}

pub struct RegisteredPeer {
    owner: Uuid,
    observed_at: Instant,
    peer: Peer,
}

#[derive(Debug)]
pub struct PeerNotFound {
    owner: Uuid,
    beacon: (String, i32),
}

impl fmt::Display for PeerNotFound {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "Wi-Fi Direct beacon visible on {} MHz but P2P peer not found",
            self.beacon.1
        )
    }
}

impl std::error::Error for PeerNotFound {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerRecoveryStep {
    Flush,
    Recreate,
    Managed,
}

#[derive(Default)]
pub struct PeerRecovery {
    failure: Option<(PeerNotFound, Instant)>,
    misses: u8,
    steps_taken: u8,
}

impl PeerRecovery {
    pub fn record_miss(&mut self, error: &PeerNotFound) {
        if !self.matches(error.owner, &error.beacon.0, error.beacon.1) {
            *self = Self::default();
        }
        self.misses = self.misses.saturating_add(1);
        self.failure = Some((
            PeerNotFound {
                owner: error.owner,
                beacon: error.beacon.clone(),
            },
            Instant::now(),
        ));
    }

    fn matches(&self, owner: Uuid, bssid: &str, frequency: i32) -> bool {
        self.failure.as_ref().is_some_and(|(error, seen)| {
            error.owner == owner
                && error.beacon.0 == bssid
                && error.beacon.1 == frequency
                && seen.elapsed() < Duration::from_secs(300)
        })
    }

    fn next_step(&mut self, owner: Uuid, peer: &Peer) -> Option<PeerRecoveryStep> {
        if !self.matches(owner, &peer.bssid, peer.frequency) {
            *self = Self::default();
            return None;
        }
        let step = match (self.steps_taken, self.misses) {
            (0, 2..) => PeerRecoveryStep::Flush,
            (1, 3..) => PeerRecoveryStep::Recreate,
            (2, 4..) => PeerRecoveryStep::Managed,
            _ => return None,
        };
        self.steps_taken += 1;
        Some(step)
    }
}

fn wifi_error_code(error: &crate::app::Error) -> &'static str {
    if error.is::<PeerNotFound>() {
        "peer-not-found"
    } else {
        error
            .downcast_ref::<GoJoinFailure>()
            .map_or("wifi-direct-failed", |failure| failure.code)
    }
}

#[derive(Debug)]
pub struct GoJoinFailure {
    pub code: &'static str,
    pub frequency: i32,
    detail: String,
}

impl fmt::Display for GoJoinFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{}", self.detail)
    }
}

impl std::error::Error for GoJoinFailure {}

fn formation_problem(
    frequency: i32,
    refresh_error: Option<crate::app::Error>,
) -> crate::app::Error {
    if (4900..5900).contains(&frequency) {
        let mut detail = format!(
            "Wi-Fi Direct group formation failed at {frequency} MHz with home Wi-Fi active"
        );
        if let Some(error) = refresh_error {
            detail.push_str(&format!("; beacon refresh failed: {error}"));
        }
        Box::new(GoJoinFailure {
            code: "go-5ghz-join-failed",
            frequency,
            detail,
        })
    } else {
        refresh_error.unwrap_or_else(|| problem("Wi-Fi Direct key negotiation failed"))
    }
}

pub async fn wait_for_registered_peer(
    paths: &Paths,
    profile: &ConnectionProfile,
    cancel: &CancellationToken,
    skip_frequency: Option<i32>,
) -> Result<Option<RegisteredPeer>> {
    let Some(registration) = Registration::load(paths)?.filter(|registration| {
        profile.transport == Transport::WifiDirect
            && registration.native
            && registration.ssid == profile.ssid
    }) else {
        return Ok(None);
    };
    let Some(address) = registration.go_address.as_deref().and_then(radio::mac) else {
        return Ok(None);
    };
    let owner = registration.owner()?;
    let observe = async {
        let nm = NetworkManager::connect().await?;
        let mut discovery = supplicant::Discovery::subscribe(nm.bus(), &registration.iface).await?;
        let peer = discovery
            .wait(
                &registration.ssid,
                Some(&address),
                skip_frequency,
                supplicant::MAX_BEACON_AGE,
            )
            .await?;
        Ok(Some(RegisteredPeer {
            owner,
            observed_at: Instant::now(),
            peer,
        }))
    };
    tokio::select! {
        () = cancel.cancelled() => Ok(None),
        result = observe => result,
    }
}

pub struct Wifi<'a> {
    paths: &'a Paths,
    _lock: File,
}

#[derive(Deserialize, Serialize)]
struct Registration {
    uuid: String,
    iface: String,
    ssid: String,
    native: bool,
    #[serde(default)]
    managed_fallback_active: bool,
    go_address: Option<String>,
    managed_bssid: Option<String>,
    previous_uuid: Option<String>,
}

impl Registration {
    fn load(paths: &Paths) -> Result<Option<Self>> {
        let Some(value) = private_value(paths, "rust-wifi-registration.json")? else {
            return Ok(None);
        };
        let registration: Self = serde_json::from_str(value.expose())?;
        registration.owner()?;
        if registration
            .previous_uuid
            .as_deref()
            .is_some_and(|uuid| Uuid::parse_str(uuid).is_err())
        {
            return Err(problem("invalid previous Wi-Fi registration UUID"));
        }
        Ok(Some(registration))
    }

    fn owner(&self) -> Result<Uuid> {
        Ok(Uuid::parse_str(&self.uuid)?)
    }

    fn save(&self, paths: &Paths) -> Result<()> {
        Secret::new(serde_json::to_string(self)?)
            .write_private(&paths.state_dir.join("rust-wifi-registration.json"))?;
        Ok(())
    }

    fn use_native(&self) -> bool {
        self.native && !self.managed_fallback_active
    }

    fn device_iface(&self) -> String {
        if self.use_native() {
            format!("p2p-dev-{}", self.iface)
        } else {
            self.iface.clone()
        }
    }
}

#[derive(Serialize)]
pub struct LinkStatus {
    pub owned: bool,
    pub iface: Option<String>,
    pub ssid: Option<String>,
    pub activated: bool,
    pub p2p: Option<supplicant::P2pStatus>,
    #[serde(flatten)]
    pub state: serde_json::Value,
}

impl Wifi<'_> {
    pub fn lock(paths: &Paths) -> Result<Wifi<'_>> {
        fs::create_dir_all(&paths.state_dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(paths.state_dir.join("rust-wifi.lock"))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.mode() & 0o7777 != 0o600
            || metadata.uid() != uzers::get_effective_uid()
        {
            return Err(problem("Wi-Fi operation lock must be a private owner file"));
        }
        lock.try_lock().map_err(|error| {
            if matches!(error, std::fs::TryLockError::WouldBlock) {
                return io::Error::from(io::ErrorKind::WouldBlock);
            }
            error.into()
        })?;
        Ok(Wifi { paths, _lock: lock })
    }

    pub async fn wait_for_lock<'a>(
        paths: &'a Paths,
        cancel: &CancellationToken,
    ) -> Result<Wifi<'a>> {
        loop {
            match Self::lock(paths) {
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock) => {}
                result => return result,
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(problem("Wi-Fi operation cancelled")),
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }

    pub async fn save_profile(&self, profile: &ConnectionProfile) -> Result<()> {
        match load_profile(self.paths) {
            Ok(previous) if previous == *profile => return Ok(()),
            Ok(_) => {
                self.leave(None).await?;
                self.remove_registration()?;
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        profile
            .canonical_uri()
            .write_private(&self.paths.connection_file())?;
        Ok(())
    }

    fn remove_registration(&self) -> Result<()> {
        for name in ["rust-wifi-registration.json", "rust-wifi-owner"] {
            match fs::remove_file(self.paths.state_dir.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn register(
        &self,
        nm: &NetworkManager,
        profile: &ConnectionProfile,
        options: &JoinOptions<'_>,
    ) -> Result<(Registration, Option<Peer>)> {
        let requested = options
            .iface
            .map(|iface| iface.strip_prefix("p2p-dev-").unwrap_or(iface));
        if let Some(record) = Registration::load(self.paths)? {
            if record.ssid != profile.ssid || requested.is_some_and(|iface| iface != record.iface) {
                return Err(problem(
                    "leave and import the connection before changing its registered network or interface",
                ));
            }
            return Ok((record, None));
        }
        let iface = nm.select_interface(requested).await?;
        let mut discovery = None;
        let mut native = false;
        if profile.transport == Transport::WifiDirect {
            let capability = radio::capability(&iface, options.cancel).await?;
            if capability.channels > 0 {
                let peer =
                    supplicant::discover(nm.bus(), &iface, &profile.ssid, None, options.cancel)
                        .await?;
                native = capability.channels > 1
                    || capability
                        .frequency
                        .is_none_or(|freq| freq == peer.frequency);
                discovery = Some(peer);
            }
            if native && profile.security == Security::Wpa3 {
                return Err(problem(
                    "native Wi-Fi Direct requires WPA2-compatible group security",
                ));
            }
            if !native {
                eprintln!(
                    "warning: {iface} cannot use its current Wi-Fi and this P2P group concurrently"
                );
            }
        }
        if let Some(old_owner) = phase_a_owner(self.paths)? {
            nm.deactivate_owned(old_owner).await?;
            nm.delete_owned(old_owner).await?;
        }
        let owner = Uuid::new_v4();
        let record = Registration {
            uuid: owner.to_string(),
            iface,
            ssid: profile.ssid.clone(),
            native,
            managed_fallback_active: false,
            go_address: discovery.as_ref().map(|peer| peer.address.clone()),
            managed_bssid: None,
            previous_uuid: None,
        };
        record.save(self.paths)?;
        Ok((record, discovery))
    }

    pub async fn check_link(&self, profile: &ConnectionProfile) -> Result<()> {
        let registration = Registration::load(self.paths)?
            .filter(|registration| registration.ssid == profile.ssid)
            .ok_or_else(|| problem("no registered Wi-Fi link"))?;
        let nm = NetworkManager::connect().await?;
        verify_link(&nm, &registration, profile).await?;
        Ok(())
    }

    pub async fn join(
        &self,
        profile: &ConnectionProfile,
        options: JoinOptions<'_>,
    ) -> Result<RuntimeState> {
        let previous = RuntimeState::load(&self.paths.state_file())?;
        let mut status = RuntimeState {
            mode: if options.background {
                RECOVERING
            } else {
                "connecting"
            }
            .into(),
            proxy_url: profile.proxy.url(),
            ..RuntimeState::default()
        };
        if previous.mode != PROXY_READY && !options.background {
            state::publish(self.paths, &mut status)?;
        }
        let result = self
            .join_and_probe(profile, options, &mut status, previous.mode == PROXY_READY)
            .await;
        if let Err(error) = result {
            if status.connection.link == CheckState::Pending {
                status.connection.set_link(CheckState::Failed);
            }
            status.last_error = error.to_string();
            status.last_error_code = wifi_error_code(&error).into();
            status.mode = RECOVERING.into();
            state::publish(self.paths, &mut status)?;
            if previous.mode != status.mode || previous.last_error_code != status.last_error_code {
                eprintln!(
                    "Wi-Fi recovery: {} ({})",
                    status.last_error, status.last_error_code
                );
            }
            return Err(error);
        }
        state::publish(self.paths, &mut status)?;
        if previous.mode != status.mode {
            eprintln!("Wi-Fi Direct HTTPS verified");
        }
        Ok(status)
    }

    async fn join_and_probe(
        &self,
        profile: &ConnectionProfile,
        mut options: JoinOptions<'_>,
        status: &mut RuntimeState,
        previously_ready: bool,
    ) -> Result<()> {
        let nm = NetworkManager::connect().await?;
        let (mut registration, peer) = self.register(&nm, profile, &options).await?;
        let hint = options.discovered.take().filter(|hint| {
            registration.owner().is_ok_and(|owner| owner == hint.owner)
                && registration.go_address.as_deref() == Some(&hint.peer.address)
                && hint.observed_at.elapsed() < Duration::from_secs(2)
        });
        let peer = peer.or_else(|| hint.map(|hint| hint.peer));
        let current = verify_link(&nm, &registration, profile).await.ok();
        if current.is_none() && options.background && previously_ready {
            // Park system mode before waiting for discovery or authentication.
            status.connection.set_link(CheckState::Failed);
            state::publish(self.paths, status)?;
        }
        let result = async {
            if current.is_none() && registration.managed_fallback_active {
                self.clear_managed_fallback(&nm, &mut registration).await?;
            }
            let active_iface = match current {
                Some(ref iface) => iface.clone(),
                None if registration.use_native() => {
                    self.join_native(&nm, &mut registration, profile, &mut options, peer)
                        .await?
                }
                None => {
                    self.join_managed(&nm, &mut registration, profile, &options, peer)
                        .await?
                }
            };
            set_health(
                status,
                profile,
                DEFAULT_TEST_URL,
                &active_iface,
                options.timeout.min(if options.background {
                    Duration::from_secs(7)
                } else {
                    options.timeout
                }),
                options.cancel,
            )
            .await
        }
        .await;
        if let Err(error) = &result {
            // Publish the failed link/probe before releasing it, so the tunnel can park.
            if status.connection.link == CheckState::Pending {
                status.connection.set_link(CheckState::Failed);
            }
            status.last_error = error.to_string();
            status.last_error_code = wifi_error_code(error).into();
            status.mode = RECOVERING.into();
            let published = state::publish(self.paths, status);
            if current.is_none()
                || !registration.use_native()
                || !options.background
                || options.recycle_native_link
            {
                if registration.managed_fallback_active {
                    self.clear_managed_fallback(&nm, &mut registration).await?;
                } else {
                    self.deactivate(&nm, &registration, false).await?;
                }
            }
            published?;
        }
        result
    }

    async fn join_native(
        &self,
        nm: &NetworkManager,
        registration: &mut Registration,
        profile: &ConnectionProfile,
        options: &mut JoinOptions<'_>,
        discovered: Option<Peer>,
    ) -> Result<String> {
        let name = registration.device_iface();
        let device = nm.device(&name).await?;
        if nm.device_state(&device).await? < 30 {
            return Err(problem(
                "Wi-Fi Direct link unavailable: radio or P2P device is disabled",
            ));
        }
        let owner = registration.owner()?;
        let expected = registration
            .go_address
            .as_deref()
            .ok_or_else(|| problem("missing registered group owner"))?;
        let mut peer = match discovered {
            Some(peer) => peer,
            None => {
                supplicant::discover(
                    nm.bus(),
                    &registration.iface,
                    &profile.ssid,
                    Some(expected),
                    options.cancel,
                )
                .await?
            }
        };
        if nm.active_uuid(&device).await?.is_none() && !options.cancel.is_cancelled() {
            let step = options
                .peer_recovery
                .as_mut()
                .and_then(|recovery| recovery.next_step(owner, &peer));
            match step {
                Some(PeerRecoveryStep::Flush) => {
                    eprintln!("Wi-Fi Direct peer recovery: flush and rediscover");
                    peer = supplicant::rediscover(
                        nm.bus(),
                        &registration.iface,
                        &profile.ssid,
                        expected,
                        options.cancel,
                    )
                    .await?;
                }
                Some(PeerRecoveryStep::Recreate) => {
                    eprintln!(
                        "Wi-Fi Direct peer recovery: recreate the owned NetworkManager profile"
                    );
                    phase(
                        nm.delete_owned(owner),
                        Duration::from_secs(5),
                        options.cancel,
                        "Wi-Fi Direct profile removal timed out",
                    )
                    .await?;
                }
                Some(PeerRecoveryStep::Managed) if managed_fallback_enabled() => {
                    eprintln!("Wi-Fi Direct peer recovery: try configured managed Wi-Fi fallback");
                    phase(
                        nm.delete_owned(owner),
                        Duration::from_secs(5),
                        options.cancel,
                        "Wi-Fi Direct profile removal timed out",
                    )
                    .await?;
                    registration.managed_fallback_active = true;
                    registration.save(self.paths)?;
                    return self
                        .join_managed(nm, registration, profile, options, Some(peer))
                        .await;
                }
                Some(PeerRecoveryStep::Managed) => {
                    eprintln!("Wi-Fi Direct peer recovery: managed fallback is disabled");
                }
                None => {}
            }
        }
        let first_frequency = peer.frequency;
        if let Some(iface) = self
            .join_native_attempt(nm, registration, profile, options, &device, peer)
            .await?
        {
            return Ok(iface);
        }
        nm.deactivate_owned(registration.owner()?).await?;
        let stopped = async {
            loop {
                if nm.active_uuid(&device).await?.is_none() && nm.device_state(&device).await? == 30
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        phase(
            stopped,
            options.timeout.min(Duration::from_secs(3)),
            options.cancel,
            "Wi-Fi Direct did not deactivate the failed group",
        )
        .await?;
        eprintln!("Wi-Fi Direct group formation failed; refreshing the registered beacon");
        let peer = supplicant::discover(
            nm.bus(),
            &registration.iface,
            &profile.ssid,
            Some(expected),
            options.cancel,
        )
        .await
        .map_err(|error| {
            if options.cancel.is_cancelled() {
                error
            } else {
                formation_problem(first_frequency, Some(error))
            }
        })?;
        let frequency = peer.frequency;
        self.join_native_attempt(nm, registration, profile, options, &device, peer)
            .await?
            .ok_or_else(|| formation_problem(frequency, None))
    }

    async fn join_native_attempt(
        &self,
        nm: &NetworkManager,
        registration: &Registration,
        profile: &ConnectionProfile,
        options: &JoinOptions<'_>,
        device: &zbus::zvariant::OwnedObjectPath,
        peer: Peer,
    ) -> Result<Option<String>> {
        let expected = registration
            .go_address
            .as_deref()
            .ok_or_else(|| problem("missing registered group owner"))?;
        if peer.address != expected {
            return Err(problem(
                "discovered phone does not match the registered group owner",
            ));
        }
        if let Some(detail) = radio::capability(&registration.iface, options.cancel)
            .await?
            .incompatibility(peer.frequency)
        {
            return Err(Box::new(GoJoinFailure {
                code: "go-band-unsupported",
                frequency: peer.frequency,
                detail,
            }));
        }
        let name = registration.device_iface();
        let owner = registration.owner()?;
        let nm_profile = nm.native_profile(owner, &name, expected).await?;
        let group = supplicant::prepare(
            nm.bus(),
            &registration.iface,
            &profile.ssid,
            expected,
            profile.password.expose(),
        )
        .await?;
        let result = async {
            let current = nm.active_uuid(device).await?;
            if current.is_some_and(|uuid| uuid != owner) {
                return Err(problem("another connection owns the Wi-Fi Direct device"));
            }
            if options.cancel.is_cancelled() {
                return Err(problem("Wi-Fi join cancelled"));
            }
            let mut states = nm.device_changes(device).await?;
            if current.is_none() {
                nm.activate_native(&nm_profile, device).await.map_err(|error| {
                    problem(format!("Wi-Fi Direct setup/WPS: NetworkManager could not start activation ({error})"))
                })?;
            }
            const NM_DEVICE_STATE_REASON_PEER_NOT_FOUND: u32 = 67;
            let missing = || Box::new(PeerNotFound {
                owner,
                beacon: (peer.bssid.clone(), peer.frequency),
            }) as crate::app::Error;
            let configuring = async {
                loop {
                    match nm.device_state(device).await? {
                        50 if nm.active_uuid(device).await? == Some(owner) => return Ok(None),
                        100 => {
                            if let Ok(iface) = verify_link(nm, registration, profile).await {
                                return Ok(Some(iface));
                            }
                        }
                        _ => {}
                    }
                    let Some(signal) = states.next().await else {
                        return Err(problem("NetworkManager stopped reporting Wi-Fi Direct state"));
                    };
                    if signal.body().deserialize::<(u32, u32, u32)>()
                        .is_ok_and(|(state, _, reason)| {
                            state == 120 && reason == NM_DEVICE_STATE_REASON_PEER_NOT_FOUND
                        }) {
                        return Err(missing());
                    }
                }
            };
            match phase(configuring, options.timeout, options.cancel,
                "Wi-Fi Direct setup/WPS: NetworkManager did not reach configuring state").await {
                Ok(Some(iface)) => return Ok(Some(iface)),
                Ok(None) => {}
                Err(error) => {
                    if !options.cancel.is_cancelled()
                        && !error.is::<PeerNotFound>()
                        && nm.device_state(device).await? == 40
                        && supplicant::has_peer(nm.bus(), &registration.iface, expected).await == Some(false)
                    {
                        return Err(missing());
                    }
                    return Err(error);
                }
            }
            let failures = supplicant::FormationFailures::subscribe(nm.bus(), &registration.iface).await.ok();
            if options.cancel.is_cancelled() {
                return Err(problem("Wi-Fi join cancelled"));
            }
            if options.background {
                eprintln!("Wi-Fi Direct group join on {} MHz", peer.frequency);
            }
            supplicant::join(nm.bus(), &registration.iface, &group, peer.frequency).await?;
            let mut stage = "Wi-Fi Direct key negotiation failed";
            let ip_setup = async {
                loop {
                    let device_state = nm.device_state(device).await?;
                    if (70..=100).contains(&device_state) {
                        stage = "Wi-Fi Direct DHCP/IP address assignment failed";
                    }
                    if device_state == 100 && let Ok(iface) = verify_link(nm, registration, profile).await {
                        return Ok(iface);
                    }
                    if matches!(device_state, 30 | 120) {
                        return Err(problem(stage));
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            };
            let finish = async {
                let formation_failed = async {
                    match failures {
                        Some(failures) => failures.wait().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::pin!(ip_setup);
                tokio::select! {
                    () = formation_failed => {
                        // NM can form a group independently while our join is in flight.
                        if (70..=100).contains(&nm.device_state(device).await?) {
                            ip_setup.await.map(Some)
                        } else {
                            Ok(None)
                        }
                    }
                    result = &mut ip_setup => match result {
                        Err(_) if !(70..=100).contains(&nm.device_state(device).await?) && !options.cancel.is_cancelled() => Ok(None),
                        result => result.map(Some),
                    },
                }
            };
            // Preserve the strongest observed failure stage on timeout.
            match phase(finish, options.timeout, options.cancel, "Wi-Fi Direct IP setup timed out").await {
                Err(_) if !options.cancel.is_cancelled() && stage == "Wi-Fi Direct key negotiation failed" => Ok(None),
                Err(_) if !options.cancel.is_cancelled() => Err(problem(stage)),
                result => result,
            }
        }.await;
        if let Err(error) = supplicant::remove(nm.bus(), &registration.iface, group).await {
            eprintln!("Wi-Fi Direct: could not remove the temporary group ({error})");
        }
        result
    }

    async fn join_managed(
        &self,
        nm: &NetworkManager,
        registration: &mut Registration,
        profile: &ConnectionProfile,
        options: &JoinOptions<'_>,
        discovered: Option<Peer>,
    ) -> Result<String> {
        let owner = registration.owner()?;
        let device = nm.device(&registration.iface).await?;
        if nm.device_state(&device).await? < 30 {
            return Err(problem("the managed Wi-Fi device is disabled"));
        }
        if nm.active_uuid(&device).await? == Some(owner) {
            self.deactivate(nm, registration, false).await?;
        }
        if registration.previous_uuid.is_some() {
            let restoring = async {
                while (40..100).contains(&nm.device_state(&device).await?) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok::<(), crate::app::Error>(())
            };
            tokio::select! {
                () = options.cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
                result = tokio::time::timeout(DEFAULT_TIMEOUT, restoring) => {
                    if let Ok(result) = result {
                        result?;
                    }
                }
            }
        }
        let bssid = if let Some(address) = registration.go_address.as_deref() {
            let peer = match discovered {
                Some(peer) => peer,
                None => {
                    supplicant::discover(
                        nm.bus(),
                        &registration.iface,
                        &profile.ssid,
                        Some(address),
                        options.cancel,
                    )
                    .await?
                }
            };
            Some(peer.bssid)
        } else {
            registration.managed_bssid.clone()
        };
        let ap = nm
            .find_access_point(&device, &profile.ssid, bssid.as_deref(), options.cancel)
            .await?;
        if profile.transport == Transport::WifiDirect {
            registration.managed_bssid = Some(ap.bssid.clone());
        }
        if let Some(previous) = nm.active_uuid(&device).await?.filter(|uuid| *uuid != owner) {
            registration.previous_uuid = Some(previous.to_string());
        }
        registration.save(self.paths)?;
        nm.activate_managed(
            profile,
            owner,
            &device,
            &ap,
            options.timeout,
            options.cancel,
        )
        .await?;
        verify_link(nm, registration, profile).await.map_err(|_| {
            problem("Wi-Fi Direct DHCP/IP address assignment did not install a local route")
        })
    }

    async fn clear_managed_fallback(
        &self,
        nm: &NetworkManager,
        registration: &mut Registration,
    ) -> Result<()> {
        self.deactivate(nm, registration, true).await?;
        nm.delete_owned(registration.owner()?).await?;
        registration.managed_fallback_active = false;
        registration.previous_uuid = None;
        registration.managed_bssid = None;
        registration.save(self.paths)
    }

    async fn deactivate(
        &self,
        nm: &NetworkManager,
        registration: &Registration,
        wait: bool,
    ) -> Result<()> {
        let owner = registration.owner()?;
        nm.deactivate_owned(owner).await?;
        if !registration.use_native()
            && let Some(previous) = registration.previous_uuid.as_deref()
        {
            let device = nm.device(&registration.iface).await?;
            if nm.device_state(&device).await? < 30 {
                return Ok(());
            }
            let previous = Uuid::parse_str(previous)?;
            if nm.restore_previous(owner, previous, &device).await? && wait {
                let restored = async {
                    loop {
                        if nm.active_uuid(&device).await? == Some(previous)
                            && nm.device_state(&device).await? == 100
                        {
                            break Ok::<(), crate::app::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                };
                tokio::time::timeout(DEFAULT_TIMEOUT, restored)
                    .await
                    .map_err(|_| problem("the previous Wi-Fi profile did not reconnect"))??;
            }
        }
        Ok(())
    }

    pub async fn leave(&self, iface: Option<&str>) -> Result<()> {
        let registration = Registration::load(self.paths)?;
        if let Some(record) = &registration
            && iface.is_some_and(|iface| iface != record.iface && iface != record.device_iface())
        {
            return Err(problem(
                "the Rust Wi-Fi connection uses a different interface",
            ));
        }
        let mut status = RuntimeState {
            mode: "auto-connect-off".into(),
            ..RuntimeState::default()
        };
        let published = state::publish(self.paths, &mut status);
        if let Some(mut registration) = registration {
            let nm = NetworkManager::connect().await?;
            if registration.managed_fallback_active {
                self.clear_managed_fallback(&nm, &mut registration).await?;
            } else {
                self.deactivate(&nm, &registration, true).await?;
                nm.delete_owned(registration.owner()?).await?;
            }
        } else if let Some(owner) = phase_a_owner(self.paths)? {
            let nm = NetworkManager::connect().await?;
            nm.deactivate_owned(owner).await?;
            nm.delete_owned(owner).await?;
        }
        published
    }

    pub async fn proxy_test(
        &self,
        profile: &ConnectionProfile,
        url: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<RuntimeState> {
        let mut status = RuntimeState {
            mode: RECOVERING.into(),
            proxy_url: profile.proxy.url(),
            ..RuntimeState::default()
        };
        let result = async {
            let nm = NetworkManager::connect().await?;
            let registration = Registration::load(self.paths)?
                .ok_or_else(|| problem("join the imported Wi-Fi network first"))?;
            let iface = verify_link(&nm, &registration, profile).await?;
            set_health(&mut status, profile, url, &iface, timeout, cancel).await
        }
        .await;
        if let Err(error) = result {
            if status.connection.link == CheckState::Pending {
                status.connection.set_link(CheckState::Failed);
            }
            status.last_error = error.to_string();
        }
        state::publish(self.paths, &mut status)?;
        Ok(status)
    }
}

fn managed_fallback_enabled() -> bool {
    std::env::var("PDALINK_WIFI_DIRECT_MANAGED_FALLBACK").as_deref() == Ok("1")
}

async fn phase<T>(
    operation: impl Future<Output = Result<T>>,
    timeout: Duration,
    cancel: &CancellationToken,
    message: &'static str,
) -> Result<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
        result = tokio::time::timeout(timeout, operation) => result.map_err(|_| problem(message))?,
    }
}

async fn set_health(
    status: &mut RuntimeState,
    profile: &ConnectionProfile,
    url: &str,
    iface: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<()> {
    status.connection.set_link(CheckState::Ready);
    let listen = async {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind_device(Some(iface.as_bytes()))?;
        socket.connect(profile.proxy.address().into()).await?;
        Ok(())
    };
    let result = phase(
        listen,
        timeout.min(Duration::from_secs(2)),
        cancel,
        "proxy TCP listener timed out",
    )
    .await;
    status.health.insert(
        "listener".into(),
        if result.is_ok() { "ready" } else { "failed" }.into(),
    );
    if result.is_err() {
        return Err(problem("proxy TCP listener is unavailable"));
    }
    status.connection =
        verified_probe_on_interface(profile.proxy, url, timeout, cancel, iface).await?;
    if !status.connection.ready() {
        return Err(problem(
            status
                .connection
                .last_error
                .as_deref()
                .unwrap_or("proxy HTTPS verification failed"),
        ));
    }
    status.mode = PROXY_READY.into();
    Ok(())
}

pub fn load_profile(paths: &Paths) -> Result<ConnectionProfile> {
    let secret = Secret::read_private(&paths.connection_file())?;
    Ok(parse_connection_uri(secret.expose())?)
}

fn private_value(paths: &Paths, name: &str) -> Result<Option<Secret>> {
    match Secret::read_private(&paths.state_dir.join(name)) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn phase_a_owner(paths: &Paths) -> Result<Option<Uuid>> {
    private_value(paths, "rust-wifi-owner")?
        .map(|saved| Uuid::parse_str(saved.expose()).map_err(Into::into))
        .transpose()
}

pub async fn link_status(paths: &Paths, iface: Option<&str>) -> Result<LinkStatus> {
    let nm = NetworkManager::connect().await?;
    let registration = Registration::load(paths)?;
    let mut active = match &registration {
        Some(record) => nm.owned_connection(record.owner()?).await?,
        None => None,
    };
    active = active.filter(|link| {
        iface.is_none_or(|requested| {
            requested == link.device_iface
                || requested == link.ip_iface
                || registration
                    .as_ref()
                    .is_some_and(|record| requested == record.iface)
        })
    });
    let physical = registration
        .as_ref()
        .map(|record| record.iface.as_str())
        .or(iface);
    let p2p = match physical {
        Some(iface) => supplicant::status(nm.bus(), iface)
            .await
            .ok()
            .map(|mut status| {
                // The group interface is separate from the discovery interface.
                status.group_present |= active.as_ref().is_some_and(|link| link.activated)
                    && registration.as_ref().is_some_and(|record| record.native);
                status
            }),
        None => None,
    };
    Ok(LinkStatus {
        owned: active.is_some(),
        iface: active
            .as_ref()
            .map(|link| link.ip_iface.clone())
            .or_else(|| iface.map(str::to_owned)),
        ssid: registration.map(|record| record.ssid),
        activated: active.is_some_and(|link| link.activated),
        p2p,
        state: state::public(&RuntimeState::load(&paths.state_file())?),
    })
}

async fn verify_link(
    nm: &NetworkManager,
    registration: &Registration,
    profile: &ConnectionProfile,
) -> Result<String> {
    let Some(active) = nm.owned_connection(registration.owner()?).await? else {
        return Err(problem("the registered Wi-Fi network is not active"));
    };
    let native_prefix = format!("p2p-{}-", registration.iface);
    let intended = if registration.use_native() {
        registration.go_address.is_some()
            && active.peer == registration.go_address
            && active.ip_iface.starts_with(&native_prefix)
    } else {
        active.ip_iface == registration.iface
            && active.ssid == profile.ssid.as_bytes()
            && registration
                .managed_bssid
                .as_ref()
                .is_none_or(|address| active.bssid.as_ref() == Some(address))
    };
    if !active.activated || active.device_iface != registration.device_iface() || !intended {
        return Err(problem("the registered Wi-Fi network is not active"));
    }
    tokio::time::timeout(
        Duration::from_secs(3),
        verify_route(profile, &active.ip_iface),
    )
    .await??;
    Ok(active.ip_iface)
}
async fn verify_route(profile: &ConnectionProfile, iface: &str) -> Result<()> {
    let (connection, handle, _) = rtnetlink::new_connection()?;
    let verify = async {
        let mut links = handle.link().get().match_name(iface.to_owned()).execute();
        let Some(link) = links.try_next().await? else {
            return Err(problem("the managed Wi-Fi interface disappeared"));
        };
        let route = RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(*profile.proxy.address().ip(), 32)
            .build();
        let mut routes = handle.route().get(route).execute();
        let Some(route) = routes.try_next().await? else {
            return Err(problem("no local route to the imported proxy"));
        };
        let mut matching_interface = false;
        let mut source = None;
        for attribute in route.attributes {
            match attribute {
                RouteAttribute::Oif(index) => matching_interface = index == link.header.index,
                RouteAttribute::PrefSource(RouteAddress::Inet(address)) => source = Some(address),
                RouteAttribute::Gateway(_)
                | RouteAttribute::Via(_)
                | RouteAttribute::MultiPath(_) => {
                    return Err(problem(
                        "the imported proxy is not on the managed Wi-Fi link",
                    ));
                }
                _ => {}
            }
        }
        if !matching_interface || route.header.kind != RouteType::Unicast {
            return Err(problem(
                "the imported proxy is not on the managed Wi-Fi link",
            ));
        }
        if profile.transport == Transport::WifiDirect
            && !source.is_some_and(|source| matches!(source.octets(), [192, 168, 49, 2..=254]))
        {
            return Err(problem(
                "Wi-Fi Direct requires a local 192.168.49.0/24 source address",
            ));
        }
        Ok(())
    };
    tokio::select! {
        result = verify => result,
        _ = connection => Err(problem("the kernel route query ended unexpectedly")),
    }
}

#[cfg(test)]
mod peer_recovery_tests {
    use super::*;

    #[test]
    fn escalates_once_per_step_for_the_same_visible_group() {
        let owner = Uuid::new_v4();
        let mut peer = Peer {
            address: "02:00:00:00:00:01".into(),
            bssid: "02:00:00:00:00:02".into(),
            frequency: 2437,
        };
        let failure = PeerNotFound {
            owner,
            beacon: (peer.bssid.clone(), peer.frequency),
        };
        let mut recovery = PeerRecovery::default();
        recovery.record_miss(&failure);
        assert_eq!(recovery.next_step(owner, &peer), None);
        for step in [
            PeerRecoveryStep::Flush,
            PeerRecoveryStep::Recreate,
            PeerRecoveryStep::Managed,
        ] {
            recovery.record_miss(&failure);
            assert_eq!(recovery.next_step(owner, &peer), Some(step));
            assert_eq!(recovery.next_step(owner, &peer), None);
        }
        recovery.record_miss(&failure);
        assert_eq!(recovery.next_step(owner, &peer), None);
        peer.frequency = 2412;
        assert_eq!(recovery.next_step(owner, &peer), None);
        assert_eq!(recovery.misses, 0);
    }
}
