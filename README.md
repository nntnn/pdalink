# PdaLink

PdaLink is an Android-to-host internet-sharing prototype. It provides a local
Android proxy over USB, Wi-Fi Direct, or Android Local-Only Hotspot, plus host
route automation and diagnostic tooling for development and manual testing.

Install on native Linux:

```bash
./tools/pdalink.sh install
./tools/pdalink.sh device trust --connected --name my-phone --default
./tools/pdalink.sh config set auto_connect on_trusted_connect
./tools/pdalink.sh autostart enable
```

For a fresh-machine walkthrough, including LLM-agent instructions and USB
authorization branches, read `INSTALL.md`.

To connect an iPhone, iPad, Android device, Windows PC, or Linux PC with just
Wi-Fi and proxy settings, see [client-less setup](docs/CLIENTLESS.md).

Wi-Fi Direct is the recommended Wi-Fi transport for Android 10+ hosts: its
saved SSID/password survive restart and reboot. For one-time QR onboarding and
automatic recovery, see [fixed Direct groups](docs/WIFI_DIRECT_FIXED_GROUP.md).

Start with:

- `INSTALL.md`
- `docs/DELIVERY_PLAN.md`
- `docs/IMPLEMENTATION_PLAN.md`
- `docs/MANUAL_TEST.md`
- `docs/CONNECTION_QR.md`

Prototype layout:

- `android/`: Android app that serves the ADB USB proxy on loopback port `8000`
  and can concurrently serve either Wi-Fi Direct or a Local-Only Hotspot on
  port `8001`, plus a separate QR/VPN client app.
- `linux/`: Python helper for NetworkManager connection, proxy probing, and
  curl-based smoke tests, including an ADB USB-forward proxy mode and an
  experimental TUN/system-routing control plane.
- `tools/`: optional local Android SDK/Gradle/ADB bootstrap helpers.

Quick Linux-side checks:

```bash
python3 -m unittest discover -s tests
python3 linux/pdalink_lite.py --help
python3 linux/pdalink_lite.py doctor
./tools/pdalink.sh usb status
```

On Windows 10 hosts, WSL 1 is enough for source work, Python unit tests, and
shell syntax checks. It is not enough for the experimental system-routing path:
if `/dev/net/tun` is missing, do not run `system-start`.

Build the Android APK without Android Studio:

```bash
./tools/bootstrap_android_tools.sh
./tools/build_android_manual.sh
```

The manual builder uses the repo-local Temurin 17 JDK when the current `PATH`
does not provide a suitable JDK 17+ with `keytool`, `javac`, and
`jdk.compiler`. It can package `classes.dex` without requiring the system `zip`
command.

The bootstrap script verifies fixed-version downloads when a known SHA-256 is
available and warns before using version-floating downloads that cannot be
verified by default.

After the Android app is started and the laptop is on the phone's `DIRECT-*`
network, the fastest end-to-end check is:

```bash
./tools/e2e_smoke.sh
```

### Register a Linux host over Wi-Fi Direct

Start Wi-Fi Direct in the Android app and open its Connection QR. On a Linux
host prepared for native Wi-Fi Direct, run one of these commands from
the checkout to import the connection, join the group, and verify HTTPS
through the phone's proxy.

```bash
./tools/pdalink.sh connection import --camera
./tools/pdalink.sh connection import --image /path/to/connection-qr.png
./tools/pdalink.sh connection import
```

For the last command, paste the copied URI on standard input. The URI carries
the Wi-Fi password. Keep it out of shell arguments, terminal transcripts, and
shared logs. Append `--internet` to apply the verified PAC to GNOME. On other
desktops, configure proxy-aware apps using the endpoint reported by the CLI.

```bash
./tools/pdalink.sh wifi status
./tools/pdalink.sh watch run --transport wifi-direct --no-system-service
./tools/pdalink.sh wifi disconnect
```

`wifi status` reports the Direct link, TCP listener, HTTPS through the proxy,
and upstream reachability. Turn on Auto Connect in the Linux desktop client,
or use the standalone watcher above. The watcher retries the registered
network for as long as automatic connection is on, with scans spaced about
45 seconds apart after the first minute of a long outage. Turn Auto Connect
off or run `wifi disconnect` to cancel retries. The Direct link uses local
IPv4 addresses without becoming the default route or DNS provider.

With concurrent managed Wi-Fi and P2P-client support, the laptop keeps its
existing Wi-Fi connection. When the radio lacks that combination, a managed
join replaces the current Wi-Fi connection and the CLI warns before switching.
While the phone is away, the watcher restores the previous Wi-Fi and scans
without leaving it.
See [Linux registration and recovery](docs/WIFI_DIRECT_FIXED_GROUP.md).

For Linux IPv4 TCP/DNS system traffic, join the saved Direct profile and run:

```bash
./tools/pdalink.sh wifi tunnel start
./tools/pdalink.sh wifi tunnel status
./tools/pdalink.sh wifi tunnel stop
```

Refresh the installed root helper after updating this checkout. The tunnel
watcher removes its TUN routes and DNS while the phone is away and restores
the tunnel after verifying HTTPS through the phone. Non-loopback proxy
sockets bind to the verified upstream interface. The desktop watcher prefers
healthy USB and uses the registered Direct proxy when USB is unavailable.
To use the system tunnel on both paths, run `watch run --wifi-direct-failover`
or set `PDALINK_WIFI_DIRECT_FAILOVER=1`. Returning from healthy Direct requires
20 seconds of continuous USB health and a 30 second Direct dwell.
Use `--wifi-direct-join never` or `PDALINK_WIFI_DIRECT_JOIN=never` for passive
failover. See [auto-rejoin details](docs/WIFI_DIRECT_FIXED_GROUP.md).
See [client device tests](docs/CLIENT_DEVICE_TESTS.md) for setup, transport
selection, outage recovery, Windows Wintun, and Android Always-on VPN checks.

Starting Wi-Fi Direct is additive: the Android USB proxy remains on
`127.0.0.1:8000` for existing ADB forwards while the Direct proxy listens on
the group owner's assigned address at port `8001` (typically
`192.168.49.1:8001`). `wifi stop-android` removes only the Direct group and
listener; it does not stop the USB proxy. Use the app's `Stop all` action or the
full Android `STOP` action only when both transports should stop.

On Android 10 or later, the app can create the Direct group in Automatic,
2.4 GHz, or 5 GHz mode. Changing the selection recreates only the Direct group,
keeps its saved SSID/passphrase, and leaves the USB proxy running. The app
shows the requested band and actual operating frequency.

On phones that cannot run hotspot and Wi-Fi Direct together, use the hotspot
only as the APK-install safety path. Restore and verify USB first, then turn the
hotspot off before `wifi start-android`; the USB route keeps the laptop online
while it joins the `DIRECT-*` network.

Alternatively, open `Connections`, select `Local Hotspot`, and tap
`Apply Wi-Fi mode` in the Android app. Android creates a local Wi-Fi network
without a tethering upstream, and the app exposes its own internet proxy on the
dynamic target shown in `Overview`. Multiple clients
can join that SSID and use the same proxy while USB remains active. The host
must keep this Wi-Fi profile local-only, with no default gateway or DNS, because
joining the SSID by itself does not route internet traffic through the phone.

With an authorized ADB connection, Linux can read the active reservation and
update a dedicated local-only NetworkManager profile without displaying or
copying the generated password:

```bash
./tools/pdalink.sh wifi local-hotspot sync --mode auto --start-android --connect
```

`--start-android` is an ensure-active operation: it reuses the current
reservation and sends a start request only when Android reports the hotspot as
inactive. Repeating the command therefore does not rotate an active SSID or
password.

`auto` accepts each credential rotation and updates `pdalink-local-hotspot`.
`pinned` accepts the first observed credentials, stores only their hash in a
user-private file, and refuses to overwrite the profile after a rotation:

```bash
./tools/pdalink.sh wifi local-hotspot sync --mode pinned --connect
./tools/pdalink.sh wifi local-hotspot sync --mode pinned --reset-pin --connect
```

On Android 15/API 35 and earlier, the public Local-Only Hotspot API chooses the
SSID and password, so `pinned` is a host-side change guard, not a way to force a
fixed AP password. Android 16/API 36 adds a custom-configuration API, but this
build targets the current Android 15 phone and reports the Android-managed
credential policy in `Connections`.
PdaLink keeps one reservation alive and does not recreate it after a service
restart or status refresh. Its credentials remain stable for that reservation.
Stopping the hotspot releases Android's temporary, non-persisted configuration;
the next explicit start on Android 15 should be treated as a credential rotation.
Enable background profile refresh after trusted USB setup with
`./tools/pdalink.sh config set local_hotspot_credentials auto` (or `pinned`).
Automatic joining remains opt-in. `if_disconnected` joins only when there is no
unrelated active Wi-Fi connection (or the only Wi-Fi connection is the managed
PdaLink profile); `always` may replace another active Wi-Fi connection:

```bash
./tools/pdalink.sh config set local_hotspot_join if_disconnected
```

On an ordinary Linux host, the Local Hotspot PSK is marked agent-owned in
NetworkManager. PdaLink supplies it through a mode-`0600` one-use password file
during activation, then removes that file, so the generated secret is not
placed in process arguments or kept in the NetworkManager keyfile.

The managed Raspberry Pi Zero is intentionally different: unattended reboot
recovery requires the PSK to survive power loss. The restricted root target
helper writes it only to NetworkManager's root-owned mode-`0600` system
connection, enables autoconnect, and retries forever. The public target state
still contains only the credential fingerprint. If Android actually rotates
the reservation credentials, the Zero still needs the USB bootstrap path (or a
future independent control channel) to receive the replacement secret.

For Raspberry Pi Zero development, USB can also provide a stable management
network while retaining the serial console. This is a bootstrap/control plane,
not the intended product onboarding experience. On the Zero, install and test
the ACM + NCM composite gadget before making it persistent, then install the
restricted target helper:

```bash
sudo ./tools/setup_zero_usb_gadget.sh activate
# From the host: verify ping/SSH to 10.55.0.1.
sudo ./tools/setup_zero_usb_gadget.sh persist
```

On Linux, configure the USB interface and SSH alias, authorize the printed key
on the Zero, then run `sudo ./tools/install_zero_target.sh` on the Zero and
enable watcher relay:

```bash
./tools/setup_zero_usb_host.sh usb0
./tools/pdalink.sh config set local_hotspot_credentials auto
./tools/pdalink.sh config set local_hotspot_join if_disconnected
./tools/pdalink.sh config set local_hotspot_target pdalink-zero
```

The watcher sends the validated snapshot over key-authenticated SSH stdin to a
single no-argument sudo command. The Zero verifies that the SSID is actually on
2.4 GHz, stores the NetworkManager system connection with
`autoconnect=yes`, `autoconnect-retries=0`, and `psk-flags=0`, activates
`wlan0`, probes the phone proxy, updates the client service, and keeps only a
credential hash in root-private target state. Run the target installer after
authorizing the printed SSH key; it then disables password SSH while the serial
console remains available. The serial console is
still available at the stable `usb-PdaLink_Zero_2_W_Control_pdalink-zero2w-*`
device path.

`wifi connect` marks the NetworkManager profile as local-only
(`never-default`, ignored auto DNS, IPv6 ignored for manual joins) so an active
USB tether or normal internet connection keeps the default route. Ubuntu may
still show a "no internet" notification for the Direct SSID because that SSID is
only the local phone link; it is harmless as long as `wifi status` shows the
route to `192.168.49.1` on the Wi-Fi interface.

The watcher handles automatic rejoin for QR-imported Direct profiles, which
disable IPv6 on the local link. Start/stop and band changes retain host credentials.
After an explicit credential rotation, import the new Connection QR on each client.

The cross-platform host contract and native helper status are tracked in
`docs/HOST_AUTOMATION_PLAN.md`. Windows proxy and experimental Wintun helpers
now exist, but remain marked unverified until their Windows 10/11 real-host
smoke tests pass. macOS Wi-Fi Direct proxy setup remains manual.

For a USB-debugging-only prototype path, forward the Android proxy to localhost
and curl through USB:

```bash
./tools/pdalink.sh usb start --install android/app/build/manual/app-debug.apk
./tools/pdalink.sh usb test --no-start-android
./tools/pdalink.sh usb stop
```

This ADB USB path is the development and recovery transport. Product-mode
artifacts must not require Android USB debugging: the ADB-free USB product
transport has to carry the same proxy/TUN behavior with USB debugging disabled
before that path is considered product-ready.

For the ADB-free product path, inspect the product USB readiness gate before
attempting route changes:

```bash
./tools/pdalink.sh product-usb status
./tools/pdalink.sh product-usb check
./tools/pdalink.sh product-usb aoa-start --dry-run --serial SHA256:<host-fingerprint>
```

Real AOA handoff uses the phone's current `lsusb` id before accessory mode. On
the Samsung SM-G996N testbed, `04e8:6860` re-enumerated as Google AOA
`18d1:2d01`; Linux hosts need udev access for that id or `adb devices -l` will
report `no permissions`.

After the Android app shows Product USB mode, start the Linux bridge. It opens
the AOA bulk endpoints, exchanges the Product USB hello/trust frame, serves a
local `/proxy.pac`, and refreshes the readiness state consumed by the route
guard:

```bash
./tools/pdalink.sh product-usb bridge --local-port 18080
./tools/pdalink.sh watch once --transport product-usb --local-port 18080
```

The bridge marks `host_trust=trusted` only after the Android side replies to the
hello frame. AOA ids with ADB enabled, such as `18d1:2d01`, still report
`usb_debugging=on` and remain blocked for product-mode release validation until
Android USB debugging is disabled.

On Windows 10, this USB proxy path has been verified with repo-local Windows
platform-tools and a separate `tcp:18080 -> tcp:8000` ADB forward while leaving
the existing default route and unrelated ADB forwards untouched.

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\windows_usb_proxy_smoke.ps1
```

To make Windows proxy-aware traffic use the USB path without per-command `-x`
flags, enable the Windows user proxy wrapper:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\windows_usb_internet.ps1 start
powershell -ExecutionPolicy Bypass -File .\tools\windows_usb_internet.ps1 status
powershell -ExecutionPolicy Bypass -File .\tools\windows_usb_internet.ps1 stop
```

This backs up the current WinINET user proxy settings, points HTTP/HTTPS proxy
resolution at `127.0.0.1:18080`, verifies a system-proxy request, and restores
the previous settings on stop. It is the usable Windows USB internet mode for
proxy-aware applications.

Windows Wi-Fi Direct has two native client stages. Stage 1 joins the Android
`DIRECT-*` group, verifies the exact PAC before mutation, applies it to the
current user's WinINET settings, and restores the typed registry snapshot on
stop. The password is prompted as a `SecureString`; it is present only in the
temporary escaped WLAN XML and the Windows credential store.

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_internet.ps1 start `
  -Ssid 'DIRECT-...'
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_internet.ps1 status
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_internet.ps1 test
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_internet.ps1 stop
```

Stage 2 is an experimental IPv4 system tunnel. From an elevated PowerShell
window, install the pinned official signed Wintun 0.14.1 DLL once, then start
the client. It preserves a `/32` route to `192.168.49.1`, creates two owned
split-default IPv4 routes through Wintun, and configures DNS only on that owned
adapter. `stop` removes those exact values in reverse order.

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_tunnel.ps1 setup
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_tunnel.ps1 start `
  -Ssid 'DIRECT-...'
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_tunnel.ps1 status
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_tunnel.ps1 test
powershell -ExecutionPolicy Bypass -File .\tools\windows_wifi_direct_tunnel.ps1 stop
```

The tunnel requires native-architecture Python 3.10+ and supports the same
prototype packet set as Linux: IPv4 TCP plus UDP/53 DNS. IPv6, ICMP, arbitrary
UDP, and QUIC are not carried. The hand-built TCP state machine is diagnostic
rather than product-grade. The scripts and packet backend pass local static/unit checks,
but driver install, WLAN, WinINET, route, DNS, sleep/resume, and cleanup still
require the documented Windows 10/11 smoke before either Windows stage is
called verified.

For WSL 2 system-routing tests on a Windows host, keep the ADB forward on
Windows localhost and expose it to WSL through a temporary user-mode relay:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\windows_tcp_relay.ps1 `
  -ListenAddress 192.168.2.193 -ListenPort 18081 `
  -TargetAddress 127.0.0.1 -TargetPort 18080
```

Then run `system-start` in WSL 2 with
`--proxy-url http://192.168.2.193:18081`. On the verified Windows 10 / WSL 2
host, IPv4 TCP and UDP/53 DNS both worked through this path.

For experimental whole-system routing on Linux, inspect the TUN control-plane
plan and run the built-in USB internet adapter:

```bash
./tools/pdalink.sh system status --no-probe-proxy
./tools/pdalink.sh system plan
./tools/pdalink.sh system test --expect-offline
sudo python3 linux/pdalink_lite.py system-start
sudo ./tools/pdalink.sh system stop
```

To check whether Ubuntu is actually using PdaLink for internet egress, use the
connection status command. It combines the active tunnel state, transport readiness (ADB forward or
Direct Wi-Fi), proxy probe, active route, and a direct internet probe:

```bash
./tools/pdalink.sh connection status
./tools/pdalink.sh connection status --json
```

`connected` means the selected tunnel is up, `pdalink0` is the active route for the
probe target, and the internet probe succeeds. `degraded` means the tunnel is
up but Ubuntu is not routing through `pdalink0` or the probe failed.
`disconnected` means the local PdaLink path itself is not ready.

For native Linux, install the limited privilege rule once so future service
starts do not block on a password prompt:

```bash
sudo ./tools/install_linux_privileges.sh --user "$USER"
```

The installer copies root-owned helper files under `/opt/pdalink` and writes a
narrow sudoers rule for `system-start`, `system-stop`, and `system-down`. After
that, the service wrapper uses `sudo -n`; it either runs immediately or fails
fast with a setup error instead of waiting for a password.
Re-run the installer after updating PdaLink so the root-owned helper copy stays
in sync with the checked-out code. `system status` prints the runtime binary,
checkout binary, and runtime drift line when a state-tracked service is active.

Linux hosts also need udev access to the Android USB IDs used by the ADB and
Product USB paths. `./tools/pdalink.sh install` refreshes those rules by
default. If `./tools/adb.sh devices -l` reports `no permissions`, run:

```bash
./tools/pdalink.sh rescue udev
```

If ADB still reports `no permissions`, unplug and reconnect the phone so udev
can apply the refreshed rules to the new USB device node. `unauthorized` is a
different state: unlock the phone and approve the USB debugging RSA prompt.

For repeatable local operation after the USB proxy is reachable, use the service
wrapper without `sudo`. It keeps pid, state, and log files under
`.tools/runtime` and reuses `system-stop` for cleanup:

```bash
./tools/pdalink.sh system service start --proxy-url http://127.0.0.1:18080
./tools/pdalink.sh system service status --proxy-url http://127.0.0.1:18080
./tools/pdalink.sh system service logs
./tools/pdalink.sh system service stop --proxy-url http://127.0.0.1:18080
```

For native Linux daily use, run the watcher instead. It keeps the four-step USB
flow managed in the background: watch ADB, start the Android debug proxy, create
the USB forward and system route service, then clean up when the USB/debugging
state disappears. It also detects resume through logind (with a boot-clock gap
fallback), rechecks the proxy, TUN, routes, and DNS, and repairs only resources
that the watcher owns:

```bash
./tools/pdalink.sh device trust --connected --name my-phone --default
./tools/pdalink.sh config set auto_connect on_trusted_connect
./tools/pdalink.sh autostart enable
./tools/pdalink.sh watch run
./tools/pdalink.sh watch status
./tools/pdalink.sh watch once
```

If two phones are attached and a serial-selected forward fails with
`more than one device/emulator`, an older running ADB server may be incompatible
with the watcher's newer client, even though both report protocol 41. The watcher
logs `adb-server-mismatch`, confirms the selected phone is authorized, snapshots
all forwards, and runs `kill-server` / `start-server` with its configured ADB.
It restores foreign forwards with `--no-rebind` (logging each result), then retries
once. Restarting briefly interrupts every ADB connection and forward. A failed
snapshot prevents restart; restoration failures are logged for manual repair.
Attempts are limited to once per five minutes per watcher process; use
`--adb-server-restart-backoff SECONDS` (minimum 60) to increase the interval.
Disable recovery with `watch run --no-adb-server-restart` or
`PDALINK_ADB_SERVER_RESTART=0`. Failover failures appear in `watch status` as
`health-usb: <reason>` and in rate-limited `usb:` logs. Standalone
`usb-start --adb-serial SERIAL` reports the same mismatch with manual recovery guidance.

Ubuntu also has a native GTK4/libadwaita client. It is a D-Bus control surface
for the watcher; the UI never runs ADB, NetworkManager, or route commands
itself. The installer creates its desktop entry by default, or it can be
installed and opened separately:

```bash
sudo apt install python3-gi gir1.2-gtk-4.0 gir1.2-adw-1
./tools/pdalink.sh client install
./tools/pdalink.sh client run
```

The client shows separate device, USB-forward, Android-proxy, Ubuntu-tunnel,
Local-Hotspot, target-relay, and resume-recovery stages. `Disconnect` changes
the desired connection state but leaves the supervisor alive, so a later UI
request or configured trusted-device policy can connect again. Opening the
client also D-Bus-activates the watcher if it is not running.

`autostart enable` keeps a user-level watcher running in the background. When a
trusted USB-debugging phone is connected, the watcher starts the Android proxy,
creates the ADB forward, starts the system route service, and cleans it up when
the device disappears. The watcher assumes the Linux `adb` it invokes can see
the phone and that Linux can reach the resulting forward at
`http://127.0.0.1:18080`. WSL 2 development with a Windows-owned ADB server
still needs the manual Windows relay path instead of this native watcher.

```bash
./tools/pdalink.sh system service start --proxy-url http://192.168.2.193:18081
./tools/pdalink.sh system service status --proxy-url http://192.168.2.193:18081
./tools/pdalink.sh system service stop --proxy-url http://192.168.2.193:18081
```

Only run `system-start` on a real Linux or WSL 2 environment with
`/dev/net/tun`. If the Windows host is currently online through an existing
desktop network adapter, keep that adapter and the default Windows route
untouched; test this prototype through explicit proxy commands first.

`system-start` writes a runtime state file after routes are installed. If the
foreground shell is lost, `sudo ./tools/pdalink.sh system stop` uses that state
to stop the recorded process when possible and remove the recorded routes and
TUN interface.
