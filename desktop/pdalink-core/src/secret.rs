use std::fmt;
#[cfg(unix)]
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

#[derive(Clone, Eq, PartialEq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(crate) fn from_buffer(value: Zeroizing<String>) -> Self {
        Self(value)
    }

    /// Borrow a secret only for parsing or passing it to a platform API.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    #[cfg(unix)]
    pub fn read_private(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        const LIMIT: usize = 4096;
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments and no memory preconditions.
        let user = unsafe { libc::geteuid() };
        if !metadata.is_file() || metadata.mode() & 0o7777 != 0o600 || metadata.uid() != user {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a user-owned regular credential file with mode 0600",
            ));
        }
        let mut data = Zeroizing::new([0u8; LIMIT + 1]);
        let mut used = 0;
        while used <= LIMIT {
            let count = file.read(&mut data[used..])?;
            if count == 0 {
                break;
            }
            used += count;
        }
        if used > LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "credential file exceeds size limit",
            ));
        }
        let value = std::str::from_utf8(&data[..used]).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "credential file is not UTF-8")
        })?;
        Ok(Self::new(value.to_owned()))
    }

    #[cfg(unix)]
    pub fn write_private(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let directory = parent.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        fs::create_dir_all(&directory)?;
        tempfile::Builder::new()
            .prefix(".pdalink-")
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(directory)
            .and_then(|mut file| {
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))?;
                file.write_all(self.expose().as_bytes())?;
                file.as_file().sync_all()?;
                file.persist(path)?;
                Ok(())
            })
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}
