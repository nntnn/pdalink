use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;

use crate::ConnectionState;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    private_home: PathBuf,
}

impl Paths {
    pub fn discover() -> io::Result<Self> {
        Self::discover_with_state_default(None)
    }

    pub fn discover_with_state_default(state_home: Option<&str>) -> io::Result<Self> {
        let home = env::home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "user home is unavailable"))?;
        Ok(Self::from_locations(
            home,
            nonempty_env("PDALINK_CONFIG_HOME").or_else(|| nonempty_env("XDG_CONFIG_HOME")),
            nonempty_env("PDALINK_STATE_HOME")
                .or_else(|| state_home.map(OsString::from))
                .or_else(|| nonempty_env("XDG_STATE_HOME")),
        ))
    }

    pub fn from_locations(
        home: PathBuf,
        config_home: Option<OsString>,
        state_home: Option<OsString>,
    ) -> Self {
        let config = config_home.map_or_else(|| home.join(".config"), |value| expand(value, &home));
        let state =
            state_home.map_or_else(|| home.join(".local/state"), |value| expand(value, &home));
        Self {
            config_dir: config.join("pdalink"),
            state_dir: state.join("pdalink"),
            private_home: home,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        nonempty_env("PDALINK_CONFIG_FILE").map_or_else(
            || self.config_dir.join("config.json"),
            |path| expand(path, &self.private_home),
        )
    }

    pub fn trusted_devices_file(&self) -> PathBuf {
        self.config_dir.join("trusted-devices.json")
    }

    pub fn connection_file(&self) -> PathBuf {
        self.config_dir.join("rust-connection.uri")
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("rust-client.json")
    }

    pub fn product_usb_state_file(&self) -> PathBuf {
        self.state_dir.join("product-usb.json")
    }

    pub fn wifi_proxy_state_file(&self) -> PathBuf {
        self.state_dir.join("wifi-direct-proxy.json")
    }

    pub fn local_hotspot_sync_state_file(&self) -> PathBuf {
        self.state_dir.join("local-hotspot-sync.json")
    }

    pub fn local_hotspot_pin_file(&self) -> PathBuf {
        self.config_dir.join("local-hotspot-pin.json")
    }
}

fn nonempty_env(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn expand(value: OsString, home: &Path) -> PathBuf {
    let path = PathBuf::from(value);
    match path.strip_prefix("~") {
        Ok(relative) if relative.as_os_str().is_empty() => home.to_owned(),
        Ok(relative) => home.join(relative),
        Err(_) => path,
    }
}

/// The Linux Python client writes version 1 with string-valued settings.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct UserConfig {
    pub auto_connect: String,
    pub auto_update: bool,
    pub local_hotspot_credentials: String,
    pub local_hotspot_join: String,
    pub local_hotspot_target: String,
    pub route_mode: String,
    pub dns_mode: String,
    pub notify: String,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            auto_connect: "off".into(),
            auto_update: true,
            local_hotspot_credentials: "off".into(),
            local_hotspot_join: "off".into(),
            local_hotspot_target: "off".into(),
            route_mode: "active_override".into(),
            dns_mode: "resolved".into(),
            notify: "auto".into(),
        }
    }
}

impl UserConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let config = read_json::<Self>(path)?.unwrap_or_default();
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        choices(
            "auto_connect",
            &self.auto_connect,
            &["off", "on_trusted_connect", "when_offline"],
        )?;
        choices(
            "local_hotspot_credentials",
            &self.local_hotspot_credentials,
            &["off", "auto", "pinned"],
        )?;
        choices(
            "local_hotspot_join",
            &self.local_hotspot_join,
            &["off", "if_disconnected", "always"],
        )?;
        let target = self.local_hotspot_target.trim();
        if target.is_empty()
            || target.len() > 255
            || target.starts_with('-')
            || !target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.@:-".contains(&byte))
        {
            return Err(ConfigError::InvalidSetting("local_hotspot_target"));
        }
        choices(
            "route_mode",
            &self.route_mode,
            &["active_override", "fallback_low_priority"],
        )?;
        choices("dns_mode", &self.dns_mode, &["resolved", "off"])?;
        choices("notify", &self.notify, &["auto", "off"])
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        #[derive(Serialize)]
        struct VersionedConfig<'a> {
            version: u8,
            #[serde(flatten)]
            settings: &'a UserConfig,
        }
        write_json(
            path,
            &VersionedConfig {
                version: 1,
                settings: self,
            },
        )
    }
}

fn choices(key: &'static str, value: &str, allowed: &[&str]) -> Result<(), ConfigError> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(ConfigError::InvalidSetting(key))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TrustedDevices {
    pub default_serial: String,
    pub devices: BTreeMap<String, BTreeMap<String, String>>,
}

impl TrustedDevices {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct LegacyDevices {
            default_serial: Value,
            devices: BTreeMap<String, Value>,
        }
        let payload = read_json::<LegacyDevices>(path)?.unwrap_or_default();
        let mut default_serial = legacy_string(&payload.default_serial).unwrap_or_default();
        let mut devices = BTreeMap::new();
        for (serial, device) in payload.devices {
            let Value::Object(fields) = device else {
                continue;
            };
            let mut device: BTreeMap<_, _> = fields
                .into_iter()
                .filter_map(|(key, value)| legacy_string(&value).map(|value| (key, value)))
                .collect();
            device.insert("serial".into(), serial.clone());
            devices.insert(serial, device);
        }
        if !devices.contains_key(&default_serial) {
            default_serial.clear();
        }
        Ok(Self {
            default_serial,
            devices,
        })
    }
}

fn legacy_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(string) => Some(string.clone()),
        Value::Bool(true) => Some("True".into()),
        Value::Bool(false) => Some("False".into()),
        value => Some(value.to_string()),
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkTransport {
    Adb,
    Aoa,
    #[default]
    Direct,
}

impl LinkTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Adb => "adb",
            Self::Aoa => "aoa",
            Self::Direct => "direct",
        }
    }
}

/// The current Rust state can also read the legacy Python watcher state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RuntimeState {
    pub mode: String,
    pub transport: LinkTransport,
    pub device_serial: String,
    pub device_state: String,
    pub forward_owned: bool,
    pub service_owned: bool,
    pub local_port: u16,
    pub remote_port: u16,
    pub proxy_url: String,
    pub last_error: String,
    pub last_error_code: String,
    pub last_transition_at: String,
    pub last_success_at: String,
    pub last_resume_at: String,
    pub hotspot_credential_fingerprint: String,
    pub hotspot_relay_fingerprint: String,
    pub health: BTreeMap<String, String>,
    pub updated_at: String,
    pub connection: ConnectionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<HostUpdateStatus>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostUpdateStatus {
    pub current: String,
    pub offered: Option<String>,
    pub state: String,
    pub last_error: Option<String>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            mode: "init".into(),
            transport: LinkTransport::Direct,
            device_serial: String::new(),
            device_state: String::new(),
            forward_owned: false,
            service_owned: false,
            local_port: 18_080,
            remote_port: 8_000,
            proxy_url: String::new(),
            last_error: String::new(),
            last_error_code: String::new(),
            last_transition_at: String::new(),
            last_success_at: String::new(),
            last_resume_at: String::new(),
            hotspot_credential_fingerprint: String::new(),
            hotspot_relay_fingerprint: String::new(),
            health: BTreeMap::new(),
            updated_at: String::new(),
            connection: ConnectionState::default(),
            update: None,
        }
    }
}

impl RuntimeState {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let mut state = read_json::<Self>(path)?.unwrap_or_default();
        if state.last_transition_at.is_empty() {
            state.last_transition_at = state.updated_at.clone();
        }
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        write_json(path, self)
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("PdaLink file I/O failed")]
    Io(#[from] io::Error),
    #[error("invalid PdaLink JSON at line {}, column {}", .0.line(), .0.column())]
    Json(#[source] serde_json::Error),
    #[error("PdaLink JSON must contain an object")]
    InvalidPayload,
    #[error("invalid setting: {0}")]
    InvalidSetting(&'static str),
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ConfigError> {
    match File::open(path) {
        Ok(file) => {
            let value: Value =
                serde_json::from_reader(BufReader::new(file)).map_err(ConfigError::Json)?;
            if !value.is_object() {
                return Err(ConfigError::InvalidPayload);
            }
            serde_json::from_value(value)
                .map(Some)
                .map_err(ConfigError::Json)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), ConfigError> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut file, value).map_err(ConfigError::Json)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}
