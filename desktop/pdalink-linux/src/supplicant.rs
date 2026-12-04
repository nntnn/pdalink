use serde::Serialize;
use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

const NAME: &str = "fi.w1.wpa_supplicant1";
const PATH: &str = "/fi/w1/wpa_supplicant1";
const P2P_DEVICE: &str = "fi.w1.wpa_supplicant1.Interface.P2PDevice";

#[derive(Serialize)]
pub struct P2pStatus {
    pub peer_count: usize,
    pub group_present: bool,
}

pub async fn status(bus: &Connection, iface: &str) -> zbus::Result<P2pStatus> {
    let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
    let path: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
    let device = Proxy::new(bus, NAME, path.as_str(), P2P_DEVICE).await?;
    let peers: Vec<OwnedObjectPath> = device.get_property("Peers").await?;
    let group: OwnedObjectPath = device.get_property("Group").await?;
    Ok(P2pStatus {
        peer_count: peers.len(),
        group_present: group.as_str() != "/",
    })
}

use std::{collections::HashMap, time::Duration};

use serde::Deserialize;
use zbus::zvariant::{ObjectPath, Value};

use crate::{
    app::{Result, problem},
    privileged,
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case")]
enum Operation<P> {
    Prepare {
        iface: String,
        ssid: String,
        peer: String,
        password: P,
    },
    Join {
        iface: String,
        group: OwnedObjectPath,
        frequency: i32,
    },
    Remove {
        iface: String,
        group: OwnedObjectPath,
    },
}

async fn execute<P: AsRef<str>>(
    bus: &Connection,
    operation: &Operation<P>,
) -> zbus::Result<String> {
    let iface = match operation {
        Operation::Prepare { iface, .. }
        | Operation::Join { iface, .. }
        | Operation::Remove { iface, .. } => iface,
    };
    let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
    let path: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
    let device = Proxy::new(bus, NAME, path.as_str(), P2P_DEVICE).await?;
    match operation {
        Operation::Prepare {
            ssid,
            peer,
            password,
            ..
        } => {
            let settings = HashMap::from([
                ("mode", Value::from(0i32)),
                ("bssid", Value::from(peer.as_str())),
                ("ssid", Value::from(ssid.as_str())),
                ("psk", Value::from(password.as_ref())),
            ]);
            let path: OwnedObjectPath = device.call("AddPersistentGroup", &(settings,)).await?;
            Ok(path.to_string())
        }
        Operation::Join {
            group, frequency, ..
        } => {
            let path: &ObjectPath<'_> = group;
            let options = HashMap::from([
                ("persistent_group_object", Value::from(path)),
                ("frequency", Value::from(*frequency)),
            ]);
            device.call::<_, _, ()>("GroupAdd", &(options,)).await?;
            Ok(String::new())
        }
        Operation::Remove { group, .. } => {
            device
                .call::<_, _, ()>("RemovePersistentGroup", &(group,))
                .await?;
            Ok(String::new())
        }
    }
}

async fn operation(bus: &Connection, request: &Operation<&str>) -> Result<String> {
    match execute(bus, request).await {
        Ok(output) => Ok(output),
        Err(error) if privileged::permission_error(&error) && uzers::get_effective_uid() != 0 => {
            privileged::request("wpa-operation", request).await
        }
        // A method error can echo the PSK, so only disclose its name.
        Err(zbus::Error::MethodError(name, _, _)) => {
            Err(problem(format!("Wi-Fi key negotiation failed ({name})")))
        }
        Err(_) => Err(problem(
            "Wi-Fi key negotiation could not reach wpa_supplicant",
        )),
    }
}

pub async fn prepare(
    bus: &Connection,
    iface: &str,
    ssid: &str,
    peer: &str,
    password: &str,
) -> Result<OwnedObjectPath> {
    let path = operation(
        bus,
        &Operation::Prepare {
            iface: iface.into(),
            ssid: ssid.into(),
            peer: peer.into(),
            password,
        },
    )
    .await?;
    let valid = path
        .strip_prefix("/fi/w1/wpa_supplicant1/Interfaces/")
        .and_then(|rest| rest.split_once("/PersistentGroups/"))
        .is_some_and(|(interface, group)| {
            interface.parse::<u32>().is_ok() && group.parse::<u32>().is_ok()
        });
    if !valid {
        return Err(problem(
            "wpa_supplicant returned an invalid persistent group path",
        ));
    }
    Ok(ObjectPath::try_from(path)?.into())
}

pub async fn join(
    bus: &Connection,
    iface: &str,
    group: &OwnedObjectPath,
    frequency: i32,
) -> Result<()> {
    operation(
        bus,
        &Operation::Join {
            iface: iface.into(),
            group: group.clone(),
            frequency,
        },
    )
    .await?;
    Ok(())
}

pub async fn remove(bus: &Connection, iface: &str, group: OwnedObjectPath) -> Result<()> {
    operation(
        bus,
        &Operation::Remove {
            iface: iface.into(),
            group,
        },
    )
    .await?;
    Ok(())
}

pub async fn authorized_operation() -> Result<()> {
    let request: Operation<privileged::PrivateString> = privileged::read()?;
    let bus = zbus::connection::Builder::system()?
        .method_timeout(Duration::from_secs(4))
        .build()
        .await?;
    let response = execute(&bus, &request)
        .await
        .map_err(|_| problem("wpa_supplicant rejected the request"))?;
    privileged::respond(&response)
}
