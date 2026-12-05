use serde::Serialize;
use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

const NAME: &str = "fi.w1.wpa_supplicant1";
const PATH: &str = "/fi/w1/wpa_supplicant1";
const P2P_DEVICE: &str = "fi.w1.wpa_supplicant1.Interface.P2PDevice";
const INTERFACE: &str = "fi.w1.wpa_supplicant1.Interface";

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

use std::{
    collections::{HashMap, HashSet},
    future::pending,
    time::Duration,
};

use futures_util::StreamExt;
use zbus::{MatchRule, MessageStream, message::Type, proxy::SignalStream, zvariant::OwnedValue};

use serde::Deserialize;
use zbus::zvariant::{ObjectPath, Value};

use crate::{
    app::{Result, problem},
    privileged,
};

pub struct DiscoverySignals {
    peers: SignalStream<'static>,
    bsses: SignalStream<'static>,
    peer_path: String,
}

impl DiscoverySignals {
    pub async fn subscribe(bus: &Connection, iface: &str, go_address: &str) -> zbus::Result<Self> {
        let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
        let path: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
        let peer_path = format!("{path}/Peers/{}", go_address.replace(':', ""));
        let device = Proxy::new(bus, NAME, path.as_str(), P2P_DEVICE).await?;
        let interface = Proxy::new(bus, NAME, path.as_str(), INTERFACE).await?;
        Ok(Self {
            peers: device.receive_signal("DeviceFound").await?,
            bsses: interface.receive_signal("BSSAdded").await?,
            peer_path,
        })
    }

    pub async fn matching_event(&mut self, ssid: &str) {
        loop {
            tokio::select! {
                Some(peer) = self.peers.next() => {
                    if peer.body().deserialize::<OwnedObjectPath>()
                        .is_ok_and(|path| path.as_str() == self.peer_path)
                    {
                        return;
                    }
                }
                Some(bss) = self.bsses.next() => {
                    if let Ok((_, mut properties)) = bss.body()
                        .deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>()
                        && properties.remove("SSID")
                            .and_then(|value| Vec::<u8>::try_from(value).ok())
                            .is_some_and(|name| name == ssid.as_bytes())
                    {
                        return;
                    }
                }
                else => pending().await,
            }
        }
    }
}

pub struct FormationFailures {
    added: SignalStream<'static>,
    failures: MessageStream,
    paths: HashSet<OwnedObjectPath>,
    prefix: String,
}

impl FormationFailures {
    pub async fn subscribe(bus: &Connection, iface: &str) -> zbus::Result<Self> {
        let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
        let parent: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
        let added = manager.receive_signal("InterfaceAdded").await?;
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(NAME)?
            .interface(P2P_DEVICE)?
            .member("GroupFormationFailure")?
            .build();
        let failures = MessageStream::for_match_rule(rule, bus, None).await?;
        Ok(Self {
            added,
            failures,
            paths: HashSet::from([parent]),
            prefix: format!("p2p-{iface}-"),
        })
    }

    pub async fn wait(mut self) {
        loop {
            tokio::select! {
                // A separate group interface can emit failure just before it is removed.
                // Consume InterfaceAdded first so the group path can still be attributed.
                biased;
                Some(added) = self.added.next() => {
                    let parsed = added.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>();
                    if let Ok((path, properties)) = parsed
                        && let Some(name) = properties.get("Ifname").and_then(|value| <&str>::try_from(value).ok())
                        && name.starts_with(&self.prefix)
                    {
                        self.paths.insert(path);
                    }
                }
                Some(Ok(failure)) = self.failures.next() => {
                    if failure.header().path().is_some_and(|path| self.paths.iter().any(|candidate| candidate.as_str() == path.as_str())) {
                        return;
                    }
                }
                else => pending().await,
            }
        }
    }
}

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
