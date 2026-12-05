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
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zbus::{MatchRule, MessageStream, message::Type, proxy::SignalStream, zvariant::OwnedValue};

use serde::Deserialize;
use zbus::zvariant::{ObjectPath, Value};

use crate::{
    app::{Result, problem},
    privileged,
    radio::Peer,
};

const BSS: &str = "fi.w1.wpa_supplicant1.BSS";
pub const MAX_BEACON_AGE: Duration = Duration::from_secs(3);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const PASSIVE_SCAN_TIMEOUT: Duration = Duration::from_secs(12);

pub struct Discovery<'a> {
    bus: &'a Connection,
    interface: Proxy<'a>,
    device: Proxy<'a>,
    peers: SignalStream<'static>,
    added: SignalStream<'static>,
    scanned: SignalStream<'static>,
    started: Instant,
}

impl<'a> Discovery<'a> {
    pub async fn subscribe(bus: &'a Connection, iface: &str) -> zbus::Result<Self> {
        let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
        let path: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
        let device = Proxy::new(bus, NAME, path.clone(), P2P_DEVICE).await?;
        let interface: Proxy = zbus::proxy::Builder::new(bus)
            .destination(NAME)?
            .path(path)?
            .interface(INTERFACE)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        Ok(Self {
            peers: device.receive_signal("DeviceFound").await?,
            added: interface.receive_signal("BSSAdded").await?,
            scanned: interface.receive_signal("ScanDone").await?,
            started: Instant::now(),
            bus,
            interface,
            device,
        })
    }

    pub async fn wait(
        &mut self,
        ssid: &str,
        address: Option<&str>,
        skip_frequency: Option<i32>,
        max_age: Duration,
    ) -> Result<Peer> {
        let peer_suffix = address.map(|address| format!("/Peers/{}", address.replace(':', "")));
        loop {
            let matches = tokio::select! {
                Some(peer) = self.peers.next() => {
                    peer.body().deserialize::<OwnedObjectPath>().is_ok_and(|path| {
                        peer_suffix.as_deref().is_none_or(|suffix| path.as_str().ends_with(suffix))
                    })
                }
                Some(bss) = self.added.next() => {
                    bss.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>()
                        .is_ok_and(|(_, mut properties)| bss_ssid(&mut properties).as_deref() == Some(ssid.as_bytes()))
                }
                Some(scan) = self.scanned.next() => scan.body().deserialize::<bool>().unwrap_or(false),
                else => pending().await,
            };
            if matches
                && let Some(peer) = self.current_beacon(ssid, address, max_age).await?
                && skip_frequency != Some(peer.frequency)
            {
                return Ok(peer);
            }
        }
    }

    async fn wait_for_peer(&mut self, address: &str) {
        let suffix = format!("/Peers/{}", address.replace(':', ""));
        while let Some(signal) = self.peers.next().await {
            if signal
                .body()
                .deserialize::<OwnedObjectPath>()
                .is_ok_and(|path| path.as_str().ends_with(&suffix))
            {
                return;
            }
        }
        pending().await
    }

    async fn current_beacon(
        &self,
        ssid: &str,
        address: Option<&str>,
        max_age: Duration,
    ) -> Result<Option<Peer>> {
        let paths: Vec<OwnedObjectPath> = self.interface.get_property("BSSs").await?;
        let mut observations = futures_util::stream::iter(paths)
            .map(|path| async move {
                let proxy = Proxy::new(self.bus, NAME, path, "org.freedesktop.DBus.Properties")
                    .await
                    .ok()?;
                let properties = proxy.call("GetAll", &(BSS,)).await.ok()?;
                beacon(properties, ssid, address, self.started.elapsed(), max_age)
            })
            .buffer_unordered(16)
            .filter_map(std::future::ready);
        let peer = observations.next().await;
        if peer.is_some() && observations.next().await.is_some() {
            return Err(problem(
                "more than one current Wi-Fi Direct beacon matches the registered group",
            ));
        }
        Ok(peer)
    }
}

pub async fn discover(
    bus: &Connection,
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Peer> {
    discover_with_find(bus, iface, ssid, address, cancel, false).await
}

pub async fn rediscover(
    bus: &Connection,
    iface: &str,
    ssid: &str,
    address: &str,
    cancel: &CancellationToken,
) -> Result<Peer> {
    discover_with_find(bus, iface, ssid, Some(address), cancel, true).await
}

pub async fn has_peer(bus: &Connection, iface: &str, address: &str) -> Option<bool> {
    let suffix = format!("/Peers/{}", address.replace(':', ""));
    tokio::time::timeout(Duration::from_secs(2), async {
        let manager = Proxy::new(bus, NAME, PATH, NAME).await?;
        let path: OwnedObjectPath = manager.call("GetInterface", &(iface,)).await?;
        let device = Proxy::new(bus, NAME, path, P2P_DEVICE).await?;
        let peers: Vec<OwnedObjectPath> = device.get_property("Peers").await?;
        Ok::<_, zbus::Error>(peers.iter().any(|path| path.as_str().ends_with(&suffix)))
    })
    .await
    .ok()?
    .ok()
}

async fn discover_with_find(
    bus: &Connection,
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    cancel: &CancellationToken,
    flush: bool,
) -> Result<Peer> {
    let mut scan = tokio::select! {
        () = cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
        result = Discovery::subscribe(bus, iface) => result.map_err(|e| {
            problem(format!("Wi-Fi Direct discovery could not access wpa_supplicant D-Bus ({e})"))
        })?,
    };
    if flush {
        let reset = async {
            scan.device.call::<_, _, ()>("StopFind", &()).await?;
            scan.device.call::<_, _, ()>("Flush", &()).await
        };
        let result = tokio::select! {
            () = cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
            result = tokio::time::timeout(Duration::from_secs(3), reset) => result,
        };
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("Wi-Fi Direct peer recovery: P2P Flush unavailable; starting a fresh Find");
        }
        // Frames cached before the flush do not count as a fresh observation.
        scan.started = Instant::now();
    }
    let options = HashMap::from([
        ("Timeout", Value::from(DISCOVERY_TIMEOUT.as_secs() as i32)),
        ("DiscoveryType", Value::from("progressive")),
    ]);
    let outcome = async {
        tokio::time::timeout(DISCOVERY_TIMEOUT, async {
            scan.device.call::<_, _, ()>("Find", &(options,)).await?;
            if flush && let Some(address) = address {
                scan.wait_for_peer(address).await;
                if let Some(peer) = scan
                    .current_beacon(ssid, Some(address), MAX_BEACON_AGE)
                    .await?
                {
                    return Ok(peer);
                }
            }
            scan.wait(ssid, address, None, MAX_BEACON_AGE).await
        })
        .await?
    };
    let result = tokio::select! {
        () = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
        result = outcome => result,
    };
    // Clean up a Find even if cancellation raced with the D-Bus method reply.
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        scan.device.call::<_, _, ()>("StopFind", &()),
    )
    .await;
    if !result
        .as_ref()
        .is_err_and(|error| error.is::<tokio::time::error::Elapsed>())
    {
        return result;
    }
    if let Some(peer) = scan.current_beacon(ssid, address, MAX_BEACON_AGE).await? {
        return Ok(peer);
    }

    // A P2P Find can skip channels marked no-IR. A passive scan can receive the
    // operating GO's beacon there without initiating any transmission or roam.
    let options = HashMap::from([
        ("Type", Value::from("passive")),
        ("AllowRoam", Value::from(false)),
    ]);
    scan.started = Instant::now();
    let outcome = async {
        tokio::time::timeout(PASSIVE_SCAN_TIMEOUT, async {
            scan.interface.call::<_, _, ()>("Scan", &(options,)).await?;
            scan.wait(ssid, address, None, PASSIVE_SCAN_TIMEOUT).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(problem(
                "Wi-Fi Direct discovery found no fresh beacon for the registered group",
            ))
        })
    };
    tokio::select! {
        () = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
        result = outcome => result,
    }
}

fn bss_ssid(properties: &mut HashMap<String, OwnedValue>) -> Option<Vec<u8>> {
    Vec::try_from(properties.remove("SSID")?).ok()
}

fn beacon(
    mut properties: HashMap<String, OwnedValue>,
    ssid: &str,
    address: Option<&str>,
    elapsed: Duration,
    max_age: Duration,
) -> Option<Peer> {
    if bss_ssid(&mut properties)?.as_slice() != ssid.as_bytes() {
        return None;
    }
    let age: u32 = properties.remove("Age")?.try_into().ok()?;
    let age = Duration::from_secs(age.into());
    // Age has whole-second resolution. A passive full-band scan can take
    // longer than the age accepted for an unsolicited wake-up signal.
    if age >= max_age || age.as_secs() > elapsed.as_secs() {
        return None;
    }
    let frequency: u16 = properties.remove("Frequency")?.try_into().ok()?;
    let bssid = format_mac(&Vec::try_from(properties.remove("BSSID")?).ok()?)?;
    let identity = go_address(&Vec::try_from(properties.remove("IEs")?).ok()?)?;
    if frequency == 0 || address.is_some_and(|address| address != identity) {
        return None;
    }
    Some(Peer {
        address: identity,
        frequency: frequency.into(),
        bssid,
    })
}

fn format_mac(bytes: &[u8]) -> Option<String> {
    let [a, b, c, d, e, f] = *bytes else {
        return None;
    };
    (bytes != [0; 6]).then(|| format!("{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}"))
}

fn go_address(mut ies: &[u8]) -> Option<String> {
    let mut attributes = Vec::new();
    while let [kind, len, rest @ ..] = ies {
        let (body, remaining) = rest.split_at_checked(usize::from(*len))?;
        if *kind == 221
            && let Some(p2p) = body.strip_prefix(&[0x50, 0x6f, 0x9a, 0x09])
        {
            attributes.extend_from_slice(p2p);
        }
        ies = remaining;
    }
    let mut attributes = attributes.as_slice();
    let mut address = None;
    while let [kind, lo, hi, rest @ ..] = attributes {
        let (body, remaining) = rest.split_at_checked(u16::from_le_bytes([*lo, *hi]).into())?;
        // Device ID or Device Info. The transmitter BSSID can differ from both.
        if matches!(*kind, 3 | 13) {
            let device = format_mac(body.get(..6)?)?;
            if address.as_ref().is_some_and(|known| *known != device) {
                return None;
            }
            address = Some(device);
        }
        attributes = remaining;
    }
    address
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    fn properties(frequency: u16, age: u32) -> HashMap<String, OwnedValue> {
        HashMap::from([
            (
                "SSID".into(),
                Value::from(b"DIRECT-test".as_slice()).try_into().unwrap(),
            ),
            (
                "BSSID".into(),
                Value::from(vec![2u8, 0, 0, 0, 0, 1]).try_into().unwrap(),
            ),
            // A P2P Device Info attribute split across two vendor IEs.
            (
                "IEs".into(),
                Value::from(vec![
                    221u8, 9, 0x50, 0x6f, 0x9a, 9, 13, 6, 0, 2, 0, 221, 8, 0x50, 0x6f, 0x9a, 9, 0,
                    0, 0, 2,
                ])
                .try_into()
                .unwrap(),
            ),
            ("Frequency".into(), frequency.into()),
            ("Age".into(), age.into()),
        ])
    }

    #[test]
    fn requires_a_current_bss_with_the_registered_device_identity() {
        let elapsed = Duration::from_secs(1);
        let address = Some("02:00:00:00:00:02");
        assert!(
            beacon(
                properties(5180, 2),
                "DIRECT-test",
                address,
                elapsed,
                MAX_BEACON_AGE
            )
            .is_none()
        );
        assert!(
            beacon(
                properties(5180, 4),
                "DIRECT-test",
                address,
                Duration::from_secs(10),
                MAX_BEACON_AGE
            )
            .is_none()
        );
        assert!(
            beacon(
                properties(5745, 0),
                "DIRECT-test",
                Some("02:00:00:00:00:01"),
                elapsed,
                MAX_BEACON_AGE
            )
            .is_none()
        );
        assert!(
            beacon(
                properties(5745, 0),
                "DIRECT-other",
                address,
                elapsed,
                MAX_BEACON_AGE
            )
            .is_none()
        );
        let current = beacon(
            properties(5745, 0),
            "DIRECT-test",
            address,
            elapsed,
            MAX_BEACON_AGE,
        )
        .unwrap();
        assert_eq!(current.frequency, 5745);
        assert_eq!(current.bssid, "02:00:00:00:00:01");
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
