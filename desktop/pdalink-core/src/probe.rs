use std::future::Future;
use std::io;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::{CheckState, ConnectionState, ProxyEndpoint};

pub const PROBE_USER_AGENT_HEADER: &str =
    concat!("User-Agent: PdaLink/", env!("CARGO_PKG_VERSION"), "\r\n");
pub const DEFAULT_PROBE_TARGET: &str = "https://www.cloudflare.com/cdn-cgi/trace";
const PAC_BODY_LIMIT: usize = 4096;
const RESPONSE_LIMIT: usize = 16_384;

#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("probe requires an HTTPS URL without user information or fragments")]
    InvalidTarget,
    #[error("probe cancelled")]
    Cancelled,
    #[error("probe timed out")]
    Timeout,
    #[error("probe received an oversized response")]
    ResponseTooLarge,
    #[error("invalid HTTP response")]
    InvalidResponse,
    #[error("PAC request returned HTTP {0}")]
    PacStatus(u16),
    #[error("PAC does not match the expected PdaLink proxy endpoint and script")]
    EndpointMismatch,
    #[error("proxy CONNECT returned HTTP {0}")]
    ConnectStatus(u16),
    #[error("could not establish authenticated TLS")]
    Tls(#[source] io::Error),
    #[error("upstream probe returned HTTPS {0}")]
    UpstreamStatus(u16),
    #[error("probe transport failed")]
    Io(#[from] io::Error),
}

impl ProbeError {
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Timeout | Self::Io(_) => true,
            Self::ConnectStatus(status) | Self::UpstreamStatus(status) => {
                *status == 429 || (500..=599).contains(status)
            }
            _ => false,
        }
    }

    fn upstream_unreachable(&self) -> bool {
        matches!(self, Self::ConnectStatus(502..=504))
    }
}

pub struct HttpsProbe {
    target: Url,
    server_name: ServerName<'static>,
    authority: String,
    tls: TlsConnector,
}

impl HttpsProbe {
    pub fn new(target: &str) -> Result<Self, ProbeError> {
        static WEB_ROOTS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            tls_config(roots)
        });
        Self::with_config(target, Arc::clone(&WEB_ROOTS))
    }

    /// Allows test and managed deployments to supply a dedicated trust store.
    pub fn with_roots(target: &str, roots: RootCertStore) -> Result<Self, ProbeError> {
        Self::with_config(target, tls_config(roots))
    }

    fn with_config(target: &str, config: Arc<ClientConfig>) -> Result<Self, ProbeError> {
        let target = Url::parse(target).map_err(|_| ProbeError::InvalidTarget)?;
        if target.scheme() != "https"
            || !target.username().is_empty()
            || target.password().is_some()
            || target.fragment().is_some()
            || target.port() == Some(0)
        {
            return Err(ProbeError::InvalidTarget);
        }
        let host = target.host().ok_or(ProbeError::InvalidTarget)?;
        let server_name = match host {
            Host::Domain(hostname) => {
                ServerName::try_from(hostname.to_owned()).map_err(|_| ProbeError::InvalidTarget)?
            }
            Host::Ipv4(address) => ServerName::from(address),
            Host::Ipv6(address) => ServerName::from(address),
        };
        let port = target
            .port_or_known_default()
            .ok_or(ProbeError::InvalidTarget)?;
        let authority = format!("{host}:{port}");
        Ok(Self {
            target,
            server_name,
            authority,
            tls: TlsConnector::from(config),
        })
    }

    /// Verify PAC, CONNECT, TLS and the upstream HTTPS reply on an OS-confirmed link.
    /// Network failures remain visible in the corresponding state fields.
    pub async fn verify(
        &self,
        endpoint: ProxyEndpoint,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ConnectionState, ProbeError> {
        self.verify_bound(endpoint, timeout, cancel, None).await
    }

    async fn verify_bound(
        &self,
        endpoint: ProxyEndpoint,
        timeout: Duration,
        cancel: &CancellationToken,
        interface: Option<&str>,
    ) -> Result<ConnectionState, ProbeError> {
        let mut state = ConnectionState::default();
        state.set_link(CheckState::Ready);
        let result = bounded(timeout, cancel, async {
            fetch_pac_inner(endpoint, interface).await?;
            state.proxy = CheckState::Ready;
            self.probe(endpoint, Some(&mut state), interface).await?;
            state.upstream = CheckState::Ready;
            Ok(())
        })
        .await;
        if let Err(error) = result {
            if matches!(error, ProbeError::Cancelled) {
                return Err(error);
            }
            state.record_failure(&error.to_string(), error.upstream_unreachable());
        }
        Ok(state)
    }

    async fn probe(
        &self,
        endpoint: ProxyEndpoint,
        state: Option<&mut ConnectionState>,
        interface: Option<&str>,
    ) -> Result<u16, ProbeError> {
        let mut socket = connect_socket(endpoint, interface).await?;
        let connect = format!(
            "CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n{PROBE_USER_AGENT_HEADER}\r\n",
            self.authority
        );
        socket.write_all(connect.as_bytes()).await?;
        let mut reader = BufReader::new(socket);
        let status = final_status(&mut reader).await?;
        if !(200..=299).contains(&status) {
            return Err(ProbeError::ConnectStatus(status));
        }
        if !reader.buffer().is_empty() {
            return Err(ProbeError::InvalidResponse);
        }

        let mut tls = self
            .tls
            .connect(self.server_name.clone(), reader.into_inner())
            .await
            .map_err(ProbeError::Tls)?;
        if let Some(state) = state {
            state.https = CheckState::Ready;
        }

        let host = if self.target.port().is_some() {
            self.authority.as_str()
        } else {
            self.target.host_str().ok_or(ProbeError::InvalidTarget)?
        };
        let path = self.target.path();
        let request = match self.target.query() {
            Some(query) => {
                format!("GET {path}?{query} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
            }
            None => format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        };
        tls.write_all(request.as_bytes()).await?;
        let status = final_status(&mut BufReader::new(tls)).await?;
        if !(200..=299).contains(&status) {
            return Err(ProbeError::UpstreamStatus(status));
        }
        Ok(status)
    }
}

fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

pub async fn verified_probe(
    endpoint: ProxyEndpoint,
    target: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ConnectionState, ProbeError> {
    HttpsProbe::new(target)?
        .verify(endpoint, timeout, cancel)
        .await
}

/// Verify the proxy and upstream over the specific interface selected by the Linux client.
#[cfg(target_os = "linux")]
pub async fn verified_probe_on_interface(
    endpoint: ProxyEndpoint,
    target: &str,
    timeout: Duration,
    cancel: &CancellationToken,
    interface: &str,
) -> Result<ConnectionState, ProbeError> {
    HttpsProbe::new(target)?
        .verify_bound(endpoint, timeout, cancel, Some(interface))
        .await
}

/// Make an authenticated HTTPS request through an already-validated HTTP proxy.
pub async fn probe_https(
    endpoint: ProxyEndpoint,
    target: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<u16, ProbeError> {
    let probe = HttpsProbe::new(target)?;
    bounded(timeout, cancel, probe.probe(endpoint, None, None)).await
}

/// Fetch and validate the entire PAC against the exact Android host template.
pub async fn fetch_pac(
    endpoint: ProxyEndpoint,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, ProbeError> {
    bounded(timeout, cancel, fetch_pac_inner(endpoint, None)).await
}

/// Validate the PAC without allowing the Linux routing table to change the egress device.
#[cfg(target_os = "linux")]
pub async fn fetch_pac_on_interface(
    endpoint: ProxyEndpoint,
    timeout: Duration,
    cancel: &CancellationToken,
    interface: &str,
) -> Result<String, ProbeError> {
    bounded(timeout, cancel, fetch_pac_inner(endpoint, Some(interface))).await
}

async fn connect_socket(endpoint: ProxyEndpoint, interface: Option<&str>) -> io::Result<TcpStream> {
    #[cfg(target_os = "linux")]
    if let Some(interface) = interface {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind_device(Some(interface.as_bytes()))?;
        return socket.connect(endpoint.address().into()).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = interface;
    TcpStream::connect(endpoint.address()).await
}

async fn fetch_pac_inner(
    endpoint: ProxyEndpoint,
    interface: Option<&str>,
) -> Result<String, ProbeError> {
    let mut socket = connect_socket(endpoint, interface).await?;
    let request = format!(
        "GET /proxy.pac HTTP/1.1\r\nHost: {endpoint}\r\n{PROBE_USER_AGENT_HEADER}Connection: close\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    socket
        .take((RESPONSE_LIMIT + 1) as u64)
        .read_to_end(&mut response)
        .await?;
    validate_pac_response(&response, true, endpoint)?;
    let (_, body) = split_response(&response).ok_or(ProbeError::InvalidResponse)?;
    let body = std::str::from_utf8(body).map_err(|_| ProbeError::InvalidResponse)?;
    validate_pac(body, endpoint)?;
    Ok(body.to_owned())
}

/// Validate the completed HTTP exchange and exact PROXY directive as in the iOS probe.
/// Applying a PAC additionally requires `validate_pac` to check the complete script.
pub fn validate_pac_response(
    response: &[u8],
    stream_ended: bool,
    endpoint: ProxyEndpoint,
) -> Result<bool, ProbeError> {
    if response.len() > RESPONSE_LIMIT {
        return Err(ProbeError::ResponseTooLarge);
    }
    let Some((head, body)) = split_response(response) else {
        return if stream_ended {
            Err(ProbeError::InvalidResponse)
        } else {
            Ok(false)
        };
    };
    let status = status_code(head)?;
    if status != 200 {
        return Err(ProbeError::PacStatus(status));
    }
    if body.len() > PAC_BODY_LIMIT {
        return Err(ProbeError::ResponseTooLarge);
    }
    if !stream_ended {
        return Ok(false);
    }
    let body = std::str::from_utf8(body).map_err(|_| ProbeError::InvalidResponse)?;
    let endpoint = endpoint.to_string();
    let mut tokens = body
        .split(|character: char| character.is_whitespace() || "\"'`;,".contains(character))
        .filter(|token| !token.is_empty())
        .peekable();
    while let Some(token) = tokens.next() {
        if token == "PROXY" && tokens.peek().is_some_and(|next| *next == endpoint) {
            return Ok(true);
        }
    }
    Err(ProbeError::EndpointMismatch)
}

pub fn validate_pac(body: &str, endpoint: ProxyEndpoint) -> Result<(), ProbeError> {
    if body.len() > PAC_BODY_LIMIT {
        return Err(ProbeError::ResponseTooLarge);
    }
    let host = endpoint.address().ip().to_string();
    let legacy = format!(
        "function FindProxyForURL(url, host) {{\n  if (host == \"{host}\") return \"DIRECT\";\n  return \"PROXY {endpoint}; DIRECT\";\n}}"
    );
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let script = normalized.trim_end_matches('\n');
    if script == legacy
        || script == wifi_direct_pac(&host, endpoint)
        || loopback_pac(endpoint).is_some_and(|pac| script == pac)
    {
        Ok(())
    } else {
        Err(ProbeError::EndpointMismatch)
    }
}

/// PAC for a connected host-local transport. An unavailable bridge must not
/// silently send the traffic over the desktop's regular internet connection.
pub fn loopback_pac(endpoint: ProxyEndpoint) -> Option<String> {
    endpoint.address().ip().is_loopback().then(|| {
        format!("function FindProxyForURL(url, host) {{\n  return \"PROXY {endpoint}\";\n}}")
    })
}

// Keep the accepted Wi-Fi Direct script aligned with HttpProxyServer.wifiDirectPac.
fn wifi_direct_pac(host: &str, endpoint: ProxyEndpoint) -> String {
    format!(
        r#"function FindProxyForURL(url, host) {{
  host = host.toLowerCase().replace(/\.$/, '').replace(/^\[|\]$/g, '');
  if (host == "{host}"
      || (host.indexOf('.') < 0 && host.indexOf(':') < 0)
      || /\.(localhost|local|lan|home\.arpa)$/.test(host) || host == 'home.arpa') {{
    return 'DIRECT';
  }}
  if (/^(\d{{1,3}}\.){{3}}\d{{1,3}}$/.test(host)
      && /^(10\.|127\.|169\.254\.|172\.(1[6-9]|2[0-9]|3[01])\.|192\.168\.)/.test(host)) {{
    return 'DIRECT';
  }}
  if (/^(f[cd][0-9a-f]{{2}}|fe[89ab][0-9a-f]):/.test(host)
      || /^(0*:)*:0*1$|^(0*:){{7}}0*1$/.test(host)) {{
    return 'DIRECT';
  }}
  return "PROXY {endpoint}";
}}"#
    )
}

fn split_response(response: &[u8]) -> Option<(&[u8], &[u8])> {
    let position = response.windows(4).position(|block| block == b"\r\n\r\n")?;
    Some((&response[..position], &response[position + 4..]))
}

fn status_code(head: &[u8]) -> Result<u16, ProbeError> {
    let line = head.split(|&byte| byte == b'\r').next().unwrap_or_default();
    let line = std::str::from_utf8(line).map_err(|_| ProbeError::InvalidResponse)?;
    let mut words = line.split_ascii_whitespace();
    if !matches!(words.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(ProbeError::InvalidResponse);
    }
    let status = words.next().ok_or(ProbeError::InvalidResponse)?;
    let code = status
        .parse::<u16>()
        .map_err(|_| ProbeError::InvalidResponse)?;
    if status.len() != 3 || !(100..=599).contains(&code) {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(code)
}

async fn final_status(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<u16, ProbeError> {
    let mut budget = RESPONSE_LIMIT;
    loop {
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            let buffer = reader.fill_buf().await?;
            if buffer.is_empty() {
                return Err(ProbeError::InvalidResponse);
            }
            let count = buffer
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(buffer.len(), |index| index + 1);
            budget = budget
                .checked_sub(count)
                .ok_or(ProbeError::ResponseTooLarge)?;
            response.extend_from_slice(&buffer[..count]);
            reader.consume(count);
        }
        let status = status_code(&response)?;
        if status >= 200 || status == 101 {
            return Ok(status);
        }
    }
}

async fn bounded<T>(
    timeout: Duration,
    cancel: &CancellationToken,
    future: impl Future<Output = Result<T, ProbeError>>,
) -> Result<T, ProbeError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProbeError::Cancelled),
        result = tokio::time::timeout(timeout, future) => result.map_err(|_| ProbeError::Timeout)?,
    }
}
