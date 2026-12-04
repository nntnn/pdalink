use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use crate::{
    CheckState, ConnectionState, Paths, ProbeError, ProxyEndpoint, RuntimeState, Security,
    Transport, UriError, UserConfig, parse_connection_uri, validate_pac, validate_pac_response,
};

const URI: &str = "pdalink://connect?v=1&transport=local-hotspot&ssid=PdaLink&security=wpa2-psk&password=password123&proxy=http%3A%2F%2F10.0.0.1%3A8001";

#[test]
fn mobile_and_python_reserved_character_vector_round_trips() {
    let raw = "pdalink://connect?v=1&transport=local-hotspot&ssid=Pda+Link%2B1&security=wpa2%2Fwpa3+transition&password=pass%26word%3D123&proxy=http%3A%2F%2F10.111.107.245%3A8001";
    let profile = parse_connection_uri(raw).unwrap();
    assert_eq!(profile.transport, Transport::LocalHotspot);
    assert_eq!(profile.ssid, "Pda Link+1");
    assert_eq!(profile.security, Security::Transition);
    assert_eq!(profile.password.expose(), "pass&word=123");
    assert_eq!(profile.proxy.url(), "http://10.111.107.245:8001");
    assert_eq!(
        profile.canonical_uri().expose(),
        raw.replace("wpa2%2Fwpa3+transition", "wpa2-wpa3")
    );
    assert_eq!(
        parse_connection_uri(profile.canonical_uri().expose()).unwrap(),
        profile
    );
    assert!(!format!("{profile:?}").contains("pass&word=123"));
}

#[test]
fn private_ipv4_ranges_and_wifi_modes_match_the_mobile_vectors() {
    for (transport, host) in [
        ("local-hotspot", "10.255.0.1"),
        ("wifi-direct", "172.16.0.1"),
        ("wifi-direct", "172.31.255.254"),
        ("wifi-direct", "192.168.49.1"),
    ] {
        let input = URI
            .replace("local-hotspot", transport)
            .replace("10.0.0.1", host)
            .replace("wpa2-psk", "wpa3-sae");
        assert!(parse_connection_uri(&input).is_ok(), "{transport} {host}");
    }
    for host in [
        "8.8.8.8",
        "172.32.0.1",
        "192.169.0.1",
        "010.0.0.1",
        "10.0.0.256",
        "127.0.0.1",
    ] {
        assert_eq!(
            parse_connection_uri(&URI.replace("10.0.0.1", host)),
            Err(UriError::InvalidProxy)
        );
    }
}

#[test]
fn malformed_duplicate_unknown_and_missing_fields_match_contract() {
    for (input, expected) in [
        (format!("{URI}&v=1"), UriError::DuplicateParameter("v")),
        (
            URI.replace("v=1", "v=1&v=1"),
            UriError::DuplicateParameter("v"),
        ),
        (format!("{URI}&token=x"), UriError::UnknownParameter),
        (
            URI.replace("&ssid=PdaLink", ""),
            UriError::MissingParameter("ssid"),
        ),
        (URI.replace("PdaLink", "%GG"), UriError::InvalidEncoding),
        (URI.replace("PdaLink", "%FF"), UriError::InvalidEncoding),
        (
            URI.replace("password123", "password%E2%98%83"),
            UriError::InvalidPassword,
        ),
        (URI.replace("PdaLink", "Pda%00Link"), UriError::InvalidSsid),
        (
            URI.replace("password123", "1234567"),
            UriError::InvalidPassword,
        ),
        (URI.replace("v=1", "v=2"), UriError::UnsupportedVersion),
    ] {
        assert_eq!(parse_connection_uri(&input), Err(expected));
    }
}

#[test]
fn invalid_target_and_proxy_shapes_match_the_swift_vectors() {
    for (from, to) in [
        ("pdalink://connect", "https://connect"),
        ("pdalink://connect", "pdalink://connect/path"),
        ("pdalink://connect", "pdalink://secret@connect"),
        ("pdalink://connect", "pdalink://connect:90"),
        ("8001", "8001%2Fproxy.pac"),
        ("8001", "8001%3F"),
        ("8001", "8001%23"),
        ("8001", "0"),
        ("8001", "65536"),
        ("http%3A", "https%3A"),
    ] {
        assert!(parse_connection_uri(&URI.replace(from, to)).is_err());
    }
    assert!(parse_connection_uri(&format!("{URI}#")).is_err());
    assert!(parse_connection_uri(&URI.replace("PdaLink", &"한".repeat(10))).is_ok());
    assert!(parse_connection_uri(&URI.replace("PdaLink", &"한".repeat(11))).is_err());
}

#[test]
fn swift_http_pac_vectors_and_python_endpoint_vectors() {
    let endpoint: ProxyEndpoint = "http://192.168.49.1:8001".parse().unwrap();
    let pac = "function FindProxyForURL(url, host) { return \"PROXY 192.168.49.1:8001; DIRECT\"; }";
    let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{pac}");
    assert!(validate_pac_response(response.as_bytes(), true, endpoint).unwrap());
    assert!(!validate_pac_response(response.as_bytes(), false, endpoint).unwrap());
    assert!(!validate_pac_response(b"HTTP/1.1 200 OK\r\n", false, endpoint).unwrap());
    for bad_endpoint in ["192.168.49.1:80010", "10.0.0.1:8888"] {
        let response = response.replace("192.168.49.1:8001", bad_endpoint);
        assert!(matches!(
            validate_pac_response(response.as_bytes(), true, endpoint),
            Err(ProbeError::EndpointMismatch)
        ));
    }
    let invalid_http = response.replace("HTTP/1.1", "NOTHTTP");
    assert!(matches!(
        validate_pac_response(invalid_http.as_bytes(), true, endpoint),
        Err(ProbeError::InvalidResponse)
    ));
    assert!(matches!(
        validate_pac_response(b"HTTP/1.1 404 Not Found\r\n\r\n", true, endpoint),
        Err(ProbeError::PacStatus(404))
    ));
    assert!(matches!(
        validate_pac(pac, endpoint),
        Err(ProbeError::EndpointMismatch)
    ));
}

#[test]
fn java_pac_vectors_require_the_complete_script() {
    let endpoint = "http://192.168.49.1:8001".parse().unwrap();
    let script = "function FindProxyForURL(url, host) {\n  if (host == \"192.168.49.1\") return \"DIRECT\";\n  return \"PROXY 192.168.49.1:8001; DIRECT\";\n}";
    validate_pac(script, endpoint).unwrap();
    validate_pac(&(script.replace('\n', "\r\n") + "\r\n"), endpoint).unwrap();
    for body in [
        script.replace(":8001;", ":80010;"),
        format!("// {script}"),
        format!("{script}\nevil();"),
        script.replace("192.168.49.1", "192.168.49.2"),
    ] {
        assert!(matches!(
            validate_pac(&body, endpoint),
            Err(ProbeError::EndpointMismatch)
        ));
    }
    let oversized = format!("{script}{}evil();", "\n".repeat(4096));
    assert!(matches!(
        validate_pac(&oversized, endpoint),
        Err(ProbeError::ResponseTooLarge)
    ));
}

#[test]
fn android_clientless_wifi_direct_pac_matches_the_complete_script() {
    let endpoint = "http://192.168.49.1:8001".parse().unwrap();
    let script = include_str!("../tests/fixtures/android-wifi-direct.pac");
    let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{script}");
    assert!(validate_pac_response(response.as_bytes(), true, endpoint).unwrap());
    validate_pac(script, endpoint).unwrap();
    for modified in [
        script.replace(":8001", ":80010"),
        script.replace("192.168.49.1", "192.168.49.2"),
        script.replace("PROXY 192.168.49.1:8001", "PROXY 192.168.49.1:8001; DIRECT"),
        format!("{script}\naltered();"),
    ] {
        assert!(matches!(
            validate_pac(&modified, endpoint),
            Err(ProbeError::EndpointMismatch)
        ));
    }
}

#[test]
fn python_config_and_watch_state_load_and_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.json");
    fs::write(&config, r#"{"version":1,"auto_connect":"when_offline","local_hotspot_target":"user@host","notify":"off"}"#).unwrap();
    let settings = UserConfig::load(&config).unwrap();
    assert_eq!(settings.auto_connect, "when_offline");
    assert_eq!(settings.local_hotspot_target, "user@host");
    assert_eq!(settings.route_mode, "active_override");
    assert_eq!(settings.dns_mode, "resolved");
    settings.save(&config).unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(payload["version"], 1);
    assert_eq!(UserConfig::load(&config).unwrap(), settings);
    let watch = directory.path().join("pdalink-watch.json");
    fs::write(&watch, r#"{"mode":"connected","updated_at":"2026-12-05T00:00:00Z","health":{"proxy":"ready"},"service_owned":true}"#).unwrap();
    let state = RuntimeState::load(&watch).unwrap();
    assert_eq!(state.mode, "connected");
    assert!(state.service_owned);
    assert_eq!(state.last_transition_at, state.updated_at);
    assert_eq!(state.health["proxy"], "ready");
    assert_eq!(state.connection, ConnectionState::default());
    state.save(&watch).unwrap();
    assert_eq!(RuntimeState::load(&watch).unwrap(), state);
}

#[test]
fn xdg_paths_and_disconnection_state() {
    let home = PathBuf::from("sample-user");
    let paths = Paths::from_locations(home.clone(), Some(OsString::from("~/alternate")), None);
    assert_eq!(paths.config_dir, home.join("alternate/pdalink"));
    assert_eq!(paths.state_dir, home.join(".local/state/pdalink"));
    assert_eq!(
        paths.product_usb_state_file(),
        paths.state_dir.join("product-usb.json")
    );
    assert_eq!(
        paths.wifi_proxy_state_file(),
        paths.state_dir.join("wifi-direct-proxy.json")
    );
    assert_eq!(
        paths.local_hotspot_pin_file(),
        paths.config_dir.join("local-hotspot-pin.json")
    );
    let mut state = ConnectionState {
        link: CheckState::Ready,
        proxy: CheckState::Ready,
        https: CheckState::Ready,
        upstream: CheckState::Ready,
        last_error: None,
    };
    assert!(state.ready());
    state.set_link(CheckState::Failed);
    assert_eq!(state.proxy, CheckState::Pending);
    assert_eq!(state.https, CheckState::Pending);
    assert_eq!(state.upstream, CheckState::Pending);
    assert!(!state.ready());
}

#[cfg(unix)]
#[test]
fn credentials_are_private_atomic_and_do_not_follow_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profile");
    let secret = parse_connection_uri(URI).unwrap().canonical_uri();
    secret.write_private(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(crate::Secret::read_private(&path).unwrap(), secret);
    let alias = directory.path().join("alias");
    symlink(&path, &alias).unwrap();
    assert!(crate::Secret::read_private(&alias).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(crate::Secret::read_private(&path).is_err());
}

#[test]
fn legacy_trusted_devices_keep_valid_records() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("trusted-devices.json");
    fs::write(
        &path,
        r#"{"version":1,"default_serial":null,"devices":{"device-a":{"serial":"old","flag":true,"count":3,"unused":null},"device-b":42}}"#,
    )
    .unwrap();
    let store = crate::TrustedDevices::load(&path).unwrap();
    assert!(store.default_serial.is_empty());
    assert_eq!(store.devices.len(), 1);
    let device = &store.devices["device-a"];
    assert_eq!(device["serial"], "device-a");
    assert_eq!(device["flag"], "True");
    assert_eq!(device["count"], "3");
    assert!(!device.contains_key("unused"));

    fs::write(&path, "[]").unwrap();
    assert!(matches!(
        UserConfig::load(&path),
        Err(crate::ConfigError::InvalidPayload)
    ));
}
