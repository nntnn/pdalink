mod config;
mod probe;
mod retry;
mod secret;
mod state;
mod uri;

pub use config::{
    ConfigError, HostUpdateStatus, LinkTransport, Paths, RuntimeState, TrustedDevices, UserConfig,
};
pub use probe::{
    DEFAULT_PROBE_TARGET, HttpsProbe, PROBE_USER_AGENT_HEADER, ProbeError, fetch_pac, loopback_pac,
    probe_https, validate_pac, validate_pac_response, verified_probe,
};
#[cfg(target_os = "linux")]
pub use probe::{fetch_pac_on_interface, verified_probe_on_interface};
pub use retry::{AttemptError, RetryError, RetryPolicy, retry};
pub use secret::Secret;
pub use state::{CheckState, ConnectionState};
pub use uri::{
    ConnectionProfile, ProxyEndpoint, Security, Transport, UriError, parse_connection_uri,
};

#[cfg(test)]
mod parity;
