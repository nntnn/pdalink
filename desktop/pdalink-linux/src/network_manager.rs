use std::{collections::HashMap, time::Duration};

use pdalink_core::{ConnectionProfile, Security, parse_connection_uri};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zbus::{
    Connection, Proxy,
    fdo::DBusProxy,
    names::OwnedUniqueName,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    app::{Result, problem},
    privileged, radio,
};

const NAME: &str = "org.freedesktop.NetworkManager";
const PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const WIFI_DEVICE: u32 = 2;
const PROFILE_ID: &str = "pdalink-rust-wifi";

type Settings<'a> = HashMap<&'static str, HashMap<&'static str, Value<'a>>>;
type ActivationReply = (
    OwnedObjectPath,
    OwnedObjectPath,
    HashMap<String, OwnedValue>,
);

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case")]
enum Operation<'a, P> {
    NativeProfile {
        uuid: &'a str,
        iface: &'a str,
        peer: &'a str,
        permission: &'a str,
        update: Option<&'a str>,
    },
    Activate {
        profile: &'a str,
        device: &'a str,
    },
    Scan {
        device: &'a str,
        ssid: &'a str,
    },
    Managed {
        uuid: &'a str,
        permission: &'a str,
        device: &'a str,
        ap: &'a str,
        uri: P,
    },
    Deactivate {
        path: &'a str,
    },
    Delete {
        path: &'a str,
    },
}

pub struct NetworkManager {
    bus: Connection,
    server: OwnedUniqueName,
}

pub struct ActiveConnection {
    pub device_iface: String,
    pub ip_iface: String,
    pub ssid: Vec<u8>,
    pub bssid: Option<String>,
    pub activated: bool,
    pub peer: Option<String>,
}

pub struct AccessPoint {
    pub path: OwnedObjectPath,
    pub bssid: String,
}

impl NetworkManager {
    pub async fn connect() -> Result<Self> {
        let bus = zbus::connection::Builder::system()?
            .method_timeout(Duration::from_secs(5))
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
        let paths: Vec<OwnedObjectPath> = self
            .manager()
            .await?
            .get_property("ActiveConnections")
            .await?;
        let expected = uuid.to_string();
        for path in paths {
            let active = self.proxy(path.as_str(), ACTIVE).await?;
            let id: String = match active.get_property("Uuid").await {
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject" =>
                {
                    continue;
                }
                result => result?,
            };
            if id == expected {
                let name: String = active.get_property("Id").await?;
                if name != PROFILE_ID {
                    return Err(problem(
                        "the saved Wi-Fi UUID belongs to a different connection",
                    ));
                }
                return Ok(Some(path));
            }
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
        let device_iface: String = device.get_property("Interface").await?;
        let ip_iface = device.get_property("IpInterface").await?;
        let mut ssid = Vec::new();
        let mut bssid = None;
        let mut peer = None;
        if state == 2 {
            if device_iface.starts_with("p2p-dev-") {
                let profile_path: OwnedObjectPath = active.get_property("Connection").await?;
                let profile = self.read_profile(&profile_path).await?;
                peer = get_peer(&profile);
            } else {
                let ap_path: OwnedObjectPath = self
                    .proxy(device_path.as_str(), WIRELESS)
                    .await?
                    .get_property("ActiveAccessPoint")
                    .await?;
                if ap_path.as_str() != "/" {
                    let ap = self.proxy(ap_path.as_str(), ACCESS_POINT).await?;
                    ssid = ap.get_property("Ssid").await?;
                    bssid = radio::mac(&ap.get_property::<String>("HwAddress").await?);
                }
            }
        }
        Ok(Some(ActiveConnection {
            device_iface,
            ip_iface,
            ssid,
            bssid,
            activated: state == 2,
            peer,
        }))
    }

    pub async fn select_interface(&self, requested_iface: Option<&str>) -> Result<String> {
        let paths: Vec<OwnedObjectPath> = self.manager().await?.call("GetDevices", &()).await?;
        let requested_iface =
            requested_iface.map(|iface| iface.strip_prefix("p2p-dev-").unwrap_or(iface));
        let mut devices = Vec::new();
        for path in paths {
            let device = self.proxy(path.as_str(), DEVICE).await?;
            let device_type: u32 = device.get_property("DeviceType").await?;
            let managed: bool = device.get_property("Managed").await?;
            if device_type != WIFI_DEVICE || !managed {
                continue;
            }
            let iface: String = device.get_property("Interface").await?;
            if requested_iface.is_none_or(|requested| iface == requested) {
                devices.push(iface);
            }
        }
        match devices.as_slice() {
            [iface] => Ok(iface.clone()),
            [] => Err(problem("the managed Wi-Fi interface is unavailable")),
            _ => Err(problem(
                "multiple managed Wi-Fi interfaces are available; choose one with --iface",
            )),
        }
    }

    pub async fn device(&self, iface: &str) -> Result<OwnedObjectPath> {
        let paths: Vec<OwnedObjectPath> = self.manager().await?.call("GetDevices", &()).await?;
        for path in paths {
            let device = self.proxy(path.as_str(), DEVICE).await?;
            let name: String = device.get_property("Interface").await?;
            if name == iface {
                return Ok(path);
            }
        }
        Err(problem(format!(
            "NetworkManager Wi-Fi device {iface} is unavailable"
        )))
    }

    pub async fn device_state(&self, path: &OwnedObjectPath) -> Result<u32> {
        Ok(self
            .proxy(path.as_str(), DEVICE)
            .await?
            .get_property("State")
            .await?)
    }

    pub async fn device_changes(
        &self,
        path: &OwnedObjectPath,
    ) -> Result<zbus::proxy::SignalStream<'static>> {
        Ok(self
            .proxy(path.as_str(), DEVICE)
            .await?
            .receive_signal("StateChanged")
            .await?)
    }

    pub async fn active_uuid(&self, path: &OwnedObjectPath) -> Result<Option<Uuid>> {
        let active: OwnedObjectPath = self
            .proxy(path.as_str(), DEVICE)
            .await?
            .get_property("ActiveConnection")
            .await?;
        if active.as_str() == "/" {
            return Ok(None);
        }
        let uuid: String = self
            .proxy(active.as_str(), ACTIVE)
            .await?
            .get_property("Uuid")
            .await?;
        Ok(Some(Uuid::parse_str(&uuid)?))
    }

    async fn profile_path(&self, uuid: Uuid) -> Result<Option<OwnedObjectPath>> {
        let reply = self
            .proxy(SETTINGS_PATH, SETTINGS)
            .await?
            .call("GetConnectionByUuid", &(uuid.to_string(),))
            .await;
        match reply {
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.NetworkManager.Settings.InvalidConnection"
                        | "org.freedesktop.NetworkManager.Settings.ConnectionNotFound"
                        | "org.freedesktop.NetworkManager.UnknownConnection"
                ) =>
            {
                Ok(None)
            }
            result => Ok(Some(result?)),
        }
    }

    async fn read_profile(
        &self,
        path: &OwnedObjectPath,
    ) -> Result<HashMap<String, HashMap<String, OwnedValue>>> {
        Ok(self
            .proxy(path.as_str(), PROFILE)
            .await?
            .call("GetSettings", &())
            .await?)
    }

    async fn owned_profile_path(&self, uuid: Uuid) -> Result<Option<OwnedObjectPath>> {
        let Some(path) = self.profile_path(uuid).await? else {
            return Ok(None);
        };
        let profile = self.read_profile(&path).await?;
        let id = profile
            .get("connection")
            .and_then(|fields| fields.get("id"))
            .and_then(|value| <&str>::try_from(value).ok());
        if id != Some(PROFILE_ID) {
            return Err(problem(
                "the saved Wi-Fi UUID belongs to a different profile",
            ));
        }
        Ok(Some(path))
    }

    async fn execute<P: AsRef<str>>(
        &self,
        request: &Operation<'_, P>,
    ) -> zbus::Result<OwnedObjectPath> {
        match request {
            Operation::NativeProfile {
                uuid,
                iface,
                peer,
                permission,
                update,
            } => {
                let settings = native_settings(uuid, iface, peer, permission);
                let flags_in_memory = 2u32;
                let extras = HashMap::<&str, Value<'_>>::new();
                if let Some(path) = update {
                    self.proxy(path, PROFILE)
                        .await?
                        .call::<_, _, HashMap<String, OwnedValue>>(
                            "Update2",
                            &(settings, flags_in_memory, extras),
                        )
                        .await?;
                    return Ok(ObjectPath::try_from(*path)?.into());
                }
                let (path, _): (OwnedObjectPath, HashMap<String, OwnedValue>) = self
                    .proxy(SETTINGS_PATH, SETTINGS)
                    .await?
                    .call("AddConnection2", &(settings, flags_in_memory, extras))
                    .await?;
                Ok(path)
            }
            Operation::Activate { profile, device } => {
                self.manager()
                    .await?
                    .call(
                        "ActivateConnection",
                        &(
                            ObjectPath::try_from(*profile)?,
                            ObjectPath::try_from(*device)?,
                            ObjectPath::try_from("/")?,
                        ),
                    )
                    .await
            }
            Operation::Scan { device, ssid } => {
                let options = HashMap::from([("ssids", Value::from(vec![ssid.as_bytes()]))]);
                self.proxy(device, WIRELESS)
                    .await?
                    .call::<_, _, ()>("RequestScan", &(options,))
                    .await?;
                Ok(ObjectPath::try_from("/")?.into())
            }
            Operation::Managed {
                uuid,
                permission,
                device,
                ap,
                uri,
            } => {
                let profile = parse_connection_uri(uri.as_ref())
                    .map_err(|_| zbus::Error::Failure("invalid saved connection URI".into()))?;
                let settings = managed_settings(&profile, uuid, permission);
                let options = HashMap::from([("persist", Value::from("volatile"))]);
                let (_, path, _): ActivationReply = self
                    .manager()
                    .await?
                    .call(
                        "AddAndActivateConnection2",
                        &(
                            settings,
                            ObjectPath::try_from(*device)?,
                            ObjectPath::try_from(*ap)?,
                            options,
                        ),
                    )
                    .await?;
                Ok(path)
            }
            Operation::Deactivate { path } => {
                self.manager()
                    .await?
                    .call::<_, _, ()>("DeactivateConnection", &(ObjectPath::try_from(*path)?,))
                    .await?;
                Ok(ObjectPath::try_from("/")?.into())
            }
            Operation::Delete { path } => {
                self.proxy(path, PROFILE)
                    .await?
                    .call::<_, _, ()>("Delete", &())
                    .await?;
                Ok(ObjectPath::try_from("/")?.into())
            }
        }
    }

    async fn operation(&self, request: Operation<'_, &str>) -> Result<OwnedObjectPath> {
        match self.execute(&request).await {
            Ok(path) => Ok(path),
            Err(error)
                if privileged::permission_error(&error) && uzers::get_effective_uid() != 0 =>
            {
                let path: String = privileged::request("nm-operation", &request).await?;
                Ok(ObjectPath::try_from(path)?.into())
            }
            Err(zbus::Error::MethodError(name, _, _)) => Err(problem(format!(
                "NetworkManager rejected the operation ({name})"
            ))),
            Err(_) => Err(problem("the NetworkManager operation could not complete")),
        }
    }

    pub async fn native_profile(
        &self,
        owner: Uuid,
        iface: &str,
        peer: &str,
    ) -> Result<OwnedObjectPath> {
        let uuid = owner.to_string();
        let permission = permission()?;
        let existing = self.owned_profile_path(owner).await?;
        if let Some(path) = &existing {
            let saved = self.read_profile(path).await?;
            if get_peer(&saved).as_deref() != Some(peer) {
                return Err(problem(
                    "the NetworkManager profile does not match the registered group owner",
                ));
            }
            let enabled = saved
                .get("connection")
                .and_then(|fields| fields.get("autoconnect"))
                .and_then(|value| bool::try_from(value).ok());
            if enabled == Some(false) {
                return Ok(path.clone());
            }
        }
        self.operation(Operation::NativeProfile {
            uuid: &uuid,
            iface,
            peer,
            permission: &permission,
            update: existing.as_ref().map(|path| path.as_str()),
        })
        .await
    }

    pub async fn activate_native(
        &self,
        profile: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<()> {
        self.activate_profile(profile, device).await?;
        Ok(())
    }

    async fn activate_profile(
        &self,
        profile: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<()> {
        self.operation(Operation::Activate {
            profile: profile.as_str(),
            device: device.as_str(),
        })
        .await?;
        Ok(())
    }

    pub async fn find_access_point(
        &self,
        device: &OwnedObjectPath,
        ssid: &str,
        bssid: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<AccessPoint> {
        let radio = self.proxy(device.as_str(), WIRELESS).await?;
        let before: i64 = radio.get_property("LastScan").await?;
        let scan = async {
            // An existing scan may be running. Accept only refreshed entries.
            let _ = self
                .operation(Operation::Scan {
                    device: device.as_str(),
                    ssid,
                })
                .await;
            loop {
                let scanned: i64 = radio.get_property("LastScan").await?;
                if scanned > before {
                    break Ok::<i64, crate::app::Error>(scanned);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let scanned = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
            result = tokio::time::timeout(Duration::from_secs(8), scan) => {
                result.map_err(|_| problem("Wi-Fi Direct discovery failed: no fresh NetworkManager scan"))??
            }
        };
        let paths: Vec<OwnedObjectPath> = radio.call("GetAllAccessPoints", &()).await?;
        let mut candidates = Vec::new();
        for path in paths {
            let ap = self.proxy(path.as_str(), ACCESS_POINT).await?;
            let name: Vec<u8> = ap.get_property("Ssid").await?;
            let seen: i32 = ap.get_property("LastSeen").await?;
            let mac: String = ap.get_property("HwAddress").await?;
            if name != ssid.as_bytes() || i64::from(seen) < scanned / 1000 - 2 {
                continue;
            }
            if let Some(mac) = radio::mac(&mac).filter(|mac| bssid.is_none_or(|bssid| bssid == mac))
            {
                candidates.push(AccessPoint {
                    path: path.clone(),
                    bssid: mac,
                });
            }
        }
        match candidates.len() {
            0 => Err(problem(
                "Wi-Fi Direct discovery did not find the registered group",
            )),
            1 => Ok(candidates.remove(0)),
            _ => Err(problem(
                "more than one access point is advertising the registered SSID",
            )),
        }
    }

    pub async fn activate_managed(
        &self,
        profile: &ConnectionProfile,
        owner: Uuid,
        device: &OwnedObjectPath,
        ap: &AccessPoint,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(problem("Wi-Fi join cancelled"));
        }
        let permission = permission()?;
        let uuid = owner.to_string();
        let uri = profile.canonical_uri();
        let path = self
            .operation(Operation::Managed {
                uuid: &uuid,
                permission: &permission,
                device: device.as_str(),
                ap: ap.path.as_str(),
                uri: uri.expose(),
            })
            .await?;
        let progress = async {
            loop {
                let active = self.proxy(path.as_str(), ACTIVE).await?;
                match active.get_property::<u32>("State").await {
                    Ok(2) => return Ok(()),
                    Ok(0 | 1) => tokio::time::sleep(Duration::from_millis(200)).await,
                    _ => return Err(self.managed_failure(device).await),
                }
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
            result = tokio::time::timeout(timeout, progress) => {
                match result {
                    Ok(result) => result,
                    Err(_) => Err(self.managed_failure(device).await),
                }
            }
        }
    }

    async fn managed_failure(&self, path: &OwnedObjectPath) -> crate::app::Error {
        let reason = async {
            self.proxy(path.as_str(), DEVICE)
                .await?
                .get_property::<(u32, u32)>("StateReason")
                .await
        }
        .await
        .unwrap_or_default()
        .1;
        match reason {
            5 | 6 | 15..=17 => problem("Wi-Fi Direct DHCP/IP address assignment failed"),
            7..=11 => problem("managed Wi-Fi Direct key negotiation failed"),
            _ => problem("NetworkManager could not activate the managed Wi-Fi profile"),
        }
    }

    pub async fn deactivate_owned(&self, owner: Uuid) -> Result<()> {
        if let Some(path) = self.owned_path(owner).await? {
            self.operation(Operation::Deactivate {
                path: path.as_str(),
            })
            .await?;
        }
        Ok(())
    }

    pub async fn delete_owned(&self, owner: Uuid) -> Result<()> {
        if let Some(path) = self.owned_profile_path(owner).await? {
            self.operation(Operation::Delete {
                path: path.as_str(),
            })
            .await?;
        }
        Ok(())
    }

    pub async fn restore_previous(
        &self,
        owner: Uuid,
        previous: Uuid,
        device: &OwnedObjectPath,
    ) -> Result<bool> {
        let active = self.active_uuid(device).await?;
        if active.is_some_and(|active| active != owner) {
            return Ok(false);
        }
        let saved = self
            .profile_path(previous)
            .await?
            .ok_or_else(|| problem("the previous Wi-Fi profile is unavailable"))?;
        self.activate_profile(&saved, device).await?;
        Ok(true)
    }
}

pub async fn authorized_operation() -> Result<()> {
    use std::io::{self, Read};
    let mut raw = zeroize::Zeroizing::new(Vec::new());
    if uzers::get_effective_uid() != 0 {
        return Err(problem(
            "the NetworkManager helper requires system D-Bus authorization",
        ));
    }
    io::stdin().lock().take(8193).read_to_end(&mut raw)?;
    if raw.len() > 8192 {
        return Err(problem("the NetworkManager request is too long"));
    }
    let request: Operation<'_, privileged::PrivateString> =
        serde_json::from_slice(&raw).map_err(|_| problem("invalid NetworkManager request"))?;
    let nm = NetworkManager::connect().await?;
    let result = nm
        .execute(&request)
        .await
        .map_err(|_| problem("NetworkManager rejected the operation"))?;
    privileged::respond(&result.as_str())
}

fn get_peer(profile: &HashMap<String, HashMap<String, OwnedValue>>) -> Option<String> {
    let value = profile.get("wifi-p2p")?.get("peer")?;
    if let Ok(value) = <&str>::try_from(value) {
        return radio::mac(value);
    }
    let bytes = Vec::<u8>::try_from(value.try_clone().ok()?).ok()?;
    let mac = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    radio::mac(&mac)
}

fn permission() -> Result<String> {
    let user = uzers::get_user_by_uid(uzers::get_effective_uid())
        .ok_or_else(|| problem("could not resolve the current user for NetworkManager"))?;
    Ok(format!("user:{}:", user.name().to_string_lossy()))
}

fn ip_settings<'a>() -> Settings<'a> {
    HashMap::from([
        (
            "ipv4",
            HashMap::from([
                ("method", Value::from("auto")),
                ("never-default", Value::from(true)),
                ("ignore-auto-routes", Value::from(true)),
                ("ignore-auto-dns", Value::from(true)),
                ("may-fail", Value::from(false)),
            ]),
        ),
        ("ipv6", HashMap::from([("method", Value::from("disabled"))])),
    ])
}

fn connection_settings<'a>(
    uuid: &'a str,
    permission: &'a str,
    kind: &'static str,
    automatic: bool,
) -> HashMap<&'static str, Value<'a>> {
    HashMap::from([
        ("id", Value::from(PROFILE_ID)),
        ("uuid", Value::from(uuid)),
        ("type", Value::from(kind)),
        ("autoconnect", Value::from(automatic)),
        ("permissions", Value::from(vec![permission])),
    ])
}

fn native_settings<'a>(
    uuid: &'a str,
    iface: &'a str,
    peer: &'a str,
    permission: &'a str,
) -> Settings<'a> {
    let mut settings = ip_settings();
    let mut connection = connection_settings(uuid, permission, "wifi-p2p", false);
    connection.insert("interface-name", Value::from(iface));
    settings.insert("connection", connection);
    settings.insert(
        "wifi-p2p",
        HashMap::from([
            ("peer", Value::from(peer)),
            ("wps-method", Value::from(4u32)),
        ]),
    );
    settings
}

fn managed_settings<'a>(
    profile: &'a ConnectionProfile,
    uuid: &'a str,
    permission: &'a str,
) -> Settings<'a> {
    let mut settings = ip_settings();
    settings.insert(
        "connection",
        connection_settings(uuid, permission, "802-11-wireless", false),
    );
    settings.insert(
        "802-11-wireless",
        HashMap::from([
            ("mode", Value::from("infrastructure")),
            ("ssid", Value::from(profile.ssid.as_bytes())),
            ("assigned-mac-address", Value::from("permanent")),
        ]),
    );
    let key_management = match profile.security {
        Security::Wpa3 => "sae",
        Security::Wpa2 | Security::Transition => "wpa-psk",
    };
    settings.insert(
        "802-11-wireless-security",
        HashMap::from([
            ("key-mgmt", Value::from(key_management)),
            ("psk", Value::from(profile.password.expose())),
        ]),
    );
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdalink_core::parse_connection_uri;

    #[test]
    fn profiles_do_not_claim_host_routes_or_dns() {
        let profile = parse_connection_uri(
            "pdalink://connect?v=1&transport=wifi-direct&ssid=Fixture&security=wpa2-psk&password=fixture-only&proxy=http%3A%2F%2F192.168.49.1%3A8001",
        ).unwrap();
        let uuid = "00000000-0000-4000-8000-000000000001";
        let managed = managed_settings(&profile, uuid, "user:fixture:");
        let native = native_settings(uuid, "p2p-dev-wlan0", "00:11:22:33:44:55", "user:fixture:");
        assert_eq!(managed["connection"]["autoconnect"], Value::from(false));
        assert_eq!(native["connection"]["autoconnect"], Value::from(false));
        assert_eq!(native["wifi-p2p"]["peer"], Value::from("00:11:22:33:44:55"));
        assert!(!native.contains_key("802-11-wireless-security"));
        for settings in [managed, native] {
            assert_eq!(settings["ipv4"]["never-default"], Value::from(true));
            assert_eq!(settings["ipv4"]["ignore-auto-routes"], Value::from(true));
            assert_eq!(settings["ipv4"]["ignore-auto-dns"], Value::from(true));
            assert_eq!(settings["ipv6"]["method"], Value::from("disabled"));
        }
    }
}
