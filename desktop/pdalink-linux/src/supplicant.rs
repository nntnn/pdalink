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
