use std::{
    fs::{self, File, OpenOptions},
    io,
    net::Ipv4Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};

use futures_util::TryStreamExt;
use pdalink_core::{
    CheckState, ConnectionProfile, Paths, RuntimeState, Secret, Transport, fetch_pac_on_interface,
    parse_connection_uri, verified_probe_on_interface,
};
use rtnetlink::{
    RouteMessageBuilder,
    packet_route::route::{RouteAddress, RouteAttribute, RouteType},
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    app::{Result, problem},
    network_manager::NetworkManager,
    state::{self, PROXY_READY},
    supplicant,
};

pub const DEFAULT_TEST_URL: &str = "https://ifconfig.me";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

pub struct JoinOptions<'a> {
    pub iface: Option<&'a str>,
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
    pub persist: bool,
}

pub struct Wifi<'a> {
    paths: &'a Paths,
    _lock: File,
}

#[derive(Serialize)]
pub struct LinkStatus {
    pub owned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    pub activated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p2p: Option<supplicant::P2pStatus>,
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
        lock.try_lock()
            .map_err(|error| problem(format!("Wi-Fi operation lock is unavailable: {error}")))?;
        Ok(Wifi { paths, _lock: lock })
    }

    pub fn save_profile(&self, profile: &ConnectionProfile) -> Result<()> {
        profile
            .canonical_uri()
            .write_private(&self.paths.connection_file())?;
        Ok(())
    }

    pub async fn join(
        &self,
        profile: &ConnectionProfile,
        options: JoinOptions<'_>,
    ) -> Result<RuntimeState> {
        let owner = match owner(self.paths)? {
            Some(uuid) => uuid,
            None => {
                let uuid = Uuid::new_v4();
                Secret::new(uuid.to_string())
                    .write_private(&self.paths.state_dir.join("rust-wifi-owner"))?;
                uuid
            }
        };
        let mut status = RuntimeState {
            mode: "connecting".into(),
            proxy_url: profile.proxy.url(),
            ..RuntimeState::default()
        };
        state::publish(self.paths, &mut status)?;
        let verification = async {
            let nm = NetworkManager::connect().await?;
            let activation = nm
                .activate(
                    profile,
                    owner,
                    options.iface,
                    options.timeout,
                    options.cancel,
                )
                .await?;
            let check = async {
                let iface = verify_link(&nm, owner, profile, options.iface).await?;
                status.connection.set_link(CheckState::Ready);
                fetch_pac_on_interface(profile.proxy, options.timeout, options.cancel, &iface)
                    .await?;
                status.connection.proxy = CheckState::Ready;
                if options.persist {
                    self.save_profile(profile)?;
                }
                Ok::<(), crate::app::Error>(())
            }
            .await;
            if check.is_err()
                && let Some(path) = activation
            {
                nm.rollback(owner, &path).await?;
            }
            check
        }
        .await;
        if let Err(error) = verification {
            if status.connection.link == CheckState::Pending {
                status.connection.set_link(CheckState::Failed);
                status.last_error = "could not verify the managed Wi-Fi link".into();
            } else if status.connection.proxy == CheckState::Pending {
                status.connection.proxy = CheckState::Failed;
                status.last_error = "could not verify the PdaLink PAC".into();
            } else {
                status.last_error = "could not save the imported connection or diagnostics".into();
            }
            status.mode = "degraded".into();
            state::publish(self.paths, &mut status)?;
            return Err(error);
        }
        status.mode = PROXY_READY.into();
        state::publish(self.paths, &mut status)?;
        Ok(status)
    }

    pub async fn leave(&self, iface: Option<&str>) -> Result<()> {
        if let Some(owner) = owner(self.paths)? {
            NetworkManager::connect().await?.leave(owner, iface).await?;
        }
        let mut status = RuntimeState {
            mode: "auto-connect-off".into(),
            ..RuntimeState::default()
        };
        state::publish(self.paths, &mut status)
    }

    pub async fn proxy_test(
        &self,
        profile: &ConnectionProfile,
        url: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<RuntimeState> {
        let nm = NetworkManager::connect().await?;
        let owner =
            owner(self.paths)?.ok_or_else(|| problem("join the imported Wi-Fi network first"))?;
        let result = verify_link(&nm, owner, profile, None).await;
        let mut status = RuntimeState {
            mode: "degraded".into(),
            proxy_url: profile.proxy.url(),
            ..RuntimeState::default()
        };
        let iface = match result {
            Ok(iface) => iface,
            Err(error) => {
                status.connection.set_link(CheckState::Failed);
                status.last_error = "could not verify the managed Wi-Fi link".into();
                state::publish(self.paths, &mut status)?;
                return Err(error);
            }
        };

        status.connection.set_link(CheckState::Ready);
        let state =
            match verified_probe_on_interface(profile.proxy, url, timeout, cancel, &iface).await {
                Ok(state) => state,
                Err(error) => {
                    status.last_error = "proxy probe could not complete".into();
                    state::publish(self.paths, &mut status)?;
                    return Err(error.into());
                }
            };
        if state.ready() {
            status.mode = PROXY_READY.into();
        } else {
            status.last_error = "one or more proxy stages failed".into();
        }
        status.connection = state;
        state::publish(self.paths, &mut status)?;
        Ok(status)
    }
}

pub fn load_profile(paths: &Paths) -> Result<ConnectionProfile> {
    let secret = Secret::read_private(&paths.connection_file())?;
    Ok(parse_connection_uri(secret.expose())?)
}

fn owner(paths: &Paths) -> Result<Option<Uuid>> {
    match Secret::read_private(&paths.state_dir.join("rust-wifi-owner")) {
        Ok(saved) => Ok(Some(Uuid::parse_str(saved.expose())?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub async fn link_status(paths: &Paths, iface: Option<&str>) -> Result<LinkStatus> {
    let nm = NetworkManager::connect().await?;
    let active = match owner(paths)? {
        Some(uuid) => nm.owned_connection(uuid).await?,
        None => None,
    };
    let active = active.filter(|link| iface.is_none_or(|requested| requested == link.iface));
    let name = iface.or_else(|| active.as_ref().map(|link| link.iface.as_str()));
    let p2p = match name {
        Some(name) => supplicant::status(nm.bus(), name).await.ok(),
        None => None,
    };
    Ok(LinkStatus {
        owned: active.is_some(),
        iface: name.map(str::to_owned),
        ssid: active
            .as_ref()
            .map(|link| String::from_utf8_lossy(&link.ssid).into_owned()),
        activated: active.is_some_and(|link| link.activated),
        p2p,
    })
}

async fn verify_link(
    nm: &NetworkManager,
    owner: Uuid,
    profile: &ConnectionProfile,
    iface: Option<&str>,
) -> Result<String> {
    let active = nm.owned_connection(owner).await?;
    let Some(active) = active.filter(|active| {
        active.activated
            && active.ssid == profile.ssid.as_bytes()
            && iface.is_none_or(|requested| requested == active.iface)
    }) else {
        return Err(problem("the imported Wi-Fi network is not active"));
    };
    tokio::time::timeout(Duration::from_secs(3), verify_route(profile, &active.iface)).await??;
    Ok(active.iface)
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
