# PdaLink Rust desktop client plan

Phase A starts from `main` at `2732d0b`. The Linux and Windows clients share the connection format and probe logic. The workspace prepares a common packet engine for later native integration. See [the desktop ADR](adr/0004-rust-desktop-client.md) and [the existing device acceptance tests](CLIENT_DEVICE_TESTS.md).

## Module map

| Crate | Responsibility |
| --- | --- |
| `pdalink-core` | Connection URI and secret types, direct PAC fetch and validation, HTTPS through explicit HTTP CONNECT, independent health stages, cancellation and reconnect policy, compatible config/state models. |
| `pdalink-tun` | `tun2proxy` 0.8.2, matching Android and iOS, with virtual DNS and a guard to restore owned routes and DNS. The caller supplies its TUN and the rollback callbacks for its routes and DNS. Native activation remains Phase B work. |
| `pdalink-linux` | `pdalink` CLI and user daemon, session D-Bus control, NetworkManager infrastructure activation, wpa_supplicant P2P inspection, and private profile storage. System start checks the prerequisites for a later TUN session. |
| `pdalink-windows` | Native tray and menu, WLAN profile lifecycle, WinINET PAC apply and restore, and a Wintun mode stub. |

## Compatibility contract

### QR, PAC, and readiness

- The v1 QR text is `pdalink://connect?v=1&transport=…&ssid=…&security=…&password=…&proxy=…`. All six fields are required exactly once. Query keys and values use UTF-8 form encoding, with `+` for spaces and percent escapes for reserved bytes. Accept `local-hotspot` and `wifi-direct`, with `wpa2-psk`, `wpa3-sae`, or `wpa2-wpa3` (also `wpa2/wpa3 transition`). SSIDs are 1–32 UTF-8 bytes without NUL. Passwords are 8–63 printable ASCII characters. The proxy is an HTTP origin with explicit port 1–65535 and a strict dotted-decimal IPv4 address from 10/8, 172.16/12, or 192.168/16. Reject path, query, fragment, userinfo, public addresses, and ambiguous IPv4 forms. [Wire format and client examples](CONNECTION_QR.md).
- Fetch `/proxy.pac` directly from the selected endpoint with a timeout, a response size limit, and no ambient proxy or redirects. The endpoint probe requires a complete HTTP 200 response and the exact `PROXY host:port` directive. The Swift tests accept a compact one-line PAC. Android and the Windows helper require the canonical host PAC when establishing trust, with CRLF/CR and trailing line-ending normalization. Before installing a system PAC, require the canonical policy, including `DIRECT` for the host itself and the `DIRECT` fallback. [Swift fixtures](../ios/Tests/PdaLinkCoreTests/PACResponseValidatorTests.swift) and [Android PAC policy](../android/client/src/main/java/dev/pdalink/client/ProxyPacPolicy.java).
- Readiness records local link association, expected proxy/PAC availability, HTTPS via explicit CONNECT, and upstream availability independently. A proxy can be reachable while the phone's upstream is down. On uplink loss, retain link and route ownership while reporting degraded Internet. Use standard TLS verification, bound transient retries, and continue auto-connect attempts at a slower bounded cadence until explicit cancellation. Android reconnects with 5–60 second backoff. [Linux watcher](../tools/pdalink_watch.py) and [Android reconnect fixtures](../android/client/src/test/java/dev/pdalink/client/ReconnectPolicyTest.java).
- The current proxy guarantees IPv4 TCP and virtual DNS for the tunnel. Generic UDP, QUIC, IPv6 and ICMP have no parity promise. Probe and status output contains no raw URI, Wi-Fi password, or private restore data. Use stdin or selected QR input for credentials, keep plaintext values in zeroizing buffers, and use platform credential storage or a 0600 user file.

### User configuration and owned state

`PDALINK_CONFIG_HOME` and `PDALINK_STATE_HOME` take precedence over their `XDG_*_HOME` equivalents. Append `pdalink` to each base. The defaults are `~/.config/pdalink` and `~/.local/state/pdalink`. The Rust Linux client saves its own `rust-connection.uri` and `rust-client.json` in those directories.

| Existing artifact | Compatibility |
| --- | --- |
| Config `config.json` | v1 JSON. Preserve `auto_connect` (`off`, `on_trusted_connect`, `when_offline`), `local_hotspot_credentials` (`off`, `auto`, `pinned`), `local_hotspot_join` (`off`, `if_disconnected`, `always`), `local_hotspot_target` (`off` or SSH alias), `route_mode` (`active_override`, `fallback_low_priority`), `dns_mode` (`resolved`, `off`), and `notify` (`auto`, `off`). Defaults are `off` for auto-connect and all Hotspot settings, `active_override`, `resolved`, and `auto`. Python reserves `when_offline` without enabling that policy. |
| Config `trusted-devices.json` and `local-hotspot-pin.json` | Legacy trusted serial metadata/default selection and Hotspot pin data. Treat the trust store as input to future USB parity and keep credential-bearing records private. |
| State `local-hotspot-sync.json` and `product-usb.json` | Hotspot sync tracks credential fingerprints. AOA bridge state tracks product USB readiness and freshness. Preserve both files during side-by-side evaluation. |
| State `wifi-direct-proxy.json` | v1 GNOME ownership and restore snapshot with `pac_url`, `ssid`, `profile_name`, `disconnect_on_stop` and `before` for `org.gnome.system.proxy` keys `mode` and `autoconfig-url`. A legacy snapshot identifies Python as the active owner until restored by Python. |
| Python runtime `.tools/runtime/pdalink-watch.json`, `.tools/runtime/pdalink-system.json`, `/run/pdalink/system.json` | Watcher and system adapter use runtime ownership metadata separate from XDG persistent state. Preserve private input fields and public diagnostics independently. Do not reuse legacy process IDs, route ownership, or restore snapshots to control Rust processes. |
| Windows `%LOCALAPPDATA%/PdaLink/runtime/windows-wifi-direct-internet.json` | Phase-1 WinINET restore snapshot captures typed `before`/`applied` values. Stop restores only owned values unless the user explicitly overrides drift. The Rust tray keeps a separate recovery journal for the WinINET connection flags and PAC URL. The API call preserves the stored manual proxy server and bypass list. |
| Windows `%ProgramData%/PdaLink/runtime/windows-wifi-direct-tunnel.json` | Elevated Wintun controller owns routes, DNS, adapter/process identity and lifecycle markers. The existing controller must clean these up before Windows Rust takes over. |

The Linux session D-Bus name and interface are `dev.pdalink.Client1`, with object path `/dev/pdalink/Client1`. `GetState` and `GetDiagnostics` return JSON strings. The established controls are `ConnectUsb`, `ConnectHotspot`, `Disconnect`, `Retry`, and `SetAutoConnect(b)`. `StateChanged(s)` signals a redacted JSON state update. Existing public fields include `mode`, `device_state`, `forward_owned`, `service_owned`, `proxy_url`, `last_error`, `last_error_code`, the transition/success/resume timestamps, `health`, and `updated_at`. The GTK client expects this contract. The session bus name has one owner, so only one supervisor should claim it in a desktop session. [Python D-Bus interface](../linux/pdalink_dbus.py).

## Linux native concurrent P2P design

`FIX-WIRELESS.md` was unavailable in the source baseline and the parallel wireless worktree during contract extraction. Phase B will align the adapter with that work and test supported radio combinations. The v1 QR supplies an SSID, security, and passphrase. Mapping it to a P2P peer object and selecting provisioning supported by the host need live verification.

1. Discover the NetworkManager wireless/P2P devices and wpa_supplicant interface capabilities over the system bus. In Phase B, use an independent P2P group interface where the driver supports concurrent station/client operation. Keep the existing infrastructure station and its default route active. Choose one owner for the group, so NetworkManager and direct wpa_supplicant commands never race. [NetworkManager P2P interface](https://networkmanager.dev/docs/api/latest/gdbus-org.freedesktop.NetworkManager.Device.WifiP2P.html).
2. Correlate the requested group with peer discovery. For a wpa_supplicant-owned connection subscribe before `Find` and `Connect`, using `join=true` and the provision method actually supported by the existing group. Wait for `GroupStarted`, require role `client`, and verify the group interface and identity before configuring IP. Track `GroupFinished` and interface removal. [wpa_supplicant P2P interfaces](https://w1.fi/wpa_supplicant/devel/dbus.html).
3. Configure DHCP on the owned group interface without adopting a default route or DNS from the group. Check that the path to the QR endpoint uses the intended network and that direct PAC and TLS probes pass before starting the TUN. If concurrent operation is unavailable, leave the existing association active and expose an explicit NetworkManager infrastructure-join fallback. When leaving or cancelling, remove only the owned group/activation and restore owned routes and DNS.

## Python to Rust parity checklist

**Phase A** identifies the implemented surface or the skeleton required by this phase. **Phase B** identifies live verification and remaining behavior. **Legacy** entries continue through the existing tools pending a separate migration decision.

| Existing caller or feature | Rust owner | Phase A and remaining work |
| --- | --- | --- |
| `connection import` and `pdalink_lite.py connection-import` URI decoding and non-secret summary | `core`, `linux` | Phase A supports URI payloads and stdin import. Phase B verifies saved profiles and activation on a real host. |
| `scan_connection_qr.py`, `connection import --image/--camera` | `core`, `linux` | Phase A decodes saved PNG or JPEG QR images. Phase B adds camera capture. Keep the optional OpenCV helper available during migration. |
| `wifi connect`, `wifi status`, profile activation/disconnect, `wifi scan` | `linux` | Phase A implements `wifi join/leave/status`, user-scoped volatile activation via NetworkManager, and wpa_supplicant inspection. Phase B verifies association and adds native concurrent P2P client and rejoin across login/reboot. |
| `wifi internet start/status/test/stop`, import `--internet`, GNOME PAC restore | `linux`, `core` | Phase B ports persistent GNOME PAC, idempotent ownership and drift checks, `--keep-wifi` behavior, and failure rollback. |
| `wifi probe`, `wifi curl-test`, `wifi env`, `wifi doctor`, `wifi test/smoke` | `core`, `linux` | Phase A provides `proxy test` and health primitives. Phase B ports diagnostic and shell environment output plus device smoke scripts. |
| `status [--json]`, `connection status` including source route and Android uplink | `core`, `linux` | Phase A reports status with independent health stages. Phase B matches legacy diagnostics and route-selected Internet evidence. |
| `watch run/once/status`, `client run/status`, `pdalink_dbus.py` | `core`, `linux` | Phase A exposes daemon state, diagnostics, and manual Wi-Fi controls over D-Bus. Phase B ports background auto-connect, watcher reconciliation, GUI behavior, notification, resume/boot, and USB ↔ Direct failover. |
| `system start/stop`, `wifi tunnel`, `system status/plan/adapter/up/down/test/service` | `tun`, `linux` | Phase A exposes a start preflight and idempotent stop, and tests the standalone virtual DNS engine wrapper and route/DNS restore guard. Phase B wires activation, scoped route pin, conflict policy, interface-scoped uncached DNS readiness, process supervision and recovery, and full diagnostics. |
| `pdalink_tun.py` IPv4 TCP to CONNECT, UDP/53 handling, local filtering | `tun` | Phase A wraps pinned tun2proxy for a caller-supplied TUN. Phase B connects it to the managed system TUN and verifies proxy bypass, isolation and packet-path behavior. |
| `device scan/list/trust/untrust/set-default`, `config list/get/set` | `core`, `linux` | Phase A reads the Python JSON user configuration, trusted devices, and watcher-state schemas. Phase B adds trust commands and trust-gated launch. |
| `wifi local-hotspot sync`, `linux/pdalink_target.py`, Zero/SSH provisioning | `linux` | Legacy tools retain ADB credential broadcast, pinning, optional relay, 2.4 GHz validation, and private target services and keyfiles. |
| `usb start/status/test/stop`, `wifi start-android/stop-android` | `linux` | Legacy tools retain development Android control, serial-specific ADB forwarding and mismatch recovery. Phase B prioritizes clientless operation. |
| `product-usb status/check/aoa-start/bridge`, `pdalink_aoa.py`, `pdalink_product_usb.py` | `linux` | Legacy tools retain AOA consent, trust, frame negotiation, and local proxy bridge pending approved USB work. |
| Shell `install`, `setup`, `rescue`, `autostart`, udev/privilege helpers, GTK install | `linux` | Legacy during side-by-side. Phase B defines service and privilege setup, startup, repair, and rollback after functional parity. |
| `windows_connection_qr.ps1` URI/clipboard/image/camera and show/connect/internet actions | `core`, `windows` | Phase A uses the shared parser and tray clipboard import. Phase B adds camera and image QR flows and validates profile import and connection on Windows. |
| `windows_wifi_direct_common.ps1` stable WLAN profile, route/PAC verification | `windows`, `core` | Phase A uses the Windows WLAN API to create a per-user profile and connect. Phase B verifies WLAN scope, ownership, security modes, route selection and roaming. |
| `windows_wifi_direct_internet.ps1` start/stop/status/test | `windows`, `core` | Phase A implements tray Connect, Disconnect, Auto-connect, and a status tooltip with WinINET apply and restore. The imported profile and auto-connect setting last for the tray session. Phase B verifies settings notifications, reboot/rejoin, and interaction with external proxy settings. |
| `windows_wintun_setup.ps1`, `windows_wifi_direct_tunnel.ps1`, `windows/pdalink_wintun.py` | `windows`, `tun` | Phase A provides a Wintun stub. Phase B implements signed Wintun provisioning, protected runtime, route pin/split/DNS rollback, scoped recovery, and actual x570 tests. |
| `windows_usb_internet.ps1`, `windows_usb_proxy_smoke.ps1`, `windows_tcp_relay.ps1` | `windows` | Legacy tools retain ADB forwarding, WinHTTP/WinINET legacy backup, smoke tests and explicit TCP relay. |

The Rust client drops password-bearing argv including `--password` and `--uri`, the Python dependency for native entry points, and the handwritten packet engine. Existing development scripts remain available while their replacements are deferred.

## Migration and verification

1. Phase A verifies core URI, PAC and config fixtures from the Python, Swift and Java tests, exercises HTTPS through a local mock CONNECT proxy and tests cancellation/retry state. Build and run Clippy and tests on Linux and cross-build the Windows target. Build hosts and loopback fixtures suffice for this verification.
2. Phase B builds separate release artifacts and installs the Rust binary and Windows tray side by side under separate names or paths, with private state and explicit start. Retain Python and PowerShell launchers, profiles, and snapshots. Use isolation or one owner at a time when using the standard D-Bus name or managing proxy/routes.
3. Verify live parity with approved devices, covering `fix/wireless-test1`, range, clientless operation, Linux association and recovery, and installation/run/rollback on Windows x570. Compare against the existing [device acceptance checks](CLIENT_DEVICE_TESTS.md), and test existing config and saved-profile migration.
4. Switch default launchers/services only after user approval. Stop and restore the existing owner first, preserve a rollback copy of config/state, then start the Rust owner. To roll back, stop Rust and restore its owned settings before restarting the legacy client.

## Linux USB without ADB (Android Open Accessory)

The Rust daemon accepts `--usb-transport aoa`, `adb`, or `auto`. The default
`auto` tries authorized ADB first. Use `aoa` for a persistent USB path that
never invokes adb, including after reconnects and manual D-Bus ConnectUsb
requests. This option selects the USB method. It leaves Wi-Fi policy alone.

1. Install USB access with `sudo bash tools/install_linux_udev.sh`. Connect one
   Samsung phone with a data cable. Switching into accessory mode resets USB
   and can briefly interrupt other USB sessions.
2. Run `pdalink daemon --usb-transport aoa` in place of the existing daemon
   command, keeping its environment and any group wrapper. Enable auto-connect
   or request ConnectUsb. For a foreground check with the daemon stopped, use
   `pdalink usb run --transport aoa` with the same state directory.
3. Unlock the phone and select PdaLink if prompted. Confirm the host name and
   fingerprint in the Product USB prompt before trusting it. Android USB
   debugging and Android USB tethering are both optional. AOA uses USB
   interface 0 on 18d1:2d00 or 18d1:2d01. The latter can also expose a
   separate debugging interface.
4. With the same PDALINK_STATE_HOME, check `pdalink status` for transport
   `aoa`, mode `proxy-ready`, and `forward_owned: false`. Test the proxy with
   `pdalink proxy test`. If the system TUN is enabled, check the route with
   `ip route get 1.1.1.1` and run
   `curl -4 --noproxy '*' --max-time 15 https://example.com/`.
   The tunnel uses IPv4, virtual DNS and HTTP CONNECT for TCP. Arbitrary
   UDP and ICMP are outside this transport.
5. To restore the previous automatic selection, remove the flag and restart
   the daemon. Reconnect the cable to leave accessory mode if necessary.
