use std::fs::{self, File};
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;

use pdalink_tun::RouteDnsGuard;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tun::AbstractDevice;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, WIN32_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    CreateIpForwardEntry2, DeleteIpForwardEntry2, GetBestRoute, InitializeIpForwardEntry,
    MIB_IPFORWARD_ROW2, MIB_IPFORWARDROW,
};
use windows::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, MIB_IPPROTO_NETMGMT, SOCKADDR_IN, SOCKADDR_INET,
};
use windows::Win32::System::Com::{CoCreateGuid, CoTaskMemFree};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

const MTU: u16 = 1500;
const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 255, 254, 2);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 255, 254, 1);
const SPLIT_DEFAULTS: [Ipv4Addr; 2] = [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(128, 0, 0, 0)];

pub struct Tunnel {
    network: RouteDnsGuard,
    device: tun::AsyncDevice,
}

impl Tunnel {
    pub fn start(proxy: Ipv4Addr, wifi_index: u32) -> io::Result<Self> {
        let dll = verified_wintun_dll()?;
        let guid = unsafe { CoCreateGuid() }.map_err(io::Error::other)?;
        let mut config = tun::Configuration::default();
        config
            .tun_name(format!("PdaLink-Rust-{:032x}", guid.to_u128()))
            .address(ADDRESS)
            .netmask(Ipv4Addr::new(255, 255, 255, 252))
            .mtu(MTU)
            .metric(5)
            .up()
            .platform_config(|platform| {
                platform.wintun_file(dll);
                platform.dns_servers(&[DNS.into()]);
                platform.device_guid(guid.to_u128());
            });
        let device = tun::create_as_async(&config).map_err(|error| {
            io::Error::other(format!(
                "Cannot configure Wintun. Use an elevated PdaLink process ({error})"
            ))
        })?;
        let interface = device.tun_index().map_err(io::Error::other)? as u32;
        if interface == wifi_index || interface == 0 || route_interface(proxy)? != wifi_index {
            return Err(io::Error::other(
                "The Android proxy route did not select the Wi-Fi adapter",
            ));
        }
        let mut network = RouteDnsGuard::default();
        for destination in SPLIT_DEFAULTS {
            add_split_route(&mut network, interface, destination)?;
        }
        if route_interface(proxy)? != wifi_index
            || route_interface(DNS)? != interface
            || route_interface(Ipv4Addr::new(1, 1, 1, 1))? != interface
            || route_interface(Ipv4Addr::new(208, 67, 222, 222))? != interface
        {
            return Err(io::Error::other(
                "Wintun routes did not select the expected interfaces",
            ));
        }
        Ok(Self { network, device })
    }

    pub async fn run(self, proxy: SocketAddrV4, cancel: &CancellationToken) -> io::Result<()> {
        pdalink_tun::run(self.device, MTU, proxy, DNS, self.network, cancel)
            .await
            .map(|_| ())
            .map_err(io::Error::other)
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
    interface: u32,
    destination: Ipv4Addr,
) -> io::Result<()> {
    let mut route = MIB_IPFORWARD_ROW2::default();
    unsafe { InitializeIpForwardEntry(&mut route) };
    route.InterfaceIndex = interface;
    route.DestinationPrefix.Prefix = sockaddr(destination);
    route.DestinationPrefix.PrefixLength = 1;
    route.NextHop = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.Metric = 5;
    route.Protocol = MIB_IPPROTO_NETMGMT;
    route.Loopback = false;
    route.AutoconfigureAddress = false;
    route.Publish = false;

    // These rows belong solely to the adapter created for this session.
    network.apply(
        move || check(unsafe { CreateIpForwardEntry2(&route) }),
        move || match unsafe { DeleteIpForwardEntry2(&route) } {
            ERROR_FILE_NOT_FOUND | ERROR_NOT_FOUND => Ok(()),
            status => check(status),
        },
    )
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
