# Fixed Wi-Fi Direct group and reconnect

## Audit (2026-11-03, before implementation)

- Host `buildWifiP2pConfig` already saves SSID/PSK in private preferences on
  API 29+. Band changes, Stop all, and restart do not erase them. There is no
  explicit rotation action. Credential generation uses asynchronous persistence.
- Host service is sticky and restores enabled transports on process restart,
  but there is no boot/package-update receiver. Missing groups and channel
  disconnection can leave sharing idle. No Android tethering API is used:
  multiple clients use the app's own HTTP sockets, with a separate USB listener.
- Connection QR already supports Direct at 192.168.49.1:8001. Inactive UI selects
  Wi-Fi off; Direct needs recommendation/default selection.
- Android client discards imported profiles at process death, returns non-sticky,
  and shuts down on Wi-Fi loss, request timeout, PAC failure or native exit.
  Its isolated VPN process needs one owner for persistent profile state.
- Linux QR import calls the manual Direct profile helper (autoconnect=no).
  Local-only IPv4 settings exist, but IPv6 ignore can leave external IPv6
  configuration. Import only joins/probes; it does not enable desktop internet.
  GTK `pdalink_client.py` controls the USB supervisor, not QR import.
- Windows QR import defaults to join only. WLAN XML uses manual connection.
  WinINET PAC already persists over restart/reconnect; Wintun has a separate,
  experimental process/route lifecycle and no unattended reboot supervisor.
- Existing design Q9/Q19 and HOST_AUTOMATION_PLAN prohibit background joining;
  this task supersedes that rule for an explicitly imported Direct profile.

## Implementation contract

Only explicit credential rotation changes an existing valid saved Direct pair.
App data clearing/uninstall loses it; API <29 cannot pin it. Stop all disables
reboot recovery until sharing is started again, while retaining credentials.
After the first unlock or an app update, the system broadcast restores saved
Direct and USB proxy states through the connectedDevice foreground service.
The proxy and Direct credentials remain in credential-encrypted storage.
Android can delay boot delivery, and force-stop, background restrictions,
revoked permissions or disabled Wi-Fi can prevent startup. If Android delivers
the broadcast but rejects the service start, tapping the resume notification
can retry when notifications are enabled. USB ADB forwarding and AOA accessory
permission are managed separately.

Android reports associated group members through WifiP2pManager. It does not
give an ordinary app failed WPA handshakes or attempts from unassociated
stations. On an owned fixed-credential group, three minutes without an
association after the last client drops triggers one recheck and recreation
with the same credentials if the group is still empty. A successful
association and a 15-minute cooldown are required before another recreation.
A normal departure can trigger the same heuristic, and a stall before the
first observed association cannot trigger it.

Android stores the imported URI privately with backup disabled. The VPN process
owns the enabled flag. A running foreground VPN retries transient outages;
Always-on VPN in Android Settings provides reboot startup. Network approval and
VPN approval remain mandatory. Android may require Wi-Fi approval again after
AP identity/BSSID changes even when SSID/PSK stay fixed. An unconditional
"forever, zero prompts" guarantee is therefore impossible with public APIs.
See [network requests](https://developer.android.com/develop/connectivity/wifi/wifi-bootstrap)
and [Always-on VPN](https://developer.android.com/develop/connectivity/vpn#always-on).
Do not enable lockdown: the proxy process must use the physical Wi-Fi network.

Windows onboarding uses the existing QR script and persistent WinINET PAC,
with an automatic WLAN profile. This provides reboot recovery for proxy-aware
apps without a background PdaLink process. Experimental Wintun remains manual
across client reboot and is not the supported connect-once entry point.

## Linux registration and recovery

For a registered native Direct group with a fresh matching beacon, repeated
P2P peer-not-found failures trigger a bounded supplicant Flush/Find, then
recreation of PdaLink's own NetworkManager profile. Set
`PDALINK_WIFI_DIRECT_MANAGED_FALLBACK=1` in the Rust daemon's environment to
also allow a temporary legacy Wi-Fi join to the matching BSSID. That mode
temporarily uses the managed radio and restores the previous Wi-Fi profile
on failure, link loss or disconnect. The default keeps the native Direct
attempts and the home association.

1. Start Wi-Fi Direct in the Android app and open the Connection QR. On the
   laptop, run `./tools/pdalink.sh connection import --camera` to scan it, use
   `connection import --image PATH` to read a QR image, or run
   `connection import` and paste the copied URI on standard input. The import
   joins the link and verifies an HTTPS request through the proxy.
2. Use `./tools/pdalink.sh wifi status` to check the link, TCP listener,
   HTTPS result, and upstream reachability. Add `--internet` when importing
   to apply the verified PAC to GNOME.
3. Turn on Auto Connect in the Linux desktop client, or run
   `./tools/pdalink.sh watch run --transport wifi-direct --no-system-service`.
   Turn Auto Connect off or use `./tools/pdalink.sh wifi disconnect` to cancel
   retries and disconnect the saved profile.

Native P2P needs NetworkManager, wpa_supplicant with `wpa_cli`, `iw`, `curl`,
and Python D-Bus bindings (on Debian and Ubuntu, `python3-dbus`). Use a Python
interpreter that can import the bindings. The session needs permission to
create and activate NetworkManager profiles and use the wpa_supplicant
control socket and system D-Bus API. On a host that restricts those operations,
ask its administrator to configure the required access.
The QR URI is a credential. Supply it through a QR scanner, image, or standard
input and avoid recording it. Use a private directory for any saved QR image.
For manual password entry, use `wifi connect --ask-password` or
`wifi connect --password-stdin`.

The native connection uses a NetworkManager `wifi-p2p` profile on
`p2p-dev-<iface>`. Once NetworkManager is configuring that profile,
wpa_supplicant joins using the stored credential. This preserves ordinary Wi-Fi.
The managed fallback scans for the registered network while connected to
ordinary Wi-Fi, switches for an attempted join and restores the prior network
if the link or proxy fails. The Direct profile never supplies a default route
or DNS. The watcher uses the exact registered SSID and credential and checks
the group owner address when available. It retries until disabled, spacing
scans about 45 seconds apart after the first minute of a long outage.
A successful HTTPS request ends the retry sequence. Applications need to
reopen any TCP streams interrupted by an outage.

## Optional Linux system tunnel

QR import still prepares the saved local-only Wi-Fi link. It does not enable
system routing. `./tools/pdalink.sh wifi tunnel start|stop|status` explicitly
controls the IPv4 TCP/DNS tunnel lifecycle without USB. The tunnel watcher
parks its routes and DNS on link or proxy loss, leaving ordinary routing in
effect, and restarts the adapter after a verified HTTPS request. Update the
installed root helper before using this path.

The built-in Linux adapter resolves the non-loopback proxy's upstream device
before creating the TUN or changing routes. Direct requires an on-link Wi-Fi
source in `192.168.49.0/24`. Every TCP CONNECT, including DNS-over-TCP, binds
with `SO_BINDTODEVICE`. Link/route removal therefore fails closed instead of
using `pdalink0`. This avoids a host-route lifecycle and keeps route cleanup
unchanged. Other remote proxies require a literal IPv4 endpoint and an existing
upstream route; loopback USB remains unbound. The state records the selected
device. An old remote-proxy state without binding is reported as UNBOUND.
External adapters must supply their own equivalent loop protection.

With Auto Connect enabled, a trusted authorized USB device and working
forwarded PAC take priority in the desktop watcher. If USB is unavailable,
the watcher verifies the PAC and HTTPS on the registered Direct profile.
Use `--wifi-direct-failover` or `PDALINK_WIFI_DIRECT_FAILOVER=1` to route
system traffic when the desktop watcher switches to Direct. On a new host,
use Connection Import before starting the watcher. Use
`--wifi-direct-join never` or `PDALINK_WIFI_DIRECT_JOIN=never` for passive
failover, which verifies an already-connected registered profile. Watcher
status reports the link and HTTPS result.

Return to USB requires 20 seconds of observed continuous health and 30 seconds
since selecting Direct. Startup, restart and resume reset USB health evidence.
An unavailable Direct link allows immediate recovery to healthy USB. Switching
stops only a watcher-owned tunnel via the existing service/root helper, then
starts the new proxy; failed cleanup prevents switching. Status and internet
health report/probe the selected endpoint. Applications need to reopen TCP
streams after a transport switch. Root DNS policy and the active Tailscale compatibility hook
apply equally to both transports.

Windows retains its automatic WLAN profile and owned `/32` route. Wintun also
constrains new proxy sockets with `IP_UNICAST_IF`, since a Wi-Fi outage may remove
the `/32`; a changed physical adapter index needs explicit stop/start. No
Windows reboot supervisor is added. Full manual acceptance criteria live in
[CLIENT_DEVICE_TESTS.md](CLIENT_DEVICE_TESTS.md); hardware remains unverified.

## Verification

All live network/phone/driver/service operations are deferred to manual testing.
Automated checks use dummy credentials and fake command runners only.

## Delivered behavior and remaining limits

The host retries a missing group/channel every 15 seconds without touching the
USB listener. Shutdown removes an owned group before clearing its ownership
flag, avoiding a leftover group after Stop all. Saved credentials are committed before use; stop and band switch
retain them. With Wi-Fi stopped, Connections → Rotate Wi-Fi Direct credentials
requires an explicit confirmation and invalidates every old client QR. Initial
creation or recovery from invalid/missing preferences also creates a pair.
Do not use the native-peer debug invitation/negotiation path for fixed-group
clients: that experimental path can negotiate platform credentials.

Android client preferences are backup-disabled and private to the app. The UI
stores its last import; only the isolated VPN process owns recovery intent and
its service profile, avoiding shared preference writes between processes.
Stale network/probe callbacks cannot restart an obsolete generation.
On upstream loss the VPN interface and tun2proxy worker remain running. Only the
Wi-Fi request is released; the process keeps its old Wi-Fi Network binding so
new proxy sockets fail while that Network is gone. A replacement Network is
bound before the PAC probe and before reporting Connected. The VPN process is
excluded from its own VPN, and the probe explicitly uses Network.openConnection.
Existing TCP streams still need application-level reconnection.

This deliberately avoids native stop/restart during Wi-Fi recovery. The pinned
[tun2proxy 0.8.2 general API](https://github.com/tun2proxy/tun2proxy/blob/v0.8.2/src/general_api.rs)
starts an unconditional process-exit watchdog after its async run returns; even
a quick graceful shutdown cannot cancel it. No native binary/API change is
needed for retained-engine recovery. Explicit Stop, revoke and profile replacement
still use native teardown and retain this upstream process-exit limitation;
they are outside transient Wi-Fi recovery.

Pinned retries continue indefinitely with 5–60 s backoff. SSID-only fallback
requires three consecutive fresh scan checks showing this SSID at another BSSID
with the saved pin absent. Missing, redacted, stale or repeated cached scans do
not establish a change. Fallback never deletes the pin. Successful acquisition
resets the policy to pinned requests, updating the pin only when readable.

No claim is made for whole-system Linux/Windows routing from QR import: PAC
serves proxy-aware apps. Wintun reboot recovery and a mature full-tunnel data
path remain outside the supported flow (ADR-0003/0004). Multiple clients share
one group and proxy; actual S21+ station limits require the simultaneous test.
OS policy may prefer another saved WLAN; unavailable radios, force-stop or
user-denied approval cannot be overridden by PdaLink.

The native Android dependency can be read from shared build tools without
creating `.tools` here: export `PDALINK_TUN2PROXY_LIBS` to the pinned
`android-deps/tun2proxy-0.8.2/tun2proxy-android-libs` directory before building.
Unit tests do not load JNI, but a usable client APK must include these libraries.

## Manual device verification (not performed by this change)

1. Install the built host and client APKs manually on the intended phones. Keep
   a recovery connection available. On the S21+, grant requested Wi-Fi and
   notification permissions, turn on Wi-Fi/mobile data, open Connections,
   select Wi-Fi Direct, and tap Apply Wi-Fi mode. Open Overview → Connection QR.
   Compare QR/SSID privately; never paste passwords or QR URIs into test logs.
2. On Linux with NetworkManager/GNOME, run once:
   `./tools/pdalink.sh connection import --camera --internet`.
   Grant NetworkManager authorization if prompted. On other desktops import
   without `--internet` and set the desktop PAC to
   `http://192.168.49.1:8001/proxy.pac` once. Test using
   `./tools/pdalink.sh wifi internet test` on GNOME. Inspect the imported profile
   in NetworkManager. Verify native autoconnect, no Direct default route or
   DHCP DNS, and disabled IPv6 on the Direct link. Ensure another connection still owns any physical default.
3. On Windows 10 and 11, run once in the user's PowerShell:
   `powershell -ExecutionPolicy Bypass -File .\tools\windows_connection_qr.ps1 -Camera`.
   Install Python/OpenCV first if camera decoding is needed, or place the URI
   on the clipboard and omit `-Camera`. Use the internet helper's `status` and
   `test` actions; confirm the WLAN profile is automatic and WinINET uses the
   fixed PAC. Wintun is not needed for this supported path.
4. On the Android client, scan once, tap Connect, grant Wi-Fi/network/VPN
   approvals, then enable Always-on VPN in Android's VPN settings (lockdown off).
   Browse from another app. Close/reopen the activity and verify the saved
   profile, without rescanning.
5. With all three clients connected simultaneously, make requests on each.
   On the host change band (test 2.4 GHz for broad compatibility), restart the
   app/service, reboot and unlock, update the APK with the same signing key,
   and toggle Wi-Fi off/on. After each event allow up to two minutes, confirm
   the same SSID/PSK privately and successful new requests from every client.
   Record any Android reapproval prompts instead of assuming they cannot occur.
6. Reboot each client, log in/unlock, and verify new requests resume without
   rescanning. Repeat after a long host outage and client sleep/resume. Android
   must show its foreground VPN notification; Windows/Linux retain PAC settings.
7. Stop all on the host and reboot: sharing must remain stopped. Start Direct
   again: credentials must match. Stop Wi-Fi, explicitly rotate credentials,
   start Direct and verify old profiles fail until the new QR is imported.
   Declining the rotation dialog must preserve credentials.
8. Independently verify the existing USB ADB forward to `127.0.0.1:8000` before,
   during and after Wi-Fi start, band change, stop and rotation. Verify Direct
   remains available when USB alone is stopped. Check Android tethering remains
   off and proxy requests use the phone's app sockets/mobile egress.
9. Test explicit cleanup: Android Disconnect stops retries, Windows internet
   `stop` restores the proxy and removes its WLAN profile, Linux
   `wifi internet stop --keep-wifi` restores the proxy while retaining the
   imported autoconnect profile. Remove that saved profile through OS settings
   to opt out of automatic joining entirely.

## Offline results

- Python discovery: 287 tests, 280 passed, 6 skipped (optional platform/GTK
  dependencies), one known pre-existing failure:
  `test_linux_install_dry_run_prints_udev_rules` (missing GTK packages).
- Android offline build and both Java unit suites: 38 host + 1 client tests pass.
  Client APK checked for pinned JNI libraries on arm64-v8a, armeabi-v7a, x86,
  and x86_64. APKs were built, not installed.
- `bash -n tools/pdalink.sh` and `git diff --check` pass.
- No on-device, NetworkManager activation, service configuration, native Windows
  or simultaneous-client test was performed. All require the manual procedure
  above; hardware recovery is not marked verified by unit tests.
