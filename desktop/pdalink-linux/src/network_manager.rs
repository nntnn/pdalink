use std::{collections::HashMap, time::Duration};

use pdalink_core::{ConnectionProfile, Security};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zbus::{
    Connection, Proxy,
    fdo::DBusProxy,
    names::OwnedUniqueName,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

use crate::app::{Result, problem};

const NAME: &str = "org.freedesktop.NetworkManager";
const PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const WIFI_DEVICE: u32 = 2;
const DISCONNECTED: u32 = 30;
const ACTIVATED: u32 = 2;
const DEACTIVATING: u32 = 3;
const PROFILE_ID: &str = "pdalink-rust-wifi";

type Settings<'a> = HashMap<&'static str, HashMap<&'static str, Value<'a>>>;
type ActivationReply = (
    OwnedObjectPath,
    OwnedObjectPath,
    HashMap<String, OwnedValue>,
);

pub struct NetworkManager {
    bus: Connection,
    server: OwnedUniqueName,
}

#[derive(Debug)]
pub struct ActiveConnection {
    pub iface: String,
    pub ssid: Vec<u8>,
    pub activated: bool,
}

impl NetworkManager {
    pub async fn connect() -> Result<Self> {
        let bus = zbus::connection::Builder::system()?
            .method_timeout(Duration::from_secs(8))
            .build()
            .await?;
        let server = DBusProxy::new(&bus)
            .await?
            .get_name_owner(NAME.try_into()?)
            .await?;
        Ok(Self { bus, server })
    }

    pub fn bus(&self) -> &Connection {
        &self.bus
    }

    async fn manager(&self) -> zbus::Result<Proxy<'_>> {
        self.proxy(PATH, NAME).await
    }

    async fn proxy<'a>(
        &'a self,
        path: &'a str,
        interface: &'static str,
    ) -> zbus::Result<Proxy<'a>> {
        Proxy::new(&self.bus, self.server.as_str(), path, interface).await
    }

    async fn owned_path(&self, uuid: Uuid) -> Result<Option<OwnedObjectPath>> {
        let manager = self.manager().await?;
        let paths: Vec<OwnedObjectPath> = manager.get_property("ActiveConnections").await?;
        let expected_uuid = uuid.to_string();
        for path in paths {
            let active = self.proxy(path.as_str(), ACTIVE).await?;
            let active_uuid: String = match active.get_property("Uuid").await {
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject" =>
                {
                    continue;
                }
                result => result?,
            };
            if active_uuid != expected_uuid {
                continue;
            }
            let id: String = active.get_property("Id").await?;
            if id != PROFILE_ID {
                return Err(problem(
                    "the saved Wi-Fi profile belongs to a different connection",
                ));
            }
            drop(active);
            return Ok(Some(path));
        }
        Ok(None)
    }

    async fn active_device(&self, active: &Proxy<'_>) -> Result<OwnedObjectPath> {
        let mut devices: Vec<OwnedObjectPath> = active.get_property("Devices").await?;
        if devices.len() != 1 {
            return Err(problem(
                "the Rust Wi-Fi profile has an unexpected device list",
            ));
        }
        Ok(devices.remove(0))
    }

    pub async fn owned_connection(&self, uuid: Uuid) -> Result<Option<ActiveConnection>> {
        let Some(path) = self.owned_path(uuid).await? else {
            return Ok(None);
        };
        let active = self.proxy(path.as_str(), ACTIVE).await?;
        let state: u32 = active.get_property("State").await?;
        let device_path = self.active_device(&active).await?;
        let device = self.proxy(device_path.as_str(), DEVICE).await?;
        let iface = device.get_property("Interface").await?;
        let mut ssid = Vec::new();
        if state == ACTIVATED {
            let ap_path: OwnedObjectPath = self
                .proxy(device_path.as_str(), WIRELESS)
                .await?
                .get_property("ActiveAccessPoint")
                .await?;
            if ap_path.as_str() != "/" {
                ssid = self
                    .proxy(ap_path.as_str(), ACCESS_POINT)
                    .await?
                    .get_property("Ssid")
                    .await?;
            }
        }
        Ok(Some(ActiveConnection {
            iface,
            ssid,
            activated: state == ACTIVATED,
        }))
    }

    async fn select_device(&self, requested_iface: Option<&str>) -> Result<OwnedObjectPath> {
        let paths: Vec<OwnedObjectPath> = self.manager().await?.call("GetDevices", &()).await?;
        let mut devices = Vec::new();
        for path in paths {
            let device = self.proxy(path.as_str(), DEVICE).await?;
            let device_type: u32 = device.get_property("DeviceType").await?;
            let managed: bool = device.get_property("Managed").await?;
            if device_type != WIFI_DEVICE || !managed {
                continue;
            }
            let iface: String = device.get_property("Interface").await?;
            let state: u32 = device.get_property("State").await?;
            let selected = match requested_iface {
                Some(requested) => iface == requested,
                None => state == DISCONNECTED,
            };
            if selected {
                drop(device);
                devices.push(path);
            }
        }

        match devices.as_slice() {
            [device] => Ok(device.clone()),
            [] if requested_iface.is_some() => Err(problem(
                "the requested managed Wi-Fi interface is unavailable",
            )),
            [] => Err(problem(
                "no idle managed Wi-Fi interface is available; use --iface to select a station interface",
            )),
            _ => Err(problem(
                "multiple managed Wi-Fi interfaces are available; choose one with --iface",
            )),
        }
    }

    pub async fn activate(
        &self,
        profile: &ConnectionProfile,
        owner: Uuid,
        requested_iface: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Option<OwnedObjectPath>> {
        if let Some(active) = self.owned_connection(owner).await? {
            if active.activated
                && active.ssid == profile.ssid.as_bytes()
                && requested_iface.is_none_or(|requested| requested == active.iface)
            {
                return Ok(None);
            }
            return Err(problem(
                "leave the current Rust Wi-Fi connection before joining another",
            ));
        }

        let device = self.select_device(requested_iface).await?;
        let username = uzers::get_user_by_uid(uzers::get_effective_uid())
            .ok_or_else(|| problem("could not resolve the current user for NetworkManager"))?;
        let permission = format!("user:{}:", username.name().to_string_lossy());
        let uuid = owner.to_string();
        let settings = settings(profile, &uuid, &permission);
        let options = HashMap::from([("persist", Value::from("volatile"))]);

        if cancel.is_cancelled() {
            return Err(problem("Wi-Fi join cancelled"));
        }
        let manager = self.manager().await?;
        // NetworkManager errors may include fields from the submitted profile.
        let reply: zbus::Result<ActivationReply> = manager
            .call(
                "AddAndActivateConnection2",
                &(settings, device, ObjectPath::try_from("/")?, options),
            )
            .await;
        let (_, path, _) = match reply {
            Ok(reply) => reply,
            Err(_) => {
                self.leave(owner, None).await?;
                return Err(problem("NetworkManager did not confirm Wi-Fi activation"));
            }
        };

        if let Err(error) = self.wait_for_activation(&path, timeout, cancel).await {
            self.rollback(owner, &path).await?;
            return Err(error);
        }
        Ok(Some(path))
    }

    pub async fn rollback(&self, owner: Uuid, path: &OwnedObjectPath) -> Result<()> {
        if self.owned_path(owner).await?.as_ref() == Some(path) {
            self.deactivate(path).await?;
        }
        Ok(())
    }

    async fn wait_for_activation(
        &self,
        path: &OwnedObjectPath,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let wait = async {
            loop {
                let active = self.proxy(path.as_str(), ACTIVE).await?;
                let state: u32 = active.get_property("State").await?;
                match state {
                    ACTIVATED => return Ok(()),
                    state if state >= DEACTIVATING => {
                        return Err(problem(
                            "NetworkManager could not activate the Wi-Fi profile",
                        ));
                    }
                    _ => tokio::time::sleep(Duration::from_millis(250)).await,
                }
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
            result = tokio::time::timeout(timeout, wait) => {
                result.unwrap_or_else(|_| Err(problem("Wi-Fi activation timed out")))
            }
        }
    }

    pub async fn leave(&self, owner: Uuid, iface: Option<&str>) -> Result<()> {
        let Some(path) = self.owned_path(owner).await? else {
            return Ok(());
        };
        if let Some(requested) = iface {
            let active = self.proxy(path.as_str(), ACTIVE).await?;
            let device = self.active_device(&active).await?;
            let actual: String = self
                .proxy(device.as_str(), DEVICE)
                .await?
                .get_property("Interface")
                .await?;
            if actual != requested {
                return Err(problem(
                    "the Rust Wi-Fi connection is on a different interface",
                ));
            }
        }
        self.deactivate(&path).await
    }

    async fn deactivate(&self, path: &OwnedObjectPath) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, ()>("DeactivateConnection", &(path,))
            .await?;
        Ok(())
    }
}

fn settings<'a>(
    profile: &'a ConnectionProfile,
    uuid: &'a str,
    permission: &'a str,
) -> Settings<'a> {
    let connection = HashMap::from([
        ("id", Value::from(PROFILE_ID)),
        ("uuid", Value::from(uuid)),
        ("type", Value::from("802-11-wireless")),
        ("autoconnect", Value::from(false)),
        ("permissions", Value::from(vec![permission])),
    ]);
    let wireless = HashMap::from([
        ("mode", Value::from("infrastructure")),
        ("ssid", Value::from(profile.ssid.as_bytes())),
        ("assigned-mac-address", Value::from("permanent")),
    ]);
    let key_management = match profile.security {
        Security::Wpa3 => "sae",
        Security::Wpa2 | Security::Transition => "wpa-psk",
    };
    let security = HashMap::from([
        ("key-mgmt", Value::from(key_management)),
        ("psk", Value::from(profile.password.expose())),
    ]);
    let ipv4 = HashMap::from([
        ("method", Value::from("auto")),
        ("never-default", Value::from(true)),
        ("ignore-auto-routes", Value::from(true)),
        ("ignore-auto-dns", Value::from(true)),
        ("may-fail", Value::from(false)),
    ]);
    let ipv6 = HashMap::from([("method", Value::from("disabled"))]);

    HashMap::from([
        ("connection", connection),
        ("802-11-wireless", wireless),
        ("802-11-wireless-security", security),
        ("ipv4", ipv4),
        ("ipv6", ipv6),
    ])
}

#[cfg(test)]
mod tests {
    use pdalink_core::parse_connection_uri;

    use super::*;

    #[test]
    fn profile_does_not_claim_the_hosts_routes_or_dns() {
        let profile = parse_connection_uri(
            "pdalink://connect?v=1&transport=wifi-direct&ssid=Fixture&security=wpa2-psk&password=fixture-only&proxy=http%3A%2F%2F192.168.49.1%3A8001",
        )
        .unwrap();
        let settings = settings(
            &profile,
            "00000000-0000-4000-8000-000000000001",
            "user:fixture:",
        );

        assert_eq!(settings["connection"]["autoconnect"], Value::from(false));
        assert_eq!(settings["ipv4"]["never-default"], Value::from(true));
        assert_eq!(settings["ipv4"]["ignore-auto-routes"], Value::from(true));
        assert_eq!(settings["ipv4"]["ignore-auto-dns"], Value::from(true));
        assert_eq!(settings["ipv6"]["method"], Value::from("disabled"));
    }
}
