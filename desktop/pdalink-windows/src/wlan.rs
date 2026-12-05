use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use event_listener::{Event, EventListener, Listener};
use pdalink_core::{ConnectionProfile, Security};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND,
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_INVALID_STATE, ERROR_NO_DATA,
    ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, HANDLE,
};
use windows::Win32::NetworkManagement::{
    IpHelper::*,
    Ndis::{IF_MAX_STRING_SIZE, NET_LUID_LH},
    WiFi::*,
};
use windows::Win32::Networking::WinSock::{
    ADDRESS_FAMILY, AF_INET, AF_INET6, AF_UNSPEC, IpPrefixOriginDhcp,
    IpPrefixOriginRouterAdvertisement, MIB_IPPROTO_LOCAL, NL_ROUTER_DISCOVERY_BEHAVIOR,
    NlroRouterAdvertisement, RouterDiscoveryDisabled,
};
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::core::{GUID, PCWSTR};
use zeroize::Zeroizing;

pub struct WlanSession {
    client: WlanHandle,
    interface: GUID,
    index: u32,
    profile_name: Vec<u16>,
    ssid: Vec<u8>,
    notification: Box<WlanNotification>,
    changes: NetworkChanges,
    journal: PathBuf,
    address: Ipv4Addr,
    profile_installed: bool,
    network: WlanNetworkSnapshot,
}

impl WlanSession {
    pub fn start(
        profile: &ConnectionProfile,
        journal: &Path,
        ipv4_tunnel: bool,
    ) -> io::Result<Self> {
        let client = WlanHandle::open()?;
        let interface = client.select_interface()?;
        let index = interface_index(&interface)?;
        let changes = NetworkChanges::new(index, true)?;
        let mut ssid_hex = String::with_capacity(profile.ssid.len() * 2);
        for byte in profile.ssid.bytes() {
            write!(ssid_hex, "{byte:02x}").expect("writing to String cannot fail");
        }
        let instance = unsafe { CoCreateGuid() }.map_err(io::Error::other)?;
        let name = format!("PdaLink-Rust-{:032x}", instance.to_u128());
        let xml = profile_xml(profile, &name, &ssid_hex);
        let profile_name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let address = *profile.proxy.address().ip();
        let prior_network = NetworkState::capture(index, address)?;
        let snapshot = WlanSnapshot {
            interface: interface.to_u128().to_string(),
            name,
            ssid: profile.ssid.clone(),
            address,
            network: WlanNetworkSnapshot {
                prior_network: Some(prior_network),
                leases: Vec::new(),
                routes: DefaultRoutes::capture(&interface, ipv4_tunnel)?,
            },
        };
        let journal_started = Instant::now();
        let mut record = tempfile::NamedTempFile::new_in(
            journal
                .parent()
                .ok_or_else(|| io::Error::other("Invalid WLAN state path"))?,
        )?;
        serde_json::to_writer(&mut record, &snapshot)?;
        record.as_file().sync_all()?;
        record.persist_noclobber(journal)?;
        crate::tunnel::timing("WLAN initial journal", journal_started.elapsed());
        let session = Self {
            client,
            interface,
            index,
            notification: Box::new(WlanNotification {
                interface,
                profile_name: profile_name.clone(),
                connected: AtomicBool::new(false),
                pending: AtomicBool::new(false),
                reason: AtomicU32::new(0),
                event: Arc::clone(&changes.context.event),
                terminal_failure: AtomicBool::new(false),
            }),
            changes,
            profile_name,
            ssid: profile.ssid.as_bytes().to_vec(),
            journal: journal.to_owned(),
            address: snapshot.address,
            profile_installed: true,
            network: snapshot.network,
        };
        let mut reason = 0;
        // WlanSetProfile copies and protects the per-user profile key before returning.
        let profile_started = Instant::now();
        let code = unsafe {
            WlanSetProfile(
                session.client.0,
                &interface,
                WLAN_PROFILE_USER,
                PCWSTR(xml.as_ptr()),
                PCWSTR::null(),
                false,
                None,
                &mut reason,
            )
        };
        drop(xml);
        crate::tunnel::timing("WLAN set profile", profile_started.elapsed());
        if code != 0 {
            return Err(io::Error::other(format!(
                "WlanSetProfile failed ({code}, reason {reason})"
            )));
        }
        // ACM reports this explicitly requested connection. The callback uses a
        // boxed context that outlives the WLAN handle.
        wlan_result("WlanRegisterNotification", unsafe {
            WlanRegisterNotification(
                session.client.0,
                WLAN_NOTIFICATION_SOURCE_ACM,
                false,
                Some(wlan_notification),
                Some((&*session.notification as *const WlanNotification).cast()),
                None,
                None,
            )
        })?;
        let suppression_started = Instant::now();
        session.network.routes.set(&interface, true)?;
        verify_default_routes(&interface)?;
        crate::tunnel::timing(
            "WLAN default route suppression",
            suppression_started.elapsed(),
        );
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(session.profile_name.as_ptr()),
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        session.notification.pending.store(true, Ordering::Release);
        let status = unsafe { WlanConnect(session.client.0, &session.interface, &params, None) };
        if status != 0 {
            session.notification.pending.store(false, Ordering::Release);
        }
        if status == ERROR_INVALID_PARAMETER.0 {
            let mut process_session = 0;
            if unsafe { ProcessIdToSessionId(std::process::id(), &mut process_session) }.is_ok()
                && process_session == 0
            {
                return Err(io::Error::other(
                    "WlanConnect failed (87) in Session 0. Start PdaLink in the signed-in Windows desktop session",
                ));
            }
            let profile_visible =
                profile_exists(&session.client, &session.interface, &session.profile_name)
                    .map_or("unknown", |exists| if exists { "yes" } else { "no" });
            return Err(io::Error::other(format!(
                "WlanConnect failed (87) in session {process_session}, saved profile visible: {profile_visible}",
            )));
        }
        wlan_result("WlanConnect", status)?;
        Ok(session)
    }

    pub fn listen(&self) -> EventListener {
        self.changes.listen()
    }

    pub fn terminal_failure(&self) -> Option<u32> {
        if self.notification.terminal_failure.load(Ordering::Acquire) {
            self.failure_reason()
        } else {
            None
        }
    }

    pub fn failure_reason(&self) -> Option<u32> {
        let reason = self.notification.reason.load(Ordering::Acquire);
        (reason != WLAN_REASON_CODE_SUCCESS).then_some(reason)
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn associated(&self) -> io::Result<bool> {
        match current_connection(
            &self.client,
            &self.interface,
            &self.profile_name,
            &self.ssid,
        )? {
            Some(result) => Ok(result),
            None => Ok(self.notification.connected.load(Ordering::Acquire)),
        }
    }

    pub fn has_direct_route(&self, endpoint: Ipv4Addr) -> io::Result<bool> {
        verify_default_routes(&self.interface)?;
        has_direct_route(self.index, endpoint)
    }

    /// Record this association's exact dynamic addresses before the tunnel
    /// becomes active so a new recovery process can identify them after a crash.
    pub fn remember_addressing(&mut self) -> io::Result<()> {
        let Some(prior) = self.network.prior_network else {
            return Ok(());
        };
        let leases = owned_addressing(self.index, self.address, prior)?;
        if !self.associated()? || !self.has_direct_route(self.address)? {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Direct Wi-Fi changed before recording its leased addresses",
            ));
        }
        if leases != self.network.leases {
            save_leases(&self.journal, &leases)?;
            self.network.leases = leases;
        }
        Ok(())
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if self.profile_installed {
            // A failed explicit stop leaves its journal for recovery; do not retry in Drop.
            self.profile_installed = false;
            cleanup(
                &self.client,
                &self.interface,
                (&self.profile_name, &self.ssid),
                self.address,
                &self.network,
                &self.journal,
                WlanObservation {
                    connected: self.notification.connected.load(Ordering::Acquire),
                    pending: self.notification.pending.load(Ordering::Acquire),
                    changes: Some(&self.changes),
                },
            )?;
            fs::remove_file(&self.journal)?;
        }
        Ok(())
    }
}

impl Drop for WlanSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Serialize, Deserialize)]
struct WlanSnapshot {
    interface: String,
    name: String,
    ssid: String,
    address: Ipv4Addr,
    #[serde(flatten)]
    network: WlanNetworkSnapshot,
}

#[derive(Deserialize, Serialize)]
struct WlanNetworkSnapshot {
    #[serde(default)]
    prior_network: Option<NetworkState>,
    #[serde(default)]
    leases: Vec<LeasedAddress>,
    #[serde(default)]
    routes: DefaultRoutes,
}

fn read_snapshot(path: &Path) -> io::Result<Option<WlanSnapshot>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > 4096 {
        return Err(io::Error::other("Invalid WLAN recovery record"));
    }
    serde_json::from_reader(file.take(4096))
        .map(Some)
        .map_err(io::Error::other)
}

fn save_leases(path: &Path, leases: &[LeasedAddress]) -> io::Result<()> {
    let mut snapshot = read_snapshot(path)?
        .ok_or_else(|| io::Error::other("WLAN recovery record is unavailable"))?;
    snapshot.network.leases = leases.to_vec();
    crate::runtime::replace(path, &serde_json::to_vec(&snapshot)?)
}

pub fn recover(path: &Path) -> io::Result<()> {
    let Some(snapshot) = read_snapshot(path)? else {
        return Ok(());
    };
    if !snapshot
        .name
        .strip_prefix("PdaLink-Rust-")
        .is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        || !snapshot.ssid.starts_with("DIRECT-")
        || !snapshot.address.is_private()
    {
        return Err(io::Error::other("Invalid WLAN recovery record"));
    }
    let interface = GUID::from_u128(snapshot.interface.parse().map_err(io::Error::other)?);
    if interface_alias(&interface)? != "Wi-Fi" {
        return Err(io::Error::other(
            "WLAN recovery adapter is no longer named Wi-Fi",
        ));
    }
    let client = WlanHandle::open()?;
    let name: Vec<_> = snapshot.name.encode_utf16().chain([0]).collect();
    cleanup(
        &client,
        &interface,
        (&name, snapshot.ssid.as_bytes()),
        snapshot.address,
        &snapshot.network,
        path,
        WlanObservation::default(),
    )?;
    fs::remove_file(path)
}

#[derive(Default)]
struct WlanObservation<'a> {
    connected: bool,
    pending: bool,
    changes: Option<&'a NetworkChanges>,
}

fn cleanup(
    client: &WlanHandle,
    interface: &GUID,
    (profile, ssid): (&[u16], &[u8]),
    address: Ipv4Addr,
    before: &WlanNetworkSnapshot,
    journal: &Path,
    observed: WlanObservation<'_>,
) -> io::Result<()> {
    let cleanup_started = Instant::now();
    let deadline = cleanup_started + Duration::from_secs(2);
    let prior_network = before.prior_network;
    let profile_present = profile_exists(client, interface, profile)?;
    let index = interface_index(interface)?;
    let state = interface_state(client, interface)?;
    let current = if profile_present {
        current_connection(client, interface, profile, ssid)?
    } else {
        Some(false)
    };
    // Some Windows privacy settings restrict current-connection queries.
    // Use live notifications or the Direct route to identify the connection.
    let own_connection = current.unwrap_or_else(|| {
        state == wlan_interface_state_connected
            && (observed.connected || has_direct_route(index, address).unwrap_or(false))
    });
    let connecting = [
        wlan_interface_state_associating,
        wlan_interface_state_authenticating,
        wlan_interface_state_discovering,
    ]
    .contains(&state);
    let disconnected = state == wlan_interface_state_disconnected;
    let pending = profile_present && observed.pending && (connecting || disconnected);
    let unresolved = connecting || (state == wlan_interface_state_connected && current.is_none());
    if profile_present && unresolved && !pending && !own_connection {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Waiting to identify the pending Wi-Fi connection",
        ));
    }
    let current_leases = prior_network.map_or_else(
        || Ok(Vec::new()),
        |prior| owned_addressing(index, address, prior),
    )?;
    let recorded = current_leases
        .iter()
        .any(|lease| lease.ip.is_ipv4() && before.leases.contains(lease));
    let owned_connection =
        current == Some(true) || own_connection && (observed.connected || recorded);

    let mut leases: Vec<_> = before
        .leases
        .iter()
        .copied()
        .filter(|lease| prior_network.is_some_and(|prior| eligible_lease(*lease, address, prior)))
        .collect();
    if owned_connection {
        // Learn addresses only while the owned link is still current. A
        // disconnected recovery uses the previously recorded keys verbatim.
        for lease in current_leases {
            if !leases.contains(&lease) {
                leases.push(lease);
            }
        }
        if leases != before.leases {
            save_leases(journal, &leases)?;
        }
    }
    if owned_connection
        && prior_network.is_some_and(|prior| !prior.go_dhcp && !prior.ipv4_same_subnet)
        && leases.iter().any(|lease| lease.ip.is_ipv4())
    {
        // A rapid disconnect can leave or reapply the previous DHCP gateway
        // before IP Helper sees the retained lease. Release only our owned
        // IPv4 lease while this exact Direct association is still active.
        let started = Instant::now();
        let released = release_ipv4(index);
        crate::tunnel::timing(
            if released.is_ok() {
                "WLAN DHCP lease release"
            } else {
                "WLAN DHCP lease release failed"
            },
            started.elapsed(),
        );
    }
    if own_connection || pending {
        wlan_interface_result("WlanDisconnect", unsafe {
            WlanDisconnect(client.0, interface, None)
        })?;
    }

    let mut check_addresses = disconnected;
    if own_connection || pending || state == wlan_interface_state_disconnecting {
        loop {
            let listener = observed.changes.map(NetworkChanges::listen);
            let state = interface_state(client, interface)?;
            if state == wlan_interface_state_disconnected {
                check_addresses = true;
                break;
            }
            if state == wlan_interface_state_connected
                && current_connection(client, interface, profile, ssid)? == Some(false)
            {
                // A different profile took over while Windows disconnected ours.
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Waiting for the Direct Wi-Fi connection to disconnect",
                ));
            }
            if let Some(listener) = listener {
                listener.wait_deadline(deadline);
            } else {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    crate::tunnel::timing("WLAN disconnected", cleanup_started.elapsed());
    // Restore the original policy once it cannot re-enable a route from an
    // active Direct connection, even if stale addresses take longer to disappear.
    let address_result = if check_addresses && prior_network.is_some() {
        let remove_result = if let Some(prior) =
            prior_network.filter(|_| profile_present && !leases.is_empty())
        {
            let started = Instant::now();
            let result =
                remove_residual_direct_network(client, interface, index, address, prior, &leases);
            crate::tunnel::timing(
                if result.is_ok() {
                    "WLAN residual Direct rows removed"
                } else {
                    "WLAN residual Direct row cleanup failed"
                },
                started.elapsed(),
            );
            result
        } else {
            Ok(())
        };
        let wait_result = wait_for_dynamic_addresses(
            client,
            interface,
            index,
            address,
            NetworkState {
                go_dhcp: prior_network.is_some_and(|prior| !prior.go_dhcp),
                ipv6: prior_network.is_some_and(|prior| !prior.ipv6),
                ipv4_same_subnet: false,
                go_gateway: prior_network.is_some_and(|prior| !prior.go_gateway),
            },
            deadline,
        );
        match wait_result {
            Ok(()) => remove_result,
            Err(error) => Err(error),
        }
    } else {
        Ok(())
    };
    let route_result = before.routes.set(interface, false);
    route_result.and(address_result)?;
    // Re-read after restoring policy. A disconnected DHCP service may have
    // reinstalled address rows while the previous route check was in flight.
    if check_addresses
        && profile_present
        && !leases.is_empty()
        && let Some(prior) = prior_network
    {
        remove_residual_direct_network(client, interface, index, address, prior, &leases)?;
    }
    // Keep the temporary profile as ownership evidence if native address
    // cleanup needs another attempt. Its mode is manual, so it cannot rejoin.
    if profile_present {
        let code =
            unsafe { WlanDeleteProfile(client.0, interface, PCWSTR(profile.as_ptr()), None) };
        if code == ERROR_NOT_FOUND.0 {
            Ok(())
        } else {
            wlan_interface_result("WlanDeleteProfile", code)
        }
    } else {
        Ok(())
    }
}

fn wait_for_dynamic_addresses(
    client: &WlanHandle,
    interface: &GUID,
    index: u32,
    address: Ipv4Addr,
    owned_families: NetworkState,
    deadline: Instant,
) -> io::Result<()> {
    loop {
        if interface_state(client, interface)? != wlan_interface_state_disconnected {
            return Ok(());
        }
        let current = NetworkState::capture(index, address)?;
        if !(owned_families.go_dhcp && current.go_dhcp
            || owned_families.ipv6 && current.ipv6
            || owned_families.go_gateway && current.go_gateway)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Waiting for the Direct Wi-Fi address configuration to clear",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Addressing and GO gateway already present before PdaLink joins.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct NetworkState {
    go_dhcp: bool,
    ipv6: bool,
    #[serde(default)]
    ipv4_same_subnet: bool,
    #[serde(default)]
    go_gateway: bool,
}

impl NetworkState {
    fn capture(index: u32, endpoint: Ipv4Addr) -> io::Result<Self> {
        let mut state = Self::default();
        for row in unicast_rows(index)? {
            if let Some(ip) = socket_v4(&row.Address) {
                let direct = prefix_matches_v4(ip, endpoint, row.OnLinkPrefixLength);
                state.ipv4_same_subnet |= direct;
                state.go_dhcp |= direct && row.PrefixOrigin == IpPrefixOriginDhcp;
            } else if let Some(ip) = socket_v6(&row.Address) {
                state.ipv6 |= !ip.is_unspecified() && !ip.is_unicast_link_local();
            }
        }
        for route in forward_rows(index)? {
            state.go_gateway |= is_go_gateway(&route, endpoint);
            state.ipv6 |= unsafe { route.DestinationPrefix.Prefix.si_family } == AF_INET6
                && route.Origin == NlroRouterAdvertisement;
        }
        Ok(state)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct LeasedAddress {
    ip: IpAddr,
    prefix: u8,
}

fn dynamic_address(row: &MIB_UNICASTIPADDRESS_ROW) -> Option<LeasedAddress> {
    let ip = if row.PrefixOrigin == IpPrefixOriginDhcp {
        socket_v4(&row.Address).map(IpAddr::V4).or_else(|| {
            socket_v6(&row.Address)
                .filter(|ip| !ip.is_unspecified() && !ip.is_unicast_link_local())
                .map(IpAddr::V6)
        })
    } else if row.PrefixOrigin == IpPrefixOriginRouterAdvertisement {
        socket_v6(&row.Address)
            .filter(|ip| !ip.is_unspecified() && !ip.is_unicast_link_local())
            .map(IpAddr::V6)
    } else {
        None
    }?;
    Some(LeasedAddress {
        ip,
        prefix: row.OnLinkPrefixLength,
    })
}

fn owned_addressing(
    index: u32,
    endpoint: Ipv4Addr,
    prior: NetworkState,
) -> io::Result<Vec<LeasedAddress>> {
    Ok(unicast_rows(index)?
        .iter()
        .filter_map(dynamic_address)
        .filter(|lease| eligible_lease(*lease, endpoint, prior))
        .collect())
}

fn eligible_lease(lease: LeasedAddress, endpoint: Ipv4Addr, prior: NetworkState) -> bool {
    match lease.ip {
        IpAddr::V4(ip) => {
            !prior.ipv4_same_subnet
                && !prior.go_dhcp
                && ip.is_private()
                && ip != endpoint
                && prefix_matches_v4(ip, endpoint, lease.prefix)
        }
        IpAddr::V6(ip) => {
            !prior.ipv6
                && (1..=128).contains(&lease.prefix)
                && !ip.is_unspecified()
                && !ip.is_unicast_link_local()
                && !ip.is_loopback()
                && !ip.is_multicast()
        }
    }
}

fn remove_residual_direct_network(
    client: &WlanHandle,
    interface: &GUID,
    index: u32,
    endpoint: Ipv4Addr,
    prior: NetworkState,
    leases: &[LeasedAddress],
) -> io::Result<()> {
    let luid = interface_luid(interface)?;
    let owned_addresses = unicast_rows(index)?
        .into_iter()
        .filter(|row| unsafe { row.InterfaceLuid.Value == luid.Value })
        .filter(|row| dynamic_address(row).is_some_and(|lease| leases.contains(&lease)));
    // Save route keys before deleting addresses since Windows removes their
    // on-link routes automatically on some drivers.
    let owned_routes: Vec<_> = forward_rows(index)?
        .into_iter()
        .filter(|row| unsafe { row.InterfaceLuid.Value == luid.Value })
        .filter(|row| {
            if !prior.go_gateway && is_go_gateway(row, endpoint) {
                return !prior.ipv4_same_subnet && leases.iter().any(|lease| lease.ip.is_ipv4());
            }
            if let Some(ip) = socket_v4(&row.DestinationPrefix.Prefix) {
                return row.Protocol == MIB_IPPROTO_LOCAL
                    && socket_v4(&row.NextHop).is_some_and(|hop| hop.is_unspecified())
                    && leases.iter().any(|address| {
                        if let IpAddr::V4(local) = address.ip {
                            let prefix = row.DestinationPrefix.PrefixLength;
                            let link_prefix = address.prefix;
                            let host_bits =
                                u32::MAX.checked_shr(u32::from(link_prefix)).unwrap_or(0);
                            prefix_matches_v4(ip, local, link_prefix)
                                && (prefix == link_prefix
                                    || prefix == 32
                                        && (ip == local
                                            || u32::from(ip) == (u32::from(local) | host_bits)))
                        } else {
                            false
                        }
                    });
            }
            if let Some(ip) = socket_v6(&row.DestinationPrefix.Prefix) {
                return !prior.ipv6
                    && (row.Origin == NlroRouterAdvertisement
                        || row.Protocol == MIB_IPPROTO_LOCAL)
                    && socket_v6(&row.NextHop).is_some_and(|hop| hop.is_unspecified())
                    && leases.iter().any(|address| {
                        if let IpAddr::V6(local) = address.ip {
                            let prefix = row.DestinationPrefix.PrefixLength;
                            prefix >= 64
                                && prefix >= address.prefix
                                && prefix_matches_v6(ip, local, prefix)
                        } else {
                            false
                        }
                    });
            }
            false
        })
        .collect();

    let mut failure = None;
    for row in owned_addresses {
        if interface_state(client, interface)? != wlan_interface_state_disconnected {
            return Ok(());
        }
        let status = unsafe { DeleteUnicastIpAddressEntry(&row) };
        if ![ERROR_NOT_FOUND, ERROR_FILE_NOT_FOUND].contains(&status)
            && let Err(error) = wlan_result("DeleteUnicastIpAddressEntry", status.0)
        {
            failure.get_or_insert(error);
        }
    }
    for row in owned_routes {
        if interface_state(client, interface)? != wlan_interface_state_disconnected {
            return Ok(());
        }
        let status = unsafe { DeleteIpForwardEntry2(&row) };
        if ![ERROR_NOT_FOUND, ERROR_FILE_NOT_FOUND].contains(&status)
            && let Err(error) = wlan_result("DeleteIpForwardEntry2", status.0)
        {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

fn is_go_gateway(row: &MIB_IPFORWARD_ROW2, endpoint: Ipv4Addr) -> bool {
    row.DestinationPrefix.PrefixLength == 0
        && socket_v4(&row.DestinationPrefix.Prefix).is_some()
        && socket_v4(&row.NextHop) == Some(endpoint)
}

fn socket_v4(address: &windows::Win32::Networking::WinSock::SOCKADDR_INET) -> Option<Ipv4Addr> {
    (unsafe { address.si_family } == AF_INET)
        .then(|| Ipv4Addr::from(unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes()))
}

fn socket_v6(address: &windows::Win32::Networking::WinSock::SOCKADDR_INET) -> Option<Ipv6Addr> {
    (unsafe { address.si_family } == AF_INET6)
        .then(|| Ipv6Addr::from(unsafe { address.Ipv6.sin6_addr.u.Byte }))
}

fn prefix_matches_v4(left: Ipv4Addr, right: Ipv4Addr, prefix: u8) -> bool {
    (1..=32).contains(&prefix) && (u32::from(left) ^ u32::from(right)) >> (32 - prefix) == 0
}

fn prefix_matches_v6(left: Ipv6Addr, right: Ipv6Addr, prefix: u8) -> bool {
    (1..=128).contains(&prefix) && (u128::from(left) ^ u128::from(right)) >> (128 - prefix) == 0
}

fn unicast_rows(index: u32) -> io::Result<Vec<MIB_UNICASTIPADDRESS_ROW>> {
    let mut table = ptr::null_mut();
    wlan_result("GetUnicastIpAddressTable", unsafe {
        GetUnicastIpAddressTable(AF_UNSPEC, &mut table).0
    })?;
    if table.is_null() {
        return Ok(Vec::new());
    }
    let _table = MibTable(table.cast());
    let count = unsafe { (*table).NumEntries } as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let rows: &[MIB_UNICASTIPADDRESS_ROW] =
        unsafe { slice::from_raw_parts(ptr::addr_of!((*table).Table).cast(), count) };
    Ok(rows
        .iter()
        .copied()
        .filter(|row| row.InterfaceIndex == index)
        .collect())
}

fn forward_rows(index: u32) -> io::Result<Vec<MIB_IPFORWARD_ROW2>> {
    let mut table = ptr::null_mut();
    wlan_result("GetIpForwardTable2", unsafe {
        GetIpForwardTable2(AF_UNSPEC, &mut table).0
    })?;
    if table.is_null() {
        return Ok(Vec::new());
    }
    let _table = MibTable(table.cast());
    let count = unsafe { (*table).NumEntries } as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let rows: &[MIB_IPFORWARD_ROW2] =
        unsafe { slice::from_raw_parts(ptr::addr_of!((*table).Table).cast(), count) };
    Ok(rows
        .iter()
        .copied()
        .filter(|row| row.InterfaceIndex == index)
        .collect())
}

struct MibTable(*mut c_void);

impl Drop for MibTable {
    fn drop(&mut self) {
        unsafe { FreeMibTable(self.0) };
    }
}

fn release_ipv4(index: u32) -> io::Result<()> {
    let mut bytes = 0;
    let status = unsafe { GetInterfaceInfo(None, &mut bytes) };
    if status == ERROR_NO_DATA.0 {
        return Ok(());
    }
    if status != ERROR_INSUFFICIENT_BUFFER.0 {
        wlan_result("GetInterfaceInfo size", status)?;
    }
    let header = std::mem::offset_of!(IP_INTERFACE_INFO, Adapter);
    let capacity = bytes as usize;
    if capacity < header {
        return Err(io::Error::other("Invalid IPv4 adapter information size"));
    }
    let mut buffer = vec![0u32; capacity.div_ceil(size_of::<u32>())];
    let table = buffer.as_mut_ptr().cast::<IP_INTERFACE_INFO>();
    let status = unsafe { GetInterfaceInfo(Some(table), &mut bytes) };
    if status == ERROR_NO_DATA.0 {
        return Ok(());
    }
    wlan_result("GetInterfaceInfo IPv4 adapters", status)?;
    let maximum = (capacity - header) / size_of::<IP_ADAPTER_INDEX_MAP>();
    let count = unsafe { (*table).NumAdapters };
    let count = usize::try_from(count)
        .ok()
        .filter(|count| *count <= maximum)
        .ok_or_else(|| io::Error::other("Invalid IPv4 adapter count"))?;
    let rows = unsafe {
        slice::from_raw_parts(
            ptr::addr_of!((*table).Adapter).cast::<IP_ADAPTER_INDEX_MAP>(),
            count,
        )
    };
    if let Some(adapter) = rows.iter().find(|adapter| adapter.Index == index) {
        wlan_result("IpReleaseAddress", unsafe { IpReleaseAddress(adapter) })?;
    }
    Ok(())
}

fn profile_exists(client: &WlanHandle, interface: &GUID, profile: &[u16]) -> io::Result<bool> {
    let mut pointer = ptr::null_mut::<WLAN_PROFILE_INFO_LIST>();
    let status = unsafe { WlanGetProfileList(client.0, interface, None, &mut pointer) };
    let _memory = WlanMemory(pointer.cast());
    wlan_interface_result("WlanGetProfileList", status)?;
    if pointer.is_null() {
        return Err(io::Error::other("Invalid WLAN profile list"));
    }
    let entries = unsafe {
        slice::from_raw_parts(
            ptr::addr_of!((*pointer).ProfileInfo).cast::<WLAN_PROFILE_INFO>(),
            (*pointer).dwNumberOfItems as usize,
        )
    };
    Ok(entries
        .iter()
        .any(|entry| profile_matches(&entry.strProfileName, profile)))
}

fn current_connection(
    client: &WlanHandle,
    interface: &GUID,
    profile: &[u16],
    ssid: &[u8],
) -> io::Result<Option<bool>> {
    let (status, len, data) =
        query_interface(client, interface, wlan_intf_opcode_current_connection);
    if status == ERROR_ACCESS_DENIED.0 {
        return Ok(None);
    }
    if status == ERROR_INVALID_STATE.0 {
        return Ok(Some(false));
    }
    wlan_interface_result("WlanQueryInterface", status)?;
    if data.0.is_null() || (len as usize) < size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
        return Err(io::Error::other("Invalid WLAN connection information"));
    }
    let attrs = unsafe { &*data.0.cast::<WLAN_CONNECTION_ATTRIBUTES>() };
    let active_ssid = &attrs.wlanAssociationAttributes.dot11Ssid;
    Ok(Some(
        attrs.isState == wlan_interface_state_connected
            && profile_matches(&attrs.strProfileName, profile)
            && active_ssid.ucSSID.get(..active_ssid.uSSIDLength as usize) == Some(ssid),
    ))
}

fn profile_matches(wide: &[u16], profile: &[u16]) -> bool {
    wide.split_inclusive(|character| *character == 0).next() == Some(profile)
}

fn interface_state(client: &WlanHandle, interface: &GUID) -> io::Result<WLAN_INTERFACE_STATE> {
    let (status, len, data) = query_interface(client, interface, wlan_intf_opcode_interface_state);
    wlan_interface_result("WlanQueryInterface", status)?;
    if data.0.is_null() || (len as usize) < size_of::<WLAN_INTERFACE_STATE>() {
        return Err(io::Error::other("Invalid WLAN adapter state"));
    }
    Ok(unsafe { *data.0.cast::<WLAN_INTERFACE_STATE>() })
}

fn query_interface(
    client: &WlanHandle,
    interface: &GUID,
    opcode: WLAN_INTF_OPCODE,
) -> (u32, u32, WlanMemory) {
    let mut len = 0;
    let mut pointer = ptr::null_mut();
    let status = unsafe {
        WlanQueryInterface(
            client.0,
            interface,
            opcode,
            None,
            &mut len,
            &mut pointer,
            None,
        )
    };
    (status, len, WlanMemory(pointer))
}

fn has_direct_route(index: u32, endpoint: Ipv4Addr) -> io::Result<bool> {
    let mut route = MIB_IPFORWARDROW::default();
    wlan_result("GetBestRoute", unsafe {
        GetBestRoute(u32::from_ne_bytes(endpoint.octets()), None, &mut route)
    })?;
    Ok(route.dwForwardIfIndex == index && route.dwForwardNextHop == 0)
}

struct WlanNotification {
    interface: GUID,
    profile_name: Vec<u16>,
    connected: AtomicBool,
    pending: AtomicBool,
    reason: AtomicU32,
    event: Arc<Event>,
    terminal_failure: AtomicBool,
}

unsafe extern "system" fn wlan_notification(data: *mut L2_NOTIFICATION_DATA, context: *mut c_void) {
    // The notification buffer is valid for the callback and the context survives
    // until after WlanCloseHandle has released the callback registration.
    let (Some(data), Some(context)) = (unsafe { data.as_ref() }, unsafe {
        context.cast::<WlanNotification>().as_ref()
    }) else {
        return;
    };
    if data.InterfaceGuid != context.interface
        || data.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM
        || (data.dwDataSize as usize)
            < std::mem::offset_of!(WLAN_CONNECTION_NOTIFICATION_DATA, strProfileXml)
    {
        return;
    }
    let detail = data.pData.cast::<WLAN_CONNECTION_NOTIFICATION_DATA>();
    if detail.is_null() {
        return;
    }
    let profile_name = unsafe { &*ptr::addr_of!((*detail).strProfileName) };
    if !profile_matches(profile_name, &context.profile_name) {
        return;
    }
    let code = WLAN_NOTIFICATION_ACM(data.NotificationCode as i32);
    if code == wlan_notification_acm_connection_start {
        context.terminal_failure.store(false, Ordering::Release);
        context
            .reason
            .store(WLAN_REASON_CODE_SUCCESS, Ordering::Release);
        context.pending.store(true, Ordering::Release);
    } else if code == wlan_notification_acm_connection_complete {
        context.pending.store(false, Ordering::Release);
        let reason = unsafe { (*detail).wlanReasonCode };
        context.reason.store(reason, Ordering::Release);
        context
            .terminal_failure
            .store(reason != WLAN_REASON_CODE_SUCCESS, Ordering::Release);
        context
            .connected
            .store(reason == WLAN_REASON_CODE_SUCCESS, Ordering::Release);
    } else if code == wlan_notification_acm_connection_attempt_fail
        || code == wlan_notification_acm_disconnected
    {
        context
            .reason
            .store(unsafe { (*detail).wlanReasonCode }, Ordering::Release);
        context.pending.store(false, Ordering::Release);
        context.connected.store(false, Ordering::Release);
    } else {
        return;
    }
    context.event.notify(usize::MAX);
}

struct NetworkChangeContext {
    index: u32,
    event: Arc<Event>,
}

pub struct NetworkChanges {
    context: Box<NetworkChangeContext>,
    handles: Vec<HANDLE>,
}

impl NetworkChanges {
    pub fn new(index: u32, wlan: bool) -> io::Result<Self> {
        let mut changes = Self {
            context: Box::new(NetworkChangeContext {
                index,
                event: Arc::new(Event::new()),
            }),
            handles: Vec::new(),
        };
        let context = (&*changes.context as *const NetworkChangeContext).cast();
        let mut handle = HANDLE::default();
        if wlan {
            // Subscribe before checking the current WLAN address or route.
            wlan_result("NotifyUnicastIpAddressChange", unsafe {
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(address_changed),
                    Some(context),
                    false,
                    &mut handle,
                )
                .0
            })?;
            changes.handles.push(handle);
            wlan_result("NotifyRouteChange2", unsafe {
                NotifyRouteChange2(AF_INET, Some(route_changed), context, false, &mut handle).0
            })?;
        } else {
            wlan_result("NotifyIpInterfaceChange", unsafe {
                NotifyIpInterfaceChange(
                    AF_INET,
                    Some(interface_changed),
                    Some(context),
                    false,
                    &mut handle,
                )
                .0
            })?;
        }
        changes.handles.push(handle);
        Ok(changes)
    }

    pub fn listen(&self) -> EventListener {
        self.context.event.listen()
    }
}

impl Drop for NetworkChanges {
    fn drop(&mut self) {
        let mut failed = false;
        for handle in self.handles.drain(..) {
            // Cancel outside the callback thread before freeing its context.
            failed |= unsafe { CancelMibChangeNotify2(handle) }.0 != 0;
        }
        if failed {
            // A failed cancellation may still leave a callback with this pointer.
            let context = std::mem::replace(
                &mut self.context,
                Box::new(NetworkChangeContext {
                    index: 0,
                    event: Arc::new(Event::new()),
                }),
            );
            let _ = Box::leak(context);
        }
    }
}

fn notify_change(context: *const c_void, index: u32) {
    // The native subscription keeps the boxed context alive during notification.
    if let Some(context) = unsafe { context.cast::<NetworkChangeContext>().as_ref() }
        && index == context.index
    {
        context.event.notify(usize::MAX);
    }
}

unsafe extern "system" fn address_changed(
    context: *const c_void,
    row: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    if let Some(row) = unsafe { row.as_ref() } {
        notify_change(context, row.InterfaceIndex);
    }
}

unsafe extern "system" fn route_changed(
    context: *const c_void,
    row: *const MIB_IPFORWARD_ROW2,
    _: MIB_NOTIFICATION_TYPE,
) {
    if let Some(row) = unsafe { row.as_ref() } {
        notify_change(context, row.InterfaceIndex);
    }
}

unsafe extern "system" fn interface_changed(
    context: *const c_void,
    row: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    if let Some(row) = unsafe { row.as_ref() } {
        notify_change(context, row.InterfaceIndex);
    }
}

struct WlanHandle(HANDLE);

impl WlanHandle {
    fn open() -> io::Result<Self> {
        let mut version = 0;
        let mut handle = HANDLE::default();
        // Both outputs are valid for the duration of the call.
        wlan_result("WlanOpenHandle", unsafe {
            WlanOpenHandle(2, None, &mut version, &mut handle)
        })?;
        Ok(Self(handle))
    }

    fn select_interface(&self) -> io::Result<GUID> {
        let mut pointer = ptr::null_mut::<WLAN_INTERFACE_INFO_LIST>();
        // The WLAN API allocates the documented variable-length interface list.
        let status = unsafe { WlanEnumInterfaces(self.0, None, &mut pointer) };
        let _memory = WlanMemory(pointer.cast());
        wlan_result("WlanEnumInterfaces", status)?;
        if pointer.is_null() {
            return Err(io::Error::other("Windows returned no WLAN interfaces"));
        }
        // The C structure's final field is the first element of an OS-owned array.
        let entries = unsafe {
            slice::from_raw_parts(
                ptr::addr_of!((*pointer).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>(),
                (*pointer).dwNumberOfItems as usize,
            )
        };
        let interface = entries
            .iter()
            .find(|entry| interface_alias(&entry.InterfaceGuid).is_ok_and(|alias| alias == "Wi-Fi"))
            .ok_or_else(|| io::Error::other("No available WLAN adapter named Wi-Fi"))?;
        if interface.isState != wlan_interface_state_disconnected {
            return Err(io::Error::other(
                "The Wi-Fi adapter must be enabled and disconnected",
            ));
        }
        Ok(interface.InterfaceGuid)
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        // This handle belongs to this object and is closed once.
        unsafe { WlanCloseHandle(self.0, None) };
    }
}

struct WlanMemory(*mut c_void);

impl Drop for WlanMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // WlanEnumInterfaces and WlanQueryInterface return allocations owned by the caller.
            unsafe { WlanFreeMemory(self.0) };
        }
    }
}

fn wlan_interface_result(operation: &str, status: u32) -> io::Result<()> {
    if [
        ERROR_DEVICE_NOT_CONNECTED.0,
        ERROR_FILE_NOT_FOUND.0,
        ERROR_INVALID_PARAMETER.0,
        ERROR_NOT_FOUND.0,
    ]
    .contains(&status)
    {
        // Windows can return ERROR_INVALID_PARAMETER for a WLAN GUID while
        // its adapter is disabled. The caller constructed these arguments.
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("{operation} failed ({status}); Wi-Fi adapter may be unavailable"),
        ));
    }
    wlan_result(operation, status)
}

fn wlan_result(operation: &str, status: u32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("{operation} failed ({status})")))
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct DefaultRoutes {
    // Only families whose original DisableDefaultRoutes was false are owned.
    ipv4: bool,
    ipv6: bool,
    #[serde(default)]
    router_discovery: Option<i32>,
}

impl DefaultRoutes {
    fn capture(interface: &GUID, ipv4_tunnel: bool) -> io::Result<Self> {
        let luid = interface_luid(interface)?;
        let ipv4 = ip_interface(luid, AF_INET)?
            .ok_or_else(|| io::Error::other("IPv4 is not bound to the Wi-Fi adapter"))?;
        let ipv6 = ip_interface(luid, AF_INET6)?;
        Ok(Self {
            ipv4: !ipv4.DisableDefaultRoutes,
            ipv6: ipv6.is_some_and(|row| !row.DisableDefaultRoutes),
            // Wintun carries IPv4 only. Avoid inheriting a late SLAAC route
            // or IPv6 resolver from the temporary Direct Wi-Fi connection.
            router_discovery: ipv6
                .filter(|row| ipv4_tunnel && row.RouterDiscoveryBehavior != RouterDiscoveryDisabled)
                .map(|row| row.RouterDiscoveryBehavior.0),
        })
    }

    fn set(self, interface: &GUID, disable: bool) -> io::Result<()> {
        let discovery = self.router_discovery.map(|original| {
            if disable {
                RouterDiscoveryDisabled
            } else {
                NL_ROUTER_DISCOVERY_BEHAVIOR(original)
            }
        });
        if !self.ipv4 && !self.ipv6 && discovery.is_none() {
            return Ok(());
        }
        let luid = interface_luid(interface)?;
        let mut failure = None;
        for (family, routes, discovery) in
            [(AF_INET, self.ipv4, None), (AF_INET6, self.ipv6, discovery)]
        {
            if (routes || discovery.is_some())
                && let Err(error) =
                    set_interface_policy(luid, family, routes.then_some(disable), discovery)
            {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn verify_default_routes(interface: &GUID) -> io::Result<()> {
    let luid = interface_luid(interface)?;
    for family in [AF_INET, AF_INET6] {
        if ip_interface(luid, family)?.is_some_and(|row| !row.DisableDefaultRoutes) {
            return Err(io::Error::other("Wi-Fi default routes are not disabled"));
        }
    }
    Ok(())
}

fn ip_interface(
    luid: NET_LUID_LH,
    family: ADDRESS_FAMILY,
) -> io::Result<Option<MIB_IPINTERFACE_ROW>> {
    let mut row = MIB_IPINTERFACE_ROW {
        InterfaceLuid: luid,
        Family: family,
        ..Default::default()
    };
    match unsafe { GetIpInterfaceEntry(&mut row) } {
        ERROR_NOT_FOUND | ERROR_NOT_SUPPORTED => Ok(None),
        status => {
            wlan_result("GetIpInterfaceEntry", status.0)?;
            Ok(Some(row))
        }
    }
}

fn set_interface_policy(
    luid: NET_LUID_LH,
    family: ADDRESS_FAMILY,
    disable: Option<bool>,
    discovery: Option<NL_ROUTER_DISCOVERY_BEHAVIOR>,
) -> io::Result<()> {
    let mut row = ip_interface(luid, family)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "Wi-Fi route settings are unavailable",
        )
    })?;
    let matches = |row: MIB_IPINTERFACE_ROW| {
        disable.is_none_or(|value| row.DisableDefaultRoutes == value)
            && discovery.is_none_or(|value| row.RouterDiscoveryBehavior == value)
    };
    if matches(row) {
        return Ok(());
    }
    if let Some(disable) = disable {
        row.DisableDefaultRoutes = disable;
    }
    if let Some(discovery) = discovery {
        row.RouterDiscoveryBehavior = discovery;
    }
    // GetIpInterfaceEntry can report the IPv4 prefix length. SetIpInterfaceEntry
    // requires zero in this field for IPv4, because it is applicable only to IPv6.
    if family == AF_INET {
        row.SitePrefixLength = 0;
    }
    let status = unsafe { SetIpInterfaceEntry(&mut row) };
    if status == ERROR_ACCESS_DENIED {
        return Err(io::Error::other(
            "Run PdaLink as Administrator to protect the existing network from Wi-Fi default routes",
        ));
    }
    wlan_result(
        if family == AF_INET {
            "SetIpInterfaceEntry IPv4"
        } else {
            "SetIpInterfaceEntry IPv6"
        },
        status.0,
    )?;
    if ip_interface(luid, family)?.is_some_and(matches) {
        Ok(())
    } else {
        Err(io::Error::other(
            "Windows did not retain Wi-Fi route settings",
        ))
    }
}

fn interface_luid(interface: &GUID) -> io::Result<NET_LUID_LH> {
    let mut luid = NET_LUID_LH::default();
    wlan_interface_result("ConvertInterfaceGuidToLuid", unsafe {
        ConvertInterfaceGuidToLuid(interface, &mut luid).0
    })?;
    Ok(luid)
}

fn interface_alias(interface: &GUID) -> io::Result<String> {
    let mut alias = [0; IF_MAX_STRING_SIZE as usize + 1];
    let luid = interface_luid(interface)?;
    wlan_interface_result("ConvertInterfaceLuidToAlias", unsafe {
        ConvertInterfaceLuidToAlias(&luid, &mut alias).0
    })?;
    let end = alias
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(alias.len());
    Ok(String::from_utf16_lossy(&alias[..end]))
}

fn interface_index(interface: &GUID) -> io::Result<u32> {
    let luid = interface_luid(interface)?;
    let mut index = 0;
    wlan_result("ConvertInterfaceLuidToIndex", unsafe {
        ConvertInterfaceLuidToIndex(&luid, &mut index).0
    })?;
    Ok(index)
}

fn profile_xml(profile: &ConnectionProfile, name: &str, ssid_hex: &str) -> Zeroizing<Vec<u16>> {
    let mut xml = Zeroizing::new(String::with_capacity(2048));
    write!(
        xml,
        r#"<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1"><name>{name}</name><SSIDConfig><SSID><hex>{ssid_hex}</hex>"#
    )
    .expect("writing to String cannot fail");
    if profile.ssid.chars().all(is_xml_character) {
        xml.push_str("<name>");
        escape_xml(&mut xml, &profile.ssid);
        xml.push_str("</name>");
    }
    xml.push_str(
        "</SSID><nonBroadcast>false</nonBroadcast></SSIDConfig><connectionType>ESS</connectionType>\
         <connectionMode>manual</connectionMode><autoSwitch>false</autoSwitch><MSM><security>\
         <authEncryption><authentication>",
    );
    xml.push_str(match profile.security {
        Security::Wpa3 => "WPA3SAE",
        Security::Wpa2 | Security::Transition => "WPA2PSK",
    });
    xml.push_str(
        "</authentication><encryption>AES</encryption><useOneX>false</useOneX></authEncryption>\
         <sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>",
    );
    escape_xml(&mut xml, profile.password.expose());
    xml.push_str("</keyMaterial></sharedKey></security></MSM></WLANProfile>");
    let mut wide = Zeroizing::new(Vec::with_capacity(xml.len() + 1));
    wide.extend(xml.encode_utf16());
    wide.push(0);
    wide
}

fn is_xml_character(character: char) -> bool {
    matches!(character, '\t' | '\r' | '\n' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn escape_xml(output: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '\t' => output.push_str("&#9;"),
            '\r' => output.push_str("&#13;"),
            '\n' => output.push_str("&#10;"),
            _ => output.push(character),
        }
    }
}
