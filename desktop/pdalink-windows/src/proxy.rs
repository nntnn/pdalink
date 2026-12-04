use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use pdalink_core::ProxyEndpoint;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Networking::WinInet::*;
use windows::core::PWSTR;

const PAC_FLAGS: u32 = PROXY_TYPE_DIRECT | PROXY_TYPE_AUTO_PROXY_URL;
const OWNER: &str = "pdalink-rust-wininet";
const LIST_SIZE: u32 = size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32;

pub struct ProxyLease {
    journal: PathBuf,
    applied: Settings,
    active: bool,
}

impl ProxyLease {
    pub fn install(journal: &Path, endpoint: ProxyEndpoint) -> io::Result<Self> {
        let before = Settings::query()?;
        let applied = Settings {
            flags: PAC_FLAGS,
            pac: endpoint.pac_url().encode_utf16().collect(),
        };
        let snapshot = Snapshot {
            owner: OWNER.to_owned(),
            version: 1,
            before,
            applied,
        };
        let directory = journal
            .parent()
            .ok_or_else(|| io::Error::other("Invalid state path"))?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &snapshot)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(journal)?;

        let latest = Settings::query();
        if !latest
            .as_ref()
            .is_ok_and(|current| *current == snapshot.before)
        {
            fs::remove_file(journal)?;
            latest?;
            return Err(io::Error::other(
                "WinINET settings changed before PdaLink applied its PAC",
            ));
        }
        let apply = snapshot.applied.set().and_then(|()| {
            if Settings::query()? == snapshot.applied {
                Ok(())
            } else {
                Err(io::Error::other("WinINET did not retain the PdaLink PAC"))
            }
        });
        if let Err(apply_error) = apply {
            return match recover(journal) {
                Ok(()) => Err(apply_error),
                Err(restore_error) => Err(io::Error::other(format!(
                    "{apply_error}. WinINET recovery pending ({restore_error})"
                ))),
            };
        }
        Ok(Self {
            journal: journal.to_path_buf(),
            applied: snapshot.applied,
            active: true,
        })
    }

    pub fn verify(&self) -> io::Result<()> {
        if Settings::query()? == self.applied {
            Ok(())
        } else {
            Err(io::Error::other("WinINET settings changed outside PdaLink"))
        }
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if self.active {
            recover(&self.journal)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for ProxyLease {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub fn recover(journal: &Path) -> io::Result<()> {
    let snapshot = match Snapshot::read(journal) {
        Ok(snapshot) => snapshot,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let current = Settings::query()?;
    if !snapshot.may_restore(&current) {
        return Err(io::Error::other(
            "WinINET settings changed outside PdaLink. Restore state was retained",
        ));
    }
    if current != snapshot.before {
        snapshot.before.set()?;
    } else {
        // Retrying after a partial restore must still send the system update.
        notify()?;
    }
    if Settings::query()? != snapshot.before {
        return Err(io::Error::other("WinINET settings did not restore"));
    }
    fs::remove_file(journal)
}

#[derive(Deserialize, Serialize)]
struct Snapshot {
    owner: String,
    version: u32,
    before: Settings,
    applied: Settings,
}

impl Snapshot {
    fn read(path: &Path) -> io::Result<Self> {
        const LIMIT: u64 = 1_048_576;
        let file = File::open(path)?;
        if file.metadata()?.len() > LIMIT {
            return Err(io::Error::other("WinINET restore state is too large"));
        }
        let snapshot: Self = serde_json::from_reader(file.take(LIMIT))?;
        if snapshot.owner != OWNER
            || snapshot.version != 1
            || snapshot.applied.flags != PAC_FLAGS
            || snapshot.before.pac.contains(&0)
            || snapshot.applied.endpoint().is_none()
        {
            return Err(io::Error::other("Invalid WinINET restore state"));
        }
        Ok(snapshot)
    }

    fn may_restore(&self, current: &Settings) -> bool {
        // Each owned setting can be either original or applied after partial failure.
        (current.flags == self.before.flags || current.flags == self.applied.flags)
            && (current.pac == self.before.pac || current.pac == self.applied.pac)
    }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct Settings {
    flags: u32,
    pac: Vec<u16>,
}

impl Settings {
    fn endpoint(&self) -> Option<ProxyEndpoint> {
        let url = String::from_utf16(&self.pac).ok()?;
        let endpoint = url
            .strip_suffix("/proxy.pac")?
            .parse::<ProxyEndpoint>()
            .ok()?;
        (endpoint.address().ip().is_private() && endpoint.pac_url() == url).then_some(endpoint)
    }

    fn query() -> io::Result<Self> {
        let mut options = [
            INTERNET_PER_CONN_OPTIONW {
                dwOption: INTERNET_PER_CONN(INTERNET_PER_CONN_FLAGS_UI),
                ..Default::default()
            },
            INTERNET_PER_CONN_OPTIONW {
                dwOption: INTERNET_PER_CONN_AUTOCONFIG_URL,
                ..Default::default()
            },
        ];
        let mut list = option_list(&mut options);
        let mut length = LIST_SIZE;
        // pszConnection is NULL for the user's default LAN connection.
        let result = unsafe {
            InternetQueryOptionW(
                None,
                INTERNET_OPTION_PER_CONNECTION_OPTION,
                Some((&raw mut list).cast()),
                &mut length,
            )
        };
        // The second option is a PWSTR initialized to NULL before the call. WinINET
        // owns its allocation until this query returns it for the caller to free.
        let url = GlobalString(unsafe { options[1].Value.pszValue });
        result.map_err(io::Error::other)?;
        let flags = unsafe { options[0].Value.dwValue };
        let pac = if url.0.is_null() {
            Vec::new()
        } else {
            // WinINET supplies a NUL-terminated UTF-16 string.
            unsafe { url.0.as_wide() }.to_vec()
        };
        Ok(Self { flags, pac })
    }

    fn set(&self) -> io::Result<()> {
        let mut pac = self.pac.clone();
        pac.push(0);
        // Set only the user preference flags and PAC URL. Keep any manual proxy
        // server and bypass list stored in WinINET untouched.
        let mut options = [
            INTERNET_PER_CONN_OPTIONW {
                dwOption: INTERNET_PER_CONN_FLAGS,
                Value: INTERNET_PER_CONN_OPTIONW_0 {
                    dwValue: self.flags,
                },
            },
            INTERNET_PER_CONN_OPTIONW {
                dwOption: INTERNET_PER_CONN_AUTOCONFIG_URL,
                Value: INTERNET_PER_CONN_OPTIONW_0 {
                    pszValue: PWSTR(pac.as_mut_ptr()),
                },
            },
        ];
        let list = option_list(&mut options);
        // All client-provided data stays alive until this synchronous call returns.
        unsafe {
            InternetSetOptionW(
                None,
                INTERNET_OPTION_PER_CONNECTION_OPTION,
                Some((&raw const list).cast()),
                LIST_SIZE,
            )
        }
        .map_err(io::Error::other)?;
        notify()
    }
}

fn option_list(options: &mut [INTERNET_PER_CONN_OPTIONW]) -> INTERNET_PER_CONN_OPTION_LISTW {
    INTERNET_PER_CONN_OPTION_LISTW {
        dwSize: LIST_SIZE,
        dwOptionCount: options.len() as u32,
        pOptions: options.as_mut_ptr(),
        ..Default::default()
    }
}

fn notify() -> io::Result<()> {
    for option in [INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
        // These notifications use a NULL handle and no buffer.
        unsafe { InternetSetOptionW(None, option, None, 0) }.map_err(io::Error::other)?;
    }
    Ok(())
}

struct GlobalString(PWSTR);

impl Drop for GlobalString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // Microsoft documents GlobalFree for strings allocated by this query.
            let _ = unsafe { GlobalFree(Some(HGLOBAL(self.0.0.cast()))) };
        }
    }
}

pub fn check_https(journal: &Path) -> io::Result<u32> {
    let snapshot = Snapshot::read(journal)?;
    if Settings::query()? != snapshot.applied {
        return Err(io::Error::other(
            "WinINET is not using the PdaLink PAC settings",
        ));
    }
    let session = InternetHandle::new(unsafe {
        InternetOpenW(
            windows::core::w!("PdaLink WinINET probe"),
            INTERNET_OPEN_TYPE_PRECONFIG.0,
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            0,
        )
    })?;
    let timeout: u32 = 8_000;
    for option in [
        INTERNET_OPTION_CONNECT_TIMEOUT,
        INTERNET_OPTION_SEND_TIMEOUT,
        INTERNET_OPTION_RECEIVE_TIMEOUT,
    ] {
        unsafe {
            InternetSetOptionW(
                Some(session.0),
                option,
                Some((&raw const timeout).cast()),
                size_of::<u32>() as u32,
            )
        }
        .map_err(io::Error::other)?;
    }
    let request = InternetHandle::new(unsafe {
        InternetOpenUrlW(
            session.0,
            windows::core::w!("https://example.com/"),
            None,
            INTERNET_FLAG_RELOAD
                | INTERNET_FLAG_NO_CACHE_WRITE
                | INTERNET_FLAG_NO_AUTO_REDIRECT
                | INTERNET_FLAG_NO_COOKIES
                | INTERNET_FLAG_NO_UI,
            None,
        )
    })?;
    let mut code: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    unsafe {
        HttpQueryInfoW(
            request.0,
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            Some((&raw mut code).cast()),
            &mut size,
            None,
        )
    }
    .map_err(io::Error::other)?;
    if !(200..400).contains(&code) {
        return Err(io::Error::other(format!("WinINET HTTPS returned {code}")));
    }
    let mut flags = 0_u32;
    let mut size = size_of::<u32>() as u32;
    unsafe {
        InternetQueryOptionW(
            Some(request.0),
            INTERNET_OPTION_REQUEST_FLAGS,
            Some((&raw mut flags).cast()),
            &mut size,
        )
    }
    .map_err(io::Error::other)?;
    if flags & INTERNET_REQFLAG_VIA_PROXY == 0 || flags & INTERNET_REQFLAG_FROM_CACHE != 0 {
        return Err(io::Error::other(
            "WinINET did not make a network request through the PAC proxy",
        ));
    }
    Ok(code)
}

struct InternetHandle(*mut std::ffi::c_void);

impl InternetHandle {
    fn new(handle: *mut std::ffi::c_void) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        let _ = unsafe { InternetCloseHandle(self.0) };
    }
}
