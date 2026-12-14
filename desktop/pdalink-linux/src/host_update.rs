use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use pdalink_core::HostUpdateStatus;
use ring::signature::{ED25519, UnparsedPublicKey};
use rustix::{
    fs::OFlags,
    time::{ClockId, clock_gettime},
};
use semver::{BuildMetadata, Version};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempPath};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::aoa::{
    HOST_BUNDLE_CHUNK_SIZE, HOST_BUNDLE_SIZE_LIMIT, HostBundle, HostBundleItem, HostBundleOffer,
};

pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const UPDATER_VERSION: &str = "0.1.0";

const TARGET: &str = "linux-x86_64";
const MAX_MANIFEST: usize = 4096;
const SIGNATURE_SIZE: usize = 64;
const MAX_PROBE_OUTPUT: u64 = 256;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const BACKOFF_SECONDS: u64 = 3600;
const HEALTH_SECONDS: i64 = 120;
const MAX_ATTEMPTS: u8 = 2;
const PUBLIC_KEY: &str = include_str!("../keys/host-bundle.pub");

pub fn is_newer(version: &str) -> bool {
    newer_than(version, HOST_VERSION)
}

fn newer_than(version: &str, current: &str) -> bool {
    match (Version::parse(version), Version::parse(current)) {
        (Ok(version), Ok(current)) => version.cmp_precedence(&current).is_gt(),
        _ => false,
    }
}

fn version_without_build(version: &str) -> String {
    let Ok(mut parsed) = Version::parse(version) else {
        return version.into();
    };
    parsed.build = BuildMetadata::EMPTY;
    parsed.to_string()
}

pub fn observe(offer: Option<&HostBundleOffer>) -> HostUpdateStatus {
    let mut status = HostUpdateStatus {
        current: HOST_VERSION.into(),
        offered: offer.map(|value| value.version.clone()),
        state: "idle".into(),
        last_error: None,
    };
    if offer.is_some_and(|value| is_newer(&value.version)) {
        status.state = "available".into();
    }
    status
}

#[derive(Deserialize)]
struct Manifest {
    bundle_version: String,
    git_commit: String,
    target: String,
    sha256: String,
    size: u64,
    min_updater_version: String,
    created_at: String,
}

impl Manifest {
    fn verified(
        message: &[u8],
        signature: &[u8],
        public_key: &[u8],
        offer: &HostBundleOffer,
    ) -> io::Result<Self> {
        if signature.len() != SIGNATURE_SIZE
            || UnparsedPublicKey::new(&ED25519, public_key)
                .verify(message, signature)
                .is_err()
        {
            return Err(invalid("host bundle manifest signature is invalid"));
        }
        let manifest: Self = serde_json::from_slice(message)?;
        if !cfg!(target_arch = "x86_64") || manifest.target != TARGET {
            return Err(invalid("host bundle target does not match linux-x86_64"));
        }
        if !is_newer(&manifest.bundle_version)
            || manifest.bundle_version != offer.version
            || manifest.sha256 != offer.sha256
            || manifest.size != offer.size
        {
            return Err(invalid(
                "signed host bundle does not match the offered update",
            ));
        }
        let min = Version::parse(&manifest.min_updater_version)
            .map_err(|_| invalid("invalid minimum updater version"))?;
        let updater = Version::parse(UPDATER_VERSION).map_err(io::Error::other)?;
        if updater.cmp_precedence(&min).is_lt() {
            return Err(invalid("host bundle requires a newer updater"));
        }
        if !matches!(manifest.git_commit.len(), 40 | 64)
            || !is_lower_hex(&manifest.git_commit)
            || manifest.created_at.is_empty()
            || manifest.size < 64
            || manifest.size > HOST_BUNDLE_SIZE_LIMIT
            || manifest.sha256.len() != 64
            || !is_lower_hex(&manifest.sha256)
        {
            return Err(invalid("invalid host bundle manifest metadata"));
        }
        Ok(manifest)
    }
}

fn trusted_key() -> io::Result<[u8; 32]> {
    // RFC 8410 SubjectPublicKeyInfo prefix for Ed25519 followed by the 32-byte public key.
    const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
    let pem = PUBLIC_KEY
        .trim_end()
        .strip_prefix("-----BEGIN PUBLIC KEY-----\n")
        .and_then(|text| text.strip_suffix("\n-----END PUBLIC KEY-----"))
        .ok_or_else(|| invalid("invalid embedded Ed25519 public key"))?;
    let der = STANDARD
        .decode(pem.lines().collect::<String>())
        .map_err(|_| invalid("invalid embedded Ed25519 public key"))?;
    der.strip_prefix(ED25519_SPKI)
        .and_then(|value| value.try_into().ok())
        .ok_or_else(|| invalid("invalid embedded Ed25519 public key"))
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

trait BundleSource {
    async fn read(
        &self,
        item: HostBundleItem,
        offset: u64,
        max_len: usize,
    ) -> io::Result<Option<Vec<u8>>>;
}

impl BundleSource for HostBundle<'_> {
    async fn read(
        &self,
        item: HostBundleItem,
        offset: u64,
        max_len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        HostBundle::read(self, item, offset, max_len).await
    }
}

async fn read_small(
    source: &impl BundleSource,
    item: HostBundleItem,
    max: usize,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let max_len = max - bytes.len() + 1;
        match source.read(item, bytes.len() as u64, max_len).await? {
            None => return Ok(bytes),
            Some(chunk) if !chunk.is_empty() && chunk.len() < max_len => bytes.extend(chunk),
            _ => return Err(invalid("host bundle control object exceeds its limit")),
        }
    }
}

async fn fetch_binary(
    source: &impl BundleSource,
    manifest: &Manifest,
    staged: &mut File,
) -> io::Result<()> {
    let mut sha256 = Sha256::new();
    let mut offset = 0;
    while offset < manifest.size {
        let max_len = (manifest.size - offset).min(HOST_BUNDLE_CHUNK_SIZE as u64) as usize;
        let Some(chunk) = source.read(HostBundleItem::Binary, offset, max_len).await? else {
            return Err(invalid("host bundle transfer was truncated"));
        };
        if chunk.is_empty() || chunk.len() > max_len {
            return Err(invalid("invalid host bundle chunk length"));
        }
        staged.write_all(&chunk)?;
        sha256.update(&chunk);
        offset += chunk.len() as u64;
    }
    if source
        .read(HostBundleItem::Binary, offset, 1)
        .await?
        .is_some()
    {
        return Err(invalid("host bundle exceeds its signed size"));
    }
    if format!("{:x}", sha256.finalize()) != manifest.sha256 {
        return Err(invalid("host bundle SHA-256 does not match"));
    }
    Ok(())
}

fn check_elf(path: &Path) -> io::Result<()> {
    let mut header = [0; 64];
    File::open(path)?.read_exact(&mut header)?;
    if header[..7] != *b"\x7fELF\x02\x01\x01"
        || !matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3)
        || header[18..24] != [62, 0, 1, 0, 0, 0]
        || header[52..54] != [64, 0]
    {
        return Err(invalid("host bundle is not an x86-64 Linux ELF executable"));
    }
    Ok(())
}

async fn check_version(path: &Path, version: &str) -> io::Result<()> {
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("the child has piped stdout");
    timeout(PROBE_TIMEOUT, async {
        let mut output = Vec::new();
        (&mut stdout)
            .take(MAX_PROBE_OUTPUT + 1)
            .read_to_end(&mut output)
            .await?;
        if output.len() as u64 > MAX_PROBE_OUTPUT {
            return Err(invalid("host bundle --version output is too long"));
        }
        let exit = child.wait().await?;
        let text = std::str::from_utf8(&output)
            .map_err(|_| invalid("host bundle --version output is invalid"))?;
        if !exit.success() || text.trim_end() != format!("pdalink {version}") {
            return Err(invalid(
                "staged host bundle --version does not match the manifest",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "host bundle --version timed out"))?
}

async fn prepare_executable(staged: NamedTempFile, version: &str) -> io::Result<TempPath> {
    check_elf(staged.path())?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    staged.as_file().sync_all()?;
    // A writable handle left open across execve would cause ETXTBSY.
    let staged = staged.into_temp_path();
    check_version(&staged, version).await?;
    Ok(staged)
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    fn from_path(path: &Path) -> io::Result<Self> {
        Self::from_metadata(fs::symlink_metadata(path)?)
    }

    fn from_metadata(metadata: fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(invalid("host update requires a regular executable file"));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct HealthDeadline {
    boot_id: String,
    seconds: i64,
    nanos: u32,
}

impl HealthDeadline {
    fn begin() -> io::Result<Self> {
        let now = clock_gettime(ClockId::Boottime);
        Ok(Self {
            boot_id: boot_id()?,
            seconds: now.tv_sec + HEALTH_SECONDS,
            nanos: now.tv_nsec as u32,
        })
    }

    fn expired(&self) -> io::Result<bool> {
        let now = clock_gettime(ClockId::Boottime);
        Ok(
            (now.tv_sec, now.tv_nsec as u32) >= (self.seconds, self.nanos)
                || self.boot_id != boot_id()?,
        )
    }
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .into())
}

#[derive(Deserialize, Serialize)]
struct Pending {
    version: String,
    previous: FileId,
    candidate: FileId,
    attempts: u8,
    deadline: Option<HealthDeadline>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Journal {
    pending: Option<Pending>,
    confirmed: Option<String>,
    blocked: BTreeSet<String>,
    backoff_until: u64,
    last_error: Option<String>,
}

impl Journal {
    fn status(&self, offer: Option<&HostBundleOffer>, enabled: bool) -> HostUpdateStatus {
        let mut status = observe(offer);
        status.last_error.clone_from(&self.last_error);
        status.state = if self.pending.is_some() {
            "pending"
        } else if !enabled {
            "disabled"
        } else if let Some(offer) = offer.filter(|value| is_newer(&value.version)) {
            if self
                .blocked
                .contains(&version_without_build(&offer.version))
            {
                "blocked"
            } else if self.backoff_until > epoch_seconds() {
                "backoff"
            } else {
                "eligible"
            }
        } else if self.confirmed.as_deref() == Some(HOST_VERSION) {
            "confirmed"
        } else {
            "idle"
        }
        .into();
        status
    }
}

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone)]
pub struct Store {
    executable: PathBuf,
}

impl Store {
    pub fn new(executable: PathBuf) -> Self {
        Self { executable }
    }

    fn dir(&self) -> io::Result<&Path> {
        self.executable
            .parent()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("host update requires an absolute executable path"))
    }

    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut name = self.executable.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn lock(&self) -> io::Result<File> {
        self.dir()?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(self.sibling(".update.lock"))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.mode() & 0o7777 != 0o600
            || metadata.uid() != uzers::get_effective_uid()
        {
            return Err(invalid("host update lock must be a private owner file"));
        }
        lock.lock()?;
        Ok(lock)
    }

    fn load(&self) -> io::Result<Journal> {
        let file = match File::open(self.sibling(".update.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Journal::default()),
            Err(error) => return Err(error),
        };
        Ok(serde_json::from_reader(io::BufReader::new(file))?)
    }

    fn write(&self, journal: &Journal) -> io::Result<()> {
        let mut temp = tempfile::Builder::new()
            .prefix(".pdalink-update-journal-")
            .tempfile_in(self.dir()?)?;
        serde_json::to_writer(temp.as_file_mut(), journal)?;
        temp.as_file().sync_all()?;
        temp.persist(self.sibling(".update.json"))
            .map_err(|error| error.error)?;
        self.sync_dir()
    }

    fn sync_dir(&self) -> io::Result<()> {
        File::open(self.dir()?)?.sync_all()
    }

    pub fn status(
        &self,
        offer: Option<&HostBundleOffer>,
        enabled: bool,
    ) -> io::Result<HostUpdateStatus> {
        Ok(self.load()?.status(offer, enabled))
    }

    pub async fn download_and_stage(
        &self,
        bundle: HostBundle<'_>,
        can_apply: impl FnOnce() -> bool,
    ) -> io::Result<bool> {
        let offer = bundle.offer();
        if self.status(Some(offer), true)?.state != "eligible" {
            return Ok(false);
        }
        let result = self.download(&bundle, offer, can_apply).await;
        if let Err(error) = &result {
            if let Err(record_error) = self.record_failure(&offer.version, error) {
                eprintln!("AOA host update could not record backoff: {record_error}");
            }
        }
        result
    }

    async fn download(
        &self,
        source: &impl BundleSource,
        offer: &HostBundleOffer,
        can_apply: impl FnOnce() -> bool,
    ) -> io::Result<bool> {
        let (staged, manifest) = timeout(DOWNLOAD_TIMEOUT, async {
            let message = read_small(source, HostBundleItem::Manifest, MAX_MANIFEST).await?;
            let signature = read_small(source, HostBundleItem::Signature, SIGNATURE_SIZE).await?;
            let manifest = Manifest::verified(&message, &signature, &trusted_key()?, offer)?;
            let mut staged = tempfile::Builder::new()
                .prefix(".pdalink-update-binary-")
                .tempfile_in(self.dir()?)?;
            fetch_binary(source, &manifest, staged.as_file_mut()).await?;
            Ok::<_, io::Error>((staged, manifest))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "host bundle download timed out"))??;
        let staged = prepare_executable(staged, &manifest.bundle_version).await?;
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        if journal.status(Some(offer), true).state != "eligible" || !can_apply() {
            return Ok(false);
        }
        if FileId::from_path(&self.executable)?
            != FileId::from_metadata(fs::metadata("/proc/self/exe")?)?
        {
            return Err(invalid(
                "running executable differs from the pilot installation",
            ));
        }
        self.promote(staged, manifest.bundle_version, &mut journal)?;
        Ok(true)
    }

    pub fn record_failure(&self, version: &str, error: &io::Error) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        if journal.pending.is_none() {
            journal.backoff_until = epoch_seconds() + BACKOFF_SECONDS;
            journal.last_error = Some(error.to_string());
            self.write(&journal)?;
            eprintln!("AOA host update {version} failed: {error}; backing off for one hour");
        }
        Ok(())
    }

    fn promote(&self, staged: TempPath, version: String, journal: &mut Journal) -> io::Result<()> {
        let previous = FileId::from_path(&self.executable)?;
        let candidate = FileId::from_path(&staged)?;
        self.replace_with_link(&self.executable, &self.sibling(".prev"))?;
        journal.pending = Some(Pending {
            version,
            previous,
            candidate,
            attempts: 0,
            deadline: None,
        });
        journal.last_error = None;

        // The durable journal is published first. The startup guard can tell which
        // side of the executable rename it is on by inspecting the file identity.
        self.write(journal)?;
        if let Err(error) = staged.persist(&self.executable) {
            journal.pending = None;
            self.write(journal)?;
            return Err(error.error);
        }
        if let Err(error) = self.sync_dir() {
            // The new path is already visible. Continue through the startup guard
            // so a directory sync failure cannot leave the old process running
            // with a pending replacement and no health deadline.
            eprintln!("AOA host update executable directory sync failed: {error}");
        }
        Ok(())
    }

    fn replace_with_link(&self, source: &Path, dest: &Path) -> io::Result<()> {
        let temp = tempfile::Builder::new()
            .prefix(".pdalink-update-link-")
            .tempdir_in(self.dir()?)?;
        let link = temp.path().join("executable");
        File::open(source)?.sync_all()?;
        fs::hard_link(source, &link)?;
        File::open(temp.path())?.sync_all()?;
        fs::rename(link, dest)?;
        self.sync_dir()?;
        File::open(temp.path())?.sync_all()
    }

    pub fn before_start(&self) -> io::Result<()> {
        if self.load()?.pending.is_none() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        let Some(pending) = &mut journal.pending else {
            return Ok(());
        };
        let installed = FileId::from_path(&self.executable)?;
        if installed == pending.previous {
            // An interruption before promotion, or after restoring .prev.
            journal.pending = None;
            return self.write(&journal);
        }
        if installed != pending.candidate {
            return Err(invalid("pilot binary changed during a pending host update"));
        }
        if journal
            .blocked
            .contains(&version_without_build(&pending.version))
        {
            return self.rollback(&mut journal, "interrupted host bundle rollback");
        }
        if pending.attempts >= MAX_ATTEMPTS {
            return self.rollback(&mut journal, "host bundle failed to start twice");
        }
        if let Some(deadline) = &pending.deadline {
            if deadline.expired()? {
                return self.rollback(&mut journal, "host bundle health timed out");
            }
        } else {
            pending.deadline = Some(HealthDeadline::begin()?);
        }
        pending.attempts += 1;
        self.write(&journal)
    }

    pub async fn watch(&self) -> io::Result<bool> {
        loop {
            let Some(pending) = self.load()?.pending else {
                return Ok(false);
            };
            let Some(deadline) = pending.deadline else {
                return Ok(false);
            };
            if deadline.expired()? {
                return self.watch_timeout();
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn watch_timeout(&self) -> io::Result<bool> {
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        let Some(pending) = &journal.pending else {
            return Ok(false);
        };
        if let Some(deadline) = &pending.deadline {
            if !deadline.expired()? {
                return Ok(false);
            }
        } else {
            return Err(invalid(
                "host bundle watchdog started before the startup guard",
            ));
        }
        self.rollback(&mut journal, "host bundle health timed out")?;
        Ok(true)
    }

    pub fn confirm(&self) -> io::Result<bool> {
        if self.load()?.pending.is_none() {
            return Ok(false);
        }
        let running = FileId::from_metadata(fs::metadata("/proc/self/exe")?)?;
        self.confirm_running(&running, HOST_VERSION)
    }

    fn confirm_running(&self, running: &FileId, version: &str) -> io::Result<bool> {
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        let Some(pending) = &journal.pending else {
            return Ok(false);
        };
        if pending.version != version
            || journal.blocked.contains(&version_without_build(version))
            || &pending.candidate != running
            || FileId::from_path(&self.executable)? != pending.candidate
        {
            return Ok(false);
        }
        let Some(deadline) = &pending.deadline else {
            return Ok(false);
        };
        if deadline.expired()? {
            return Ok(false);
        }
        journal.pending = None;
        journal.confirmed = Some(version.into());
        journal.last_error = None;
        self.write(&journal)?;
        eprintln!("AOA host update {version} confirmed");
        Ok(true)
    }

    fn rollback(&self, journal: &mut Journal, reason: &str) -> io::Result<()> {
        let pending = journal
            .pending
            .as_ref()
            .expect("rollback requires a pending update");
        let installed = FileId::from_path(&self.executable)?;
        let prev = self.sibling(".prev");
        if installed != pending.candidate || FileId::from_path(&prev)? != pending.previous {
            return Err(invalid(
                "pilot executable or rollback copy changed during the update",
            ));
        }
        let version = pending.version.clone();
        // Retain the pending record until the rename is durable. A guard restarted
        // during rollback will retry the rename or finish clearing the record.
        journal.blocked.insert(version_without_build(&version));
        if journal.last_error.is_none() {
            journal.last_error = Some(reason.into());
        }
        self.write(journal)?;
        self.replace_with_link(&prev, &self.executable)?;
        journal.pending = None;
        self.write(journal)?;
        eprintln!("AOA host update {version} rolled back and blocked: {reason}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    const NEXT: &str = "99.1.0";

    fn offer(bytes: &[u8]) -> HostBundleOffer {
        HostBundleOffer {
            version: NEXT.into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        }
    }

    fn signed_manifest(
        offer: &HostBundleOffer,
        target: &str,
        min_updater: &str,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let message = serde_json::to_vec(&json!({
            "bundle_version": offer.version,
            "git_commit": "a".repeat(40),
            "target": target,
            "sha256": offer.sha256,
            "size": offer.size,
            "min_updater_version": min_updater,
            "created_at": "2026-12-14T00:00:00Z",
        }))
        .unwrap();
        let key = Ed25519KeyPair::from_seed_unchecked(&[42; 32]).unwrap();
        let signature = key.sign(&message).as_ref().to_vec();
        let public_key = key.public_key().as_ref().to_vec();
        (message, signature, public_key)
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn signature_is_verified_before_parsing_or_checking_target() {
        assert_eq!(trusted_key().unwrap().len(), 32);
        let offer = offer(&[0; 64]);
        let (message, signature, key) = signed_manifest(&offer, TARGET, UPDATER_VERSION);
        assert!(Manifest::verified(&message, &signature, &key, &offer).is_ok());
        let error = |message: &[u8], signature: &[u8]| {
            Manifest::verified(message, signature, &key, &offer)
                .err()
                .unwrap()
                .to_string()
        };
        assert!(error(b"invalid JSON", &signature).contains("signature"));
        let mut changed = message.clone();
        changed.push(b' ');
        assert!(error(&changed, &signature).contains("signature"));
        assert!(error(&message, &[0; 64]).contains("signature"));
        let (other_target, signed, _) = signed_manifest(&offer, "linux-aarch64", UPDATER_VERSION);
        assert!(error(&other_target, &signed).contains("target"));
        let (needs_newer, signed, _) = signed_manifest(&offer, TARGET, NEXT);
        assert!(error(&needs_newer, &signed).contains("requires a newer updater"));
        let mut different_offer = offer.clone();
        different_offer.size += 1;
        assert!(Manifest::verified(&message, &signature, &key, &different_offer).is_err());
    }

    #[test]
    fn no_offer_equal_downgrade_and_build_metadata_do_not_download() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("pdalink-aoa"));
        assert_eq!(store.status(None, true).unwrap().state, "idle");
        let mut peer = offer(&[0; 64]);
        peer.version = "0.0.1".into();
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "idle");
        peer.version = HOST_VERSION.into();
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "idle");
        peer.version = format!("{HOST_VERSION}+build");
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "idle");
        peer.version = "99.01.0".into();
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "idle");
        peer.version = NEXT.into();
        assert_eq!(store.status(Some(&peer), false).unwrap().state, "disabled");
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "eligible");
        assert_eq!(observe(Some(&peer)).state, "available");
        assert!(!store.sibling(".update.json").exists());
        assert!(!store.sibling(".update.lock").exists());
    }

    #[test]
    fn failures_persist_one_hour_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("pdalink-aoa"));
        let peer = offer(&[0; 64]);
        let now = epoch_seconds();
        store
            .record_failure(NEXT, &invalid("checksum mismatch"))
            .unwrap();
        let status = store.status(Some(&peer), true).unwrap();
        let journal = store.load().unwrap();
        assert!(
            (now + BACKOFF_SECONDS..=epoch_seconds() + BACKOFF_SECONDS)
                .contains(&journal.backoff_until)
        );
        assert_eq!(status.state, "backoff");
        assert_eq!(status.last_error.as_deref(), Some("checksum mismatch"));
    }

    struct BinarySource<'a>(&'a [u8]);

    impl BundleSource for BinarySource<'_> {
        async fn read(
            &self,
            item: HostBundleItem,
            offset: u64,
            max_len: usize,
        ) -> io::Result<Option<Vec<u8>>> {
            assert!(matches!(item, HostBundleItem::Binary));
            assert!((1..=HOST_BUNDLE_CHUNK_SIZE).contains(&max_len));
            let offset = offset as usize;
            if offset >= self.0.len() {
                return Ok(None);
            }
            Ok(Some(
                self.0[offset..(offset + max_len).min(self.0.len())].to_vec(),
            ))
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn rejects_truncation_hash_mismatch_and_excess_bytes() {
        let data = vec![27; HOST_BUNDLE_CHUNK_SIZE + 96];
        let offer = offer(&data);
        let (message, signature, key) = signed_manifest(&offer, TARGET, UPDATER_VERSION);
        let manifest = Manifest::verified(&message, &signature, &key, &offer).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut mismatched = data.clone();
        mismatched[HOST_BUNDLE_CHUNK_SIZE + 80] ^= 1;
        let mut too_big = data.clone();
        too_big.push(0);
        for (bytes, message) in [
            (&data[..data.len() - 3], "truncated"),
            (&mismatched, "SHA-256"),
            (&too_big, "signed size"),
        ] {
            let mut staged = NamedTempFile::new_in(dir.path()).unwrap();
            let error = fetch_binary(&BinarySource(bytes), &manifest, staged.as_file_mut())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        let mut staged = NamedTempFile::new_in(dir.path()).unwrap();
        fetch_binary(&BinarySource(&data), &manifest, staged.as_file_mut())
            .await
            .unwrap();
        assert_eq!(fs::read(staged.path()).unwrap(), data);
    }

    #[tokio::test]
    async fn validates_elf_header_and_exact_version_probe() {
        let dir = tempfile::tempdir().unwrap();
        if cfg!(target_arch = "x86_64") {
            let mut staged = NamedTempFile::new_in(dir.path()).unwrap();
            io::copy(
                &mut File::open("/proc/self/exe").unwrap(),
                staged.as_file_mut(),
            )
            .unwrap();
            let path = staged.path().to_owned();
            // The Rust test binary runs, but its output cannot satisfy the version gate.
            let error = prepare_executable(staged, NEXT).await.unwrap_err();
            assert!(error.to_string().contains("does not match"), "{error}");
            assert!(!path.exists());
        }
        let path = dir.path().join("probe");
        fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' 'pdalink {NEXT}'\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_elf(&path).is_err());
        check_version(&path, NEXT).await.unwrap();
        assert!(check_version(&path, "99.0.0").await.is_err());
        fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' 'pdalink {NEXT}'\nexit 1\n"),
        )
        .unwrap();
        assert!(check_version(&path, NEXT).await.is_err());
    }

    fn transaction() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("pdalink-aoa");
        fs::write(&executable, "old binary").unwrap();
        let store = Store::new(executable);
        let mut candidate = NamedTempFile::new_in(dir.path()).unwrap();
        candidate.write_all(b"new binary").unwrap();
        candidate.as_file().sync_all().unwrap();
        store
            .promote(
                candidate.into_temp_path(),
                NEXT.into(),
                &mut Journal::default(),
            )
            .unwrap();
        assert_eq!(fs::read(&store.executable).unwrap(), b"new binary");
        assert_eq!(fs::read(store.sibling(".prev")).unwrap(), b"old binary");
        (dir, store)
    }

    #[tokio::test]
    async fn watchdog_restores_and_blocks_unhealthy_version() {
        let (_dir, store) = transaction();
        assert!(!store.watch().await.unwrap());
        store.before_start().unwrap();
        let mut journal = store.load().unwrap();
        let pending = journal.pending.as_mut().unwrap();
        pending.deadline.as_mut().unwrap().seconds = 0;
        let candidate = FileId::from_path(&store.executable).unwrap();
        store.write(&journal).unwrap();
        assert!(!store.confirm_running(&candidate, NEXT).unwrap());
        assert!(store.watch().await.unwrap());
        assert_eq!(fs::read(&store.executable).unwrap(), b"old binary");
        assert!(!store.watch().await.unwrap());
        assert!(store.load().unwrap().pending.is_none());
        let mut peer = offer(&[1; 64]);
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "blocked");
        peer.version += "+rebuilt";
        assert_eq!(store.status(Some(&peer), true).unwrap().state, "blocked");
    }

    #[test]
    fn startup_guard_recovers_after_two_failed_launches() {
        let (_dir, store) = transaction();
        for attempt in 1..=MAX_ATTEMPTS {
            store.before_start().unwrap();
            assert_eq!(store.load().unwrap().pending.unwrap().attempts, attempt);
            assert_eq!(fs::read(&store.executable).unwrap(), b"new binary");
        }
        store.before_start().unwrap();
        assert_eq!(fs::read(&store.executable).unwrap(), b"old binary");
        assert!(store.load().unwrap().blocked.contains(NEXT));
        assert!(store.load().unwrap().pending.is_none());
    }

    #[test]
    fn healthy_candidate_confirms_only_its_own_running_binary() {
        let (_dir, store) = transaction();
        store.before_start().unwrap();
        let candidate = FileId::from_path(&store.executable).unwrap();
        let previous = FileId::from_path(&store.sibling(".prev")).unwrap();
        assert!(!store.confirm_running(&previous, NEXT).unwrap());
        assert!(!store.confirm_running(&candidate, HOST_VERSION).unwrap());
        assert!(store.confirm_running(&candidate, NEXT).unwrap());
        assert_eq!(store.load().unwrap().confirmed.as_deref(), Some(NEXT));
        assert!(store.load().unwrap().pending.is_none());
        assert_eq!(fs::read(store.sibling(".prev")).unwrap(), b"old binary");
    }

    #[test]
    fn journal_recovery_handles_interruption_on_each_side_of_rename() {
        let (_dir, store) = transaction();
        // Crash after writing pending but before the candidate pathname exists.
        store
            .replace_with_link(&store.sibling(".prev"), &store.executable)
            .unwrap();
        store.before_start().unwrap();
        let journal = store.load().unwrap();
        assert!(journal.pending.is_none());
        assert!(journal.blocked.is_empty());

        let (_dir, store) = transaction();
        // Crash after marking the failed version but before restoring the old file.
        let mut journal = store.load().unwrap();
        journal.blocked.insert(NEXT.into());
        store.write(&journal).unwrap();
        store.before_start().unwrap();
        let journal = store.load().unwrap();
        assert!(journal.pending.is_none());
        assert!(journal.blocked.contains(NEXT));
        assert_eq!(fs::read(&store.executable).unwrap(), b"old binary");
    }
}
