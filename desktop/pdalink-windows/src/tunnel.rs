use std::fs::{self, File};
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use event_listener::Listener;
use pdalink_tun::RouteDnsGuard;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, FreeLibrary, HMODULE, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceLuidToGuid, CreateIpForwardEntry2, CreateUnicastIpAddressEntry,
    DNS_INTERFACE_SETTINGS, DNS_INTERFACE_SETTINGS_VERSION1, DNS_SETTING_NAMESERVER,
    DeleteIpForwardEntry2, DeleteUnicastIpAddressEntry, GetBestRoute, GetIpInterfaceEntry,
    InitializeIpForwardEntry, InitializeUnicastIpAddressEntry, MIB_IPFORWARD_ROW2,
    MIB_IPFORWARDROW, MIB_IPINTERFACE_ROW, MIB_UNICASTIPADDRESS_ROW, SetIpInterfaceEntry,
};
use windows::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, IpPrefixOriginManual, IpSuffixOriginManual, MIB_IPPROTO_NETMGMT,
    SOCKADDR_IN, SOCKADDR_INET,
};
use windows::Win32::System::Com::{CoCreateGuid, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use wintun_bindings::{Adapter, Session};

const MTU: u16 = 1500;
const RING_CAPACITY: u32 = 4 * 1024 * 1024;
const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 255, 254, 2);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 255, 254, 1);
const SPLIT_DEFAULTS: [Ipv4Addr; 2] = [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(128, 0, 0, 0)];

#[derive(Default)]
pub struct AdapterCache(Mutex<Option<CachedAdapter>>);

enum CachedAdapter {
    Preparing(oneshot::Receiver<io::Result<Arc<Adapter>>>),
    Idle(Arc<Adapter>),
}

impl AdapterCache {
    /// PnP may take time on first use. The adapter has no PdaLink address,
    /// routes or DNS while creation overlaps Direct Wi-Fi association.
    pub fn prepare(&self) -> io::Result<()> {
        let mut cached = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Wintun adapter cache is unavailable"))?;
        if cached.is_none() {
            let (sender, receiver) = oneshot::channel();
            thread::Builder::new()
                .name("pdalink-wintun-prepare".to_owned())
                .spawn(move || {
                    let _ = sender.send(create_adapter());
                })?;
            *cached = Some(CachedAdapter::Preparing(receiver));
        }
        Ok(())
    }

    async fn take(&self, cancel: &CancellationToken) -> io::Result<Option<Arc<Adapter>>> {
        let cached = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Wintun adapter cache is unavailable"))?
            .take();
        match cached {
            Some(CachedAdapter::Idle(adapter)) => {
                timing("reuse owned adapter", Duration::ZERO);
                Ok(Some(adapter))
            }
            Some(CachedAdapter::Preparing(mut receiver)) => tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    *self.0.lock().map_err(|_| io::Error::other("Wintun adapter cache is unavailable"))? = Some(CachedAdapter::Preparing(receiver));
                    Ok(None)
                }
                result = &mut receiver => result.map_err(io::Error::other)?.map(Some),
            },
            None => Err(io::Error::other(
                "Wintun adapter preparation was not started",
            )),
        }
    }

    pub fn clear(&self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("Wintun adapter cache is unavailable"))?
            .take();
        Ok(())
    }
}

pub struct Tunnel {
    network: RouteDnsGuard,
    session: Arc<Session>,
    adapter: Arc<Adapter>,
    reusable: bool,
}

impl Tunnel {
    pub async fn start(
        adapters: &AdapterCache,
        proxy: Ipv4Addr,
        wifi_index: u32,
        cancel: &CancellationToken,
        mut progress: impl FnMut(&'static str),
    ) -> io::Result<Option<Self>> {
        progress("Wintun · waiting for the adapter");
        let Some(adapter) = timed_async("wait for prepared adapter", adapters.take(cancel)).await?
        else {
            return Ok(None);
        };
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let interface = adapter.get_adapter_index().map_err(io::Error::other)?;
        if interface == wifi_index || interface == 0 {
            return Err(io::Error::other(
                "Windows returned an invalid Wintun interface index",
            ));
        }
        if route_interface(proxy)? != wifi_index {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "The Android proxy route no longer selects the Wi-Fi adapter",
            ));
        }
        progress("Wintun · starting the packet ring");
        let session = timed("session and packet ring start", || {
            adapter.start_session(RING_CAPACITY)
        })
        .map_err(io::Error::other)?;

        if cancel.is_cancelled() {
            return Ok(None);
        }
        progress("Wintun · configuring IPv4 routes and DNS");
        let luid = NET_LUID_LH {
            Value: unsafe { adapter.get_luid().Value },
        };
        let mut network = RouteDnsGuard::default();
        timed("IP Helper IPv4 address", || add_address(&mut network, luid))?;
        if cancel.is_cancelled() {
            return Ok(None);
        }
        timed("IP Helper split routes", || {
            for destination in SPLIT_DEFAULTS {
                add_split_route(&mut network, luid, destination)?;
            }
            Ok::<(), io::Error>(())
        })?;
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let reusable = match AdapterDns::new(luid) {
            Ok(dns) => {
                timed("IP Helper DNS", || {
                    network.apply(|| dns.set(Some(DNS)), move || dns.set(None))
                })?;
                true
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                // Older Windows releases require the compatibility DNS path.
                // Close their adapter after every session to remove its DNS.
                timed("compatibility DNS", || {
                    adapter.set_dns_servers(&[DNS.into()])
                })
                .map_err(io::Error::other)?;
                false
            }
            Err(error) => return Err(error),
        };

        timed("verify IPv4 route selection", || {
            if route_interface(proxy)? != wifi_index
                || route_interface(DNS)? != interface
                || route_interface(Ipv4Addr::new(1, 1, 1, 1))? != interface
                || route_interface(Ipv4Addr::new(208, 67, 222, 222))? != interface
            {
                return Err(io::Error::other(
                    "Wintun routes did not select the expected interfaces",
                ));
            }
            Ok(())
        })?;
        Ok(Some(Self {
            network,
            session,
            adapter,
            reusable,
        }))
    }

    pub async fn run(
        self,
        proxy: SocketAddrV4,
        cancel: &CancellationToken,
        adapters: &AdapterCache,
        ready: impl FnOnce(),
    ) -> io::Result<()> {
        let device = crate::ring::Ring::new(Arc::clone(&self.session));
        let mut ready = Some(ready);
        let engine = pdalink_tun::run(device, MTU, proxy, DNS, self.network, cancel);
        tokio::pin!(engine);
        let engine = std::future::poll_fn(|cx| {
            let poll = engine.as_mut().poll(cx);
            if poll.is_pending()
                && let Some(ready) = ready.take()
            {
                timing("tun2proxy start", Duration::ZERO);
                ready();
            }
            poll
        });
        tokio::pin!(engine);
        // Wake a native packet wait before tun2proxy drops its packet task.
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let stopped = timed("Wintun ring wake", || self.session.shutdown()).map_err(io::Error::other);
                timed_async("engine and Wintun route/DNS stop", engine).await.map_err(io::Error::other).and(stopped)
            }
            result = &mut engine => {
                result.map_err(io::Error::other)
                    .and(self.session.shutdown().map_err(io::Error::other))
            }
        };
        timed("session release", || drop(self.session));
        result?;
        // Cache only successfully cleaned adapters. A failed or interrupted
        // setup drops the creator handle and lets Windows remove the adapter.
        if self.reusable {
            *adapters
                .0
                .lock()
                .map_err(|_| io::Error::other("Wintun adapter cache is unavailable"))? =
                Some(CachedAdapter::Idle(self.adapter));
        }
        Ok(())
    }
}

fn create_adapter() -> io::Result<Arc<Adapter>> {
    let dll = timed("DLL pin verification", verified_wintun_dll)?;
    let library = timed("verified DLL load", || LoadedWintun::open(&dll))?;
    // The secure loader already resolved the pinned module and its dependencies.
    let wintun = timed("binding DLL load", || unsafe {
        wintun_bindings::load_from_path(&dll)
    })
    .map_err(io::Error::other)?;
    drop(library);
    let guid = unsafe { CoCreateGuid() }
        .map_err(io::Error::other)?
        .to_u128();
    let name = format!("PdaLink-Rust-{guid:032x}");
    let adapter = timed("adapter create", || {
        Adapter::create(&wintun, &name, &name, Some(guid))
    })
    .map_err(io::Error::other)?;
    let luid = NET_LUID_LH {
        Value: unsafe { adapter.get_luid().Value },
    };
    timed("IP Helper IPv4 interface settings", || {
        configure_interface(luid, adapter.get_adapter_index().map_err(io::Error::other)?)
    })?;
    Ok(adapter)
}

type SetInterfaceDns =
    unsafe extern "system" fn(windows::core::GUID, *const DNS_INTERFACE_SETTINGS) -> WIN32_ERROR;

#[derive(Clone, Copy)]
struct AdapterDns {
    interface: windows::core::GUID,
    set: SetInterfaceDns,
}

impl AdapterDns {
    fn new(luid: NET_LUID_LH) -> io::Result<Self> {
        let mut interface = windows::core::GUID::zeroed();
        check(unsafe { ConvertInterfaceLuidToGuid(&luid, &mut interface) })?;
        // IP Helper can be present without this export on older Windows builds.
        let module = unsafe { GetModuleHandleW(windows::core::w!("iphlpapi.dll")) }
            .map_err(io::Error::other)?;
        let address =
            unsafe { GetProcAddress(module, windows::core::s!("SetInterfaceDnsSettings")) }
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Windows does not provide the IP Helper DNS settings API",
                    )
                })?;
        // The static IP Helper imports keep this system module loaded.
        let set = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, SetInterfaceDns>(address)
        };
        Ok(Self { interface, set })
    }

    fn set(self, server: Option<Ipv4Addr>) -> io::Result<()> {
        let mut servers: Vec<_> = server
            .map_or_else(String::new, |address| address.to_string())
            .encode_utf16()
            .chain([0])
            .collect();
        let settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            Flags: u64::from(DNS_SETTING_NAMESERVER),
            NameServer: windows::core::PWSTR(servers.as_mut_ptr()),
            ..Default::default()
        };
        check(unsafe { (self.set)(self.interface, &settings) })
    }
}

fn configure_interface(luid: NET_LUID_LH, index: u32) -> io::Result<()> {
    let mut row = MIB_IPINTERFACE_ROW {
        Family: AF_INET,
        InterfaceLuid: luid,
        ..Default::default()
    };
    let mut status = unsafe { GetIpInterfaceEntry(&mut row) };
    if status == ERROR_NOT_FOUND {
        let changes = crate::wlan::NetworkChanges::new(index, false)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let listener = changes.listen();
            status = unsafe { GetIpInterfaceEntry(&mut row) };
            if status != ERROR_NOT_FOUND || listener.wait_deadline(deadline).is_none() {
                break;
            }
        }
    }
    check(status)?;
    row.SitePrefixLength = 0;
    row.DadTransmits = 0;
    row.UseAutomaticMetric = false;
    row.Metric = 5;
    row.NlMtu = u32::from(MTU);
    check(unsafe { SetIpInterfaceEntry(&mut row) })
}

fn add_address(network: &mut RouteDnsGuard, luid: NET_LUID_LH) -> io::Result<()> {
    let mut row = MIB_UNICASTIPADDRESS_ROW::default();
    unsafe { InitializeUnicastIpAddressEntry(&mut row) };
    row.InterfaceLuid = luid;
    row.Address = sockaddr(ADDRESS);
    row.OnLinkPrefixLength = 30;
    row.ValidLifetime = u32::MAX;
    row.PreferredLifetime = u32::MAX;
    row.PrefixOrigin = IpPrefixOriginManual;
    row.SuffixOrigin = IpSuffixOriginManual;
    check(unsafe { CreateUnicastIpAddressEntry(&row) })?;
    network.apply(
        || Ok(()),
        move || removed(unsafe { DeleteUnicastIpAddressEntry(&row) }),
    )
}

pub fn timing(stage: &str, elapsed: Duration) {
    if std::env::var_os("PDALINK_WINTUN_TIMING").is_some() {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        eprintln!(
            "pdalink-wintun timing epoch_ms={} elapsed_ms={} stage={stage}",
            epoch.as_millis(),
            elapsed.as_millis()
        );
    }
}

pub fn timed<T>(stage: &str, operation: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = operation();
    timing(stage, start.elapsed());
    result
}

async fn timed_async<T>(stage: &str, operation: impl Future<Output = T>) -> T {
    let start = Instant::now();
    let result = operation.await;
    timing(stage, start.elapsed());
    result
}

struct LoadedWintun(HMODULE);

impl LoadedWintun {
    fn open(path: &Path) -> io::Result<Self> {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // The path is absolute and verified against the pinned official binary.
        // Keep the loader reference until tun has opened the same DLL for its adapter.
        unsafe {
            LoadLibraryExW(
                windows::core::PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map(Self)
        .map_err(|error| io::Error::other(format!("Loading the Wintun DLL failed ({error})")))
    }
}

impl Drop for LoadedWintun {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

fn verified_wintun_dll() -> io::Result<PathBuf> {
    // The hashes below come from the pinned official archive used by windows_wintun_setup.ps1.
    let (architecture, expected) = match std::env::consts::ARCH {
        "x86_64" => (
            "amd64",
            "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce",
        ),
        "aarch64" => (
            "arm64",
            "f7ba89005544be9d85231a9e0d5f23b2d15b3311667e2dad0debd344918a3f80",
        ),
        "x86" => (
            "x86",
            "d694fa46ab4cfebcb2632d094c7aa97278eef2f8052438621766d863ae98a931",
        ),
        _ => {
            return Err(io::Error::other(
                "This processor is unsupported by PdaLink Wintun",
            ));
        }
    };
    let folder = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None) }
        .map_err(io::Error::other)?;
    use std::os::windows::ffi::OsStringExt;
    let root = unsafe { std::ffi::OsString::from_wide(folder.as_wide()) };
    unsafe { CoTaskMemFree(Some(folder.0.cast())) };
    let mut path = PathBuf::from(root);
    for component in ["PdaLink", "wintun", "0.14.1", architecture, "wintun.dll"] {
        path.push(component);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                io::Error::other("Wintun is missing. Run the PdaLink Wintun setup first")
            } else {
                error
            }
        })?;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other(
                "The Wintun installation contains a reparse point",
            ));
        }
    }
    let file = File::open(&path)?;
    const MAXIMUM_DLL_BYTES: u64 = 2 * 1024 * 1024;
    let mut dll = Vec::new();
    file.take(MAXIMUM_DLL_BYTES + 1).read_to_end(&mut dll)?;
    if dll.len() as u64 > MAXIMUM_DLL_BYTES || format!("{:x}", Sha256::digest(&dll)) != expected {
        return Err(io::Error::other(
            "Wintun DLL does not match the official pinned release",
        ));
    }
    Ok(path)
}

fn route_interface(destination: Ipv4Addr) -> io::Result<u32> {
    let mut route = MIB_IPFORWARDROW::default();
    let status =
        unsafe { GetBestRoute(u32::from_ne_bytes(destination.octets()), None, &mut route) };
    check(WIN32_ERROR(status))?;
    Ok(route.dwForwardIfIndex)
}

fn add_split_route(
    network: &mut RouteDnsGuard,
    luid: NET_LUID_LH,
    destination: Ipv4Addr,
) -> io::Result<()> {
    let mut route = MIB_IPFORWARD_ROW2::default();
    unsafe { InitializeIpForwardEntry(&mut route) };
    route.InterfaceLuid = luid;
    route.DestinationPrefix.Prefix = sockaddr(destination);
    route.DestinationPrefix.PrefixLength = 1;
    route.SitePrefixLength = 0;
    route.NextHop = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.Metric = 5;
    route.Protocol = MIB_IPPROTO_NETMGMT;
    route.Loopback = false;
    route.AutoconfigureAddress = false;
    route.Publish = false;

    // A conflicting row must not be removed if this call fails to create it.
    check(unsafe { CreateIpForwardEntry2(&route) })?;
    network.apply(
        || Ok(()),
        move || removed(unsafe { DeleteIpForwardEntry2(&route) }),
    )
}

fn removed(status: WIN32_ERROR) -> io::Result<()> {
    match status {
        ERROR_FILE_NOT_FOUND | ERROR_NOT_FOUND => Ok(()),
        status => check(status),
    }
}

fn sockaddr(address: Ipv4Addr) -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(address.octets()),
                },
            },
            ..Default::default()
        },
    }
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status.0 == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status.0 as i32))
    }
}
