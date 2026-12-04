use std::ffi::c_void;
use std::fmt::Write as _;
use std::io;
use std::net::Ipv4Addr;
use std::ptr;
use std::slice;

use pdalink_core::{ConnectionProfile, Security};
use windows::Win32::Foundation::{ERROR_INVALID_STATE, ERROR_NOT_FOUND, HANDLE};
use windows::Win32::NetworkManagement::{IpHelper::*, Ndis::NET_LUID_LH, WiFi::*};
use windows::Win32::System::Com::CoCreateGuid;
use windows::core::{GUID, PCWSTR};
use zeroize::Zeroizing;

pub struct WlanSession {
    client: WlanHandle,
    interface: GUID,
    index: u32,
    profile_name: Vec<u16>,
    ssid: Vec<u8>,
    profile_installed: bool,
}

impl WlanSession {
    pub fn start(profile: &ConnectionProfile) -> io::Result<Self> {
        let client = WlanHandle::open()?;
        let interface = client.select_interface()?;
        let index = interface_index(&interface)?;
        let mut ssid_hex = String::with_capacity(profile.ssid.len() * 2);
        for byte in profile.ssid.bytes() {
            write!(ssid_hex, "{byte:02x}").expect("writing to String cannot fail");
        }
        // CoCreateGuid needs no caller-supplied memory or COM initialization.
        let instance = unsafe { CoCreateGuid() }.map_err(io::Error::other)?;
        let name = format!("PdaLink-Rust-{ssid_hex}-{:032x}", instance.to_u128());
        let xml = profile_xml(profile, &name, &ssid_hex);
        let mut reason = 0;
        // WlanSetProfile copies and protects the per-user profile key before returning.
        let code = unsafe {
            WlanSetProfile(
                client.0,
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
        if code != 0 {
            return Err(io::Error::other(format!(
                "WlanSetProfile failed ({code}, reason {reason})"
            )));
        }

        let session = Self {
            client,
            interface,
            index,
            profile_name: name.encode_utf16().chain([0]).collect(),
            ssid: profile.ssid.as_bytes().to_vec(),
            profile_installed: true,
        };
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(session.profile_name.as_ptr()),
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        // The session owns the NUL-terminated profile name and all call arguments.
        wlan_result("WlanConnect", unsafe {
            WlanConnect(session.client.0, &session.interface, &params, None)
        })?;
        Ok(session)
    }

    pub fn associated(&self) -> io::Result<bool> {
        let mut len = 0;
        let mut pointer = ptr::null_mut();
        // The OS allocates the response and supplies its size and ownership to us.
        let status = unsafe {
            WlanQueryInterface(
                self.client.0,
                &self.interface,
                wlan_intf_opcode_current_connection,
                None,
                &mut len,
                &mut pointer,
                None,
            )
        };
        let data = WlanMemory(pointer);
        if status == ERROR_INVALID_STATE.0 {
            return Ok(false);
        }
        wlan_result("WlanQueryInterface", status)?;
        if data.0.is_null() || (len as usize) < size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
            return Err(io::Error::other("Invalid WLAN connection information"));
        }
        // The successful current-connection query returned this documented structure.
        let attrs = unsafe { &*data.0.cast::<WLAN_CONNECTION_ATTRIBUTES>() };
        let ssid = &attrs.wlanAssociationAttributes.dot11Ssid;
        let current_profile = attrs
            .strProfileName
            .split_inclusive(|character| *character == 0)
            .next()
            .unwrap_or_default();
        Ok(attrs.isState == wlan_interface_state_connected
            && current_profile == self.profile_name
            && ssid.ucSSID.get(..ssid.uSSIDLength as usize) == Some(self.ssid.as_slice()))
    }

    pub fn has_direct_route(&self, endpoint: Ipv4Addr) -> io::Result<bool> {
        let mut route = MIB_IPFORWARDROW::default();
        // GetBestRoute interprets the destination as an IPv4 address in network byte order.
        wlan_result("GetBestRoute", unsafe {
            GetBestRoute(u32::from_ne_bytes(endpoint.octets()), None, &mut route)
        })?;
        Ok(route.dwForwardIfIndex == self.index && route.dwForwardNextHop == 0)
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if !self.profile_installed {
            return Ok(());
        }
        if self.associated()? {
            // The current connection matched this session's profile and SSID.
            wlan_result("WlanDisconnect", unsafe {
                WlanDisconnect(self.client.0, &self.interface, None)
            })?;
        }
        // Drop only the profile this session installed on its selected interface.
        let code = unsafe {
            WlanDeleteProfile(
                self.client.0,
                &self.interface,
                PCWSTR(self.profile_name.as_ptr()),
                None,
            )
        };
        if code == 0 || code == ERROR_NOT_FOUND.0 {
            self.profile_installed = false;
        } else {
            wlan_result("WlanDeleteProfile", code)?;
        }
        Ok(())
    }
}

impl Drop for WlanSession {
    fn drop(&mut self) {
        let _ = self.stop();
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
        entries
            .iter()
            .find(|entry| entry.isState == wlan_interface_state_disconnected)
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.isState == wlan_interface_state_connected)
            })
            .map(|entry| entry.InterfaceGuid)
            .ok_or_else(|| io::Error::other("No available WLAN interface"))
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

fn wlan_result(operation: &str, status: u32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("{operation} failed ({status})")))
    }
}

fn interface_index(interface: &GUID) -> io::Result<u32> {
    let mut luid = NET_LUID_LH::default();
    let mut index = 0;
    // Both IP Helper output pointers reference initialized storage.
    unsafe {
        wlan_result(
            "ConvertInterfaceGuidToLuid",
            ConvertInterfaceGuidToLuid(interface, &mut luid).0,
        )?;
        wlan_result(
            "ConvertInterfaceLuidToIndex",
            ConvertInterfaceLuidToIndex(&luid, &mut index).0,
        )?;
    }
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
