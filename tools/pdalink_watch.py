#!/usr/bin/env python3
"""Native Linux USB watcher for the PdaLink data path."""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import queue
import signal
import shutil
import threading
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
import subprocess
import sys
import time
from typing import Callable, Iterable
from urllib.error import URLError
from urllib.request import ProxyHandler, build_opener, urlopen


ROOT = Path(__file__).resolve().parents[1]
RUNTIME_DIR = ROOT / ".tools" / "runtime"
DEFAULT_STATE_FILE = RUNTIME_DIR / "pdalink-watch.json"
DEFAULT_LOCAL_PORT = int(os.getenv("PDALINK_USB_LOCAL_PORT", "18080"))
DIRECT_PROXY_URL = "http://192.168.49.1:8001"
DEFAULT_REMOTE_PORT = int(os.getenv("PDALINK_USB_REMOTE_PORT", "8000"))
ANDROID_DEBUG_ACTIVITY = "dev.pdalink.prototype/.DebugControlActivity"
ANDROID_PROXY_SERVICE = "dev.pdalink.prototype/.ProxyService"
ANDROID_ACTION_START = "dev.pdalink.prototype.START_USB"
ANDROID_ACTION_STOP_USB = "dev.pdalink.prototype.STOP_USB"

sys.path.insert(0, str(ROOT / "linux"))
import pdalink_lite  # noqa: E402

try:
    import pdalink_dbus  # noqa: E402
except ImportError:
    pdalink_dbus = None


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str = ""
    stderr: str = ""


class SubprocessRunner:
    def run(self, command: list[str], timeout: float) -> CommandResult:
        try:
            result = subprocess.run(command, text=True, capture_output=True, check=False, timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            stdout = exc.stdout if isinstance(exc.stdout, str) else ""
            stderr = exc.stderr if isinstance(exc.stderr, str) else ""
            return CommandResult(124, stdout, stderr or f"timeout after {timeout}s")
        except OSError as exc:
            return CommandResult(127, "", str(exc))
        return CommandResult(result.returncode, result.stdout, result.stderr)


class StopRequested(Exception):
    """Raised when the watcher receives a process termination signal."""


@dataclass
class WatchState:
    mode: str = "init"
    device_serial: str = ""
    device_state: str = ""
    forward_owned: bool = False
    service_owned: bool = False
    local_port: int = DEFAULT_LOCAL_PORT
    remote_port: int = DEFAULT_REMOTE_PORT
    proxy_url: str = ""
    last_error: str = ""
    last_error_code: str = ""
    last_transition_at: str = ""
    last_success_at: str = ""
    last_resume_at: str = ""
    hotspot_credential_fingerprint: str = ""
    hotspot_relay_fingerprint: str = ""
    health: dict[str, str] = field(default_factory=dict)
    updated_at: str = ""

    @classmethod
    def load(cls, path: Path) -> "WatchState":
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return cls()
        return cls(
            mode=str(payload.get("mode") or "init"),
            device_serial=str(payload.get("device_serial") or ""),
            device_state=str(payload.get("device_state") or ""),
            forward_owned=bool(payload.get("forward_owned")),
            service_owned=bool(payload.get("service_owned")),
            local_port=int(payload.get("local_port") or DEFAULT_LOCAL_PORT),
            remote_port=int(payload.get("remote_port") or DEFAULT_REMOTE_PORT),
            proxy_url=str(payload.get("proxy_url") or ""),
            last_error=str(payload.get("last_error") or ""),
            last_error_code=str(payload.get("last_error_code") or ""),
            last_transition_at=str(payload.get("last_transition_at") or payload.get("updated_at") or ""),
            last_success_at=str(payload.get("last_success_at") or ""),
            last_resume_at=str(payload.get("last_resume_at") or ""),
            hotspot_credential_fingerprint=str(payload.get("hotspot_credential_fingerprint") or ""),
            hotspot_relay_fingerprint=str(payload.get("hotspot_relay_fingerprint") or ""),
            health={
                str(key): str(value)
                for key, value in (payload.get("health") or {}).items()
            } if isinstance(payload.get("health"), dict) else {},
            updated_at=str(payload.get("updated_at") or ""),
        )

    def save(self, path: Path) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        self.updated_at = datetime.now(timezone.utc).isoformat()
        pdalink_lite.atomic_write_json(path, self.__dict__)


@dataclass
class DirectRetry:
    """Schedule scans from the end of each attempt, with no attempt limit."""

    due_at: float = 0.0
    failures: int = 0

    def ready(self, now: float) -> bool:
        return now >= self.due_at

    def failed(self, now: float) -> None:
        delays = (2.0, 5.0, 10.0, 15.0, 30.0, 45.0)
        self.due_at = now + delays[min(self.failures, len(delays) - 1)]
        self.failures = min(self.failures + 1, len(delays))


@dataclass(frozen=True)
class WatchConfig:
    adb: str
    transport: str = "adb"
    local_port: int = DEFAULT_LOCAL_PORT
    remote_port: int = DEFAULT_REMOTE_PORT
    proxy_url: str = ""
    poll_interval: float = 2.0
    verify_timeout: float = 15.0
    state_file: Path = DEFAULT_STATE_FILE
    root: Path = ROOT
    no_start_android: bool = False
    no_stop_android: bool = False
    no_system_service: bool = False
    dry_run: bool = False
    no_dns: bool = False
    tcp_idle_timeout: float | None = 0.0
    verbose_system: bool = False
    system_arg: tuple[str, ...] = field(default_factory=tuple)
    require_trusted: bool = True
    trusted_devices_file: Path | None = None
    config_file: Path | None = None
    product_usb_state_file: Path | None = None
    enable_dbus: bool = True
    # Seconds between end-to-end internet checks through the proxy while the
    # path is ready. 0 disables them (the library default, so tests and dry
    # runs never reach the network); the CLI enables them by default.
    internet_check_interval: float = 0.0
    internet_check_timeout: float = 6.0
    wifi_direct_failover: bool = False
    wifi_direct_join: str = "always"
    usb_return_delay: float = 20.0
    transport_min_dwell: float = 30.0
    adb_server_restart: bool = True
    adb_server_restart_backoff: float = 300.0

    @property
    def effective_proxy_url(self) -> str:
        if self.proxy_url:
            return self.proxy_url
        return f"http://127.0.0.1:{self.local_port}"


@dataclass(frozen=True)
class ForwardCheck:
    ok: bool
    owned: bool
    conflict: str = ""


@dataclass(frozen=True)
class ProxyCheck:
    ok: bool
    detail: str


@dataclass(frozen=True)
class ServiceCheck:
    running: bool
    healthy: bool
    detail: str
    proxy_url: str = ""


def boottime() -> float:
    clock = getattr(time, "CLOCK_BOOTTIME", None)
    if clock is None:
        return time.monotonic()
    return time.clock_gettime(clock)


def safe_detail(raw: str, fallback: str = "") -> str:
    lines = [line.strip() for line in raw.splitlines() if line.strip()]
    detail = lines[-1] if lines else fallback
    return detail[:500]


def parse_credential_fingerprint(raw: str) -> str:
    prefix = "credential-fingerprint: "
    for line in raw.splitlines():
        if line.startswith(prefix):
            value = line[len(prefix):].strip()
            if len(value) == 64 and all(char in "0123456789abcdef" for char in value):
                return value
    return ""


def default_adb_path() -> str:
    env = os.getenv("ADB")
    if env:
        return env
    repo_adb = ROOT / "tools" / "adb.sh"
    if repo_adb.exists() and os.access(repo_adb, os.X_OK):
        return str(repo_adb)
    adb = shutil.which("adb")
    return adb or str(repo_adb)


def shell_script_command(path: Path) -> list[str]:
    if os.access(path, os.X_OK):
        return [str(path)]
    return ["bash", str(path)]


def probe_proxy(proxy_url: str, timeout: float) -> ProxyCheck:
    url = proxy_url.rstrip("/") + "/proxy.pac"
    deadline = time.monotonic() + max(0.0, timeout)
    last_error = "not attempted"
    while True:
        try:
            with urlopen(url, timeout=min(2.0, max(0.1, timeout))) as response:
                if 200 <= response.status < 300:
                    return ProxyCheck(True, f"{url} HTTP {response.status}")
                last_error = f"{url} HTTP {response.status}"
        except (OSError, URLError) as exc:
            last_error = str(exc)
        if time.monotonic() >= deadline:
            return ProxyCheck(False, last_error)
        time.sleep(0.25)


INTERNET_CHECK_URL = "http://connectivitycheck.gstatic.com/generate_204"
INTERNET_FAILING_RECHECK = 15.0


def probe_internet(proxy_url: str, timeout: float) -> ProxyCheck:
    """Fetch a 204 endpoint through the PdaLink proxy to prove phone egress works."""
    opener = build_opener(ProxyHandler({"http": proxy_url, "https": proxy_url}))
    started = time.monotonic()
    try:
        with opener.open(INTERNET_CHECK_URL, timeout=max(0.5, timeout)) as response:
            elapsed_ms = int((time.monotonic() - started) * 1000)
            if response.status == 204:
                return ProxyCheck(True, f"HTTP 204 in {elapsed_ms} ms")
            return ProxyCheck(False, f"unexpected HTTP {response.status} in {elapsed_ms} ms")
    except (OSError, URLError) as exc:
        elapsed_ms = int((time.monotonic() - started) * 1000)
        return ProxyCheck(False, f"{exc} after {elapsed_ms} ms")


class PdaLinkWatcher:
    def __init__(
        self,
        config: WatchConfig,
        runner: SubprocessRunner | None = None,
        probe: Callable[[str, float], ProxyCheck] = probe_proxy,
        internet_probe: Callable[[str, float], ProxyCheck] = probe_internet,
        sleeper: Callable[[float], None] = time.sleep,
        boot_clock: Callable[[], float] = boottime,
        stdout = sys.stdout,
    ) -> None:
        self.config = config
        self.runner = runner or SubprocessRunner()
        self.probe = probe
        self.internet_probe = internet_probe
        self.internet_checked_at: float | None = None
        self.internet_health = ""
        self.internet_failures = 0
        self.sleeper = sleeper
        self.boot_clock = boot_clock
        self.stdout = stdout
        self.state = WatchState.load(config.state_file)
        self.active_proxy_url = (self.state.proxy_url if self.state.service_owned and self.state.proxy_url
                                 else config.effective_proxy_url)
        self.transport_since = self.boot_clock() if config.wifi_direct_failover else 0.0
        self.usb_healthy_since: float | None = None
        self.local_hotspot_sync_after = 0.0
        self.local_hotspot_sync_failures = 0
        self.target_relay_after = 0.0
        self.target_relay_failures = 0
        self.force_hotspot_start = False
        self.action_queue: queue.SimpleQueue[str] = queue.SimpleQueue()
        self.direct_stop_requested = threading.Event()
        self.stopping = False
        self.direct_registration_uuid = ""
        self.direct_autoconnect_verified = False
        self.direct_https_after = 0.0
        self.direct_pac_failures = 0
        self.direct_retry = DirectRetry()
        self.direct_home_restore_requested = False
        self.direct_home_restore_until: float | None = None
        self.direct_retry_owner: int | None = None
        self.wake_event = threading.Event()
        self.selected_serial = ""
        self.dbus_server = None
        self.adb_restart_after = 0.0
        self.error_log_after: dict[str, float] = {}
        self.direct_join_health = ""

    def log(self, message: str) -> None:
        print(message, file=self.stdout, flush=True)

    def adb_command(self, args: Iterable[str], serial: str = "") -> list[str]:
        command = [self.config.adb]
        if serial:
            command.extend(["-s", serial])
        command.extend(args)
        return command

    def run_read(self, command: list[str], timeout: float) -> CommandResult:
        return self.runner.run(command, timeout)

    def run_write(self, command: list[str], timeout: float) -> CommandResult:
        if self.config.dry_run:
            self.log("dry-run: " + " ".join(command))
            return CommandResult(0, "", "")
        return self.runner.run(command, timeout)

    def log_error(self, message: str) -> None:
        now = self.boot_clock()
        if now >= self.error_log_after.get(message, float("-inf")):
            self.log(message)
            self.error_log_after[message] = now + 60.0

    def run_forward(self, command: list[str], timeout: float = 10.0) -> CommandResult:
        result = self.run_write(command, timeout)
        serial = command[2] if command[1:2] == ["-s"] else ""
        if not serial or not pdalink_lite.adb_ambiguous_serial_failure(result):
            return result
        devices, listed = self.list_devices()
        if listed.returncode or not any(d.serial == serial and d.state == "device" for d in devices):
            return result
        reason = "adb-server-mismatch: serial-selected forward failed for authorized device"
        if not self.config.adb_server_restart:
            reason += "; automatic adb server restart disabled"
        elif self.boot_clock() < self.adb_restart_after:
            reason += "; adb server restart backoff active"
        else:
            # Never drop foreign forwards unless we have a successful snapshot.
            snapshot = self.run_read(self.adb_command(["forward", "--list"]), 5.0)
            if snapshot.returncode:
                reason += "; cannot snapshot forwards: " + (snapshot.stderr or snapshot.stdout).strip()
            else:
                self.adb_restart_after = self.boot_clock() + self.config.adb_server_restart_backoff
                version = self.run_read(self.adb_command(["version"]), 5.0)
                version_text = " ".join(version.stdout.split()) or "unknown"
                self.log_error(f"adb-server-mismatch: client {version_text} vs running server; restarting adb server")
                for action in ("kill-server", "start-server"):
                    restarted = self.run_write(self.adb_command([action]), 10.0)
                    if restarted.returncode:
                        reason += f"; {action} failed: " + (restarted.stderr or restarted.stdout).strip()
                        break
                else:
                    for forward in pdalink_lite.parse_adb_forward_list(snapshot.stdout):
                        owned = (self.state.forward_owned
                                 and forward.serial == self.state.device_serial
                                 and forward.local == f"tcp:{self.state.local_port}"
                                 and forward.remote == f"tcp:{self.state.remote_port}")
                        if owned:
                            continue
                        restored = self.run_write(self.adb_command(
                            ["forward", "--no-rebind", forward.local, forward.remote], forward.serial), 10.0)
                        detail = f"{forward.serial} {forward.local} {forward.remote}"
                        if restored.returncode:
                            self.log_error("adb-server-mismatch: restore failed " + detail + ": "
                                           + (restored.stderr or restored.stdout).strip())
                        else:
                            self.log("adb-server-mismatch: restored " + detail)
                    self.state.forward_owned = False
                    retried = self.run_write(command, timeout)
                    if retried.returncode == 0:
                        return retried
                    result = retried
                    reason += "; retry failed"
        detail = reason + ": " + (result.stderr or result.stdout).strip()
        self.log_error(detail)
        return CommandResult(result.returncode, result.stdout, detail)

    def state_signature(self) -> tuple[object, ...]:
        return (
            self.state.mode,
            self.state.device_serial,
            self.state.device_state,
            self.state.forward_owned,
            self.state.service_owned,
            self.state.local_port,
            self.state.remote_port,
            self.state.proxy_url,
            self.state.last_error,
            self.state.last_error_code,
            self.state.hotspot_credential_fingerprint,
            self.state.hotspot_relay_fingerprint,
            tuple(sorted(self.state.health.items())),
        )

    def save_state(
        self,
        mode: str,
        device: pdalink_lite.AdbDevice | None = None,
        error: str = "",
        error_code: str = "",
        health: dict[str, str] | None = None,
        force: bool = False,
    ) -> bool:
        before = self.state_signature()
        previous_mode = self.state.mode
        self.state.mode = mode
        self.state.device_serial = device.serial if device else ""
        self.state.device_state = device.state if device else ""
        self.state.local_port = self.config.local_port
        self.state.remote_port = self.config.remote_port
        self.state.proxy_url = self.active_proxy_url
        self.state.last_error = error
        self.state.last_error_code = error_code
        if health is not None:
            self.state.health = dict(health)
        if self.direct_join_health:
            self.state.health["direct_join"] = self.direct_join_health
        else:
            self.state.health.pop("direct_join", None)
        self.state.health["transport"] = self.active_transport
        changed = before != self.state_signature()
        if not changed and not force:
            return False
        now = datetime.now(timezone.utc).isoformat()
        self.state.last_transition_at = now
        if mode == "ready" and previous_mode != "ready":
            self.state.last_success_at = now
        self.state.save(self.config.state_file)
        if self.dbus_server is not None:
            self.dbus_server.emit_state_changed(self.state.__dict__)
        return True

    def enqueue_action(self, action: str) -> None:
        if action in ("disconnect", "connect-usb", "connect-hotspot"):
            self.direct_stop_requested.set()
        self.action_queue.put(action)
        self.wake_event.set()

    def update_user_config(self, **values: str) -> tuple[bool, str]:
        path = self.config.config_file or pdalink_lite.default_config_path()
        try:
            config = pdalink_lite.load_user_config(path)
            config.update(values)
            pdalink_lite.write_user_config(path, config)
        except (OSError, ValueError) as exc:
            return False, str(exc)
        return True, ""

    def process_actions(self) -> tuple[bool, str]:
        while True:
            try:
                action = self.action_queue.get_nowait()
            except queue.Empty:
                return True, ""
            if action == "retry":
                self.reset_direct_join()
                continue
            if action == "resume":
                self.handle_resume()
                continue
            if action == "enable-auto-connect":
                try:
                    if self.config.transport in ("wifi-direct", "adb") and not self.config.dry_run:
                        pdalink_lite.enable_registered_wifi_direct()
                except (OSError, pdalink_lite.WifiDirectError) as exc:
                    return False, str(exc)
                self.reset_direct_join()
                if self.config.transport == "wifi-direct":
                    continue
            if action in ("disconnect", "connect-usb", "connect-hotspot"):
                try:
                    direct = pdalink_lite.load_wifi_direct_registration()
                    if direct and direct.enabled and not self.config.dry_run:
                        pdalink_lite.disable_registered_wifi_direct(wait_for_restore=False)
                except (OSError, pdalink_lite.WifiDirectError) as exc:
                    if self.config.transport == "wifi-direct":
                        return False, str(exc)
                    self.log_error(f"Wi-Fi Direct disconnect: {exc}")
                finally:
                    self.direct_stop_requested.clear()
                if self.config.transport == "wifi-direct":
                    continue
            if action == "disconnect":
                ok, error = self.update_user_config(auto_connect="off")
            elif action in ("connect-usb", "enable-auto-connect"):
                ok, error = self.update_user_config(auto_connect="on_trusted_connect")
            elif action == "connect-hotspot":
                ok, error = self.update_user_config(
                    auto_connect="on_trusted_connect",
                    local_hotspot_credentials="auto",
                    local_hotspot_join="if_disconnected",
                )
                if ok:
                    self.force_hotspot_start = True
            else:
                ok, error = False, f"unknown control action: {action}"
            if not ok:
                return False, error

    def handle_resume(self) -> None:
        self.usb_healthy_since = None  # Sleep is not evidence of continuous USB health.
        now = datetime.now(timezone.utc).isoformat()
        self.state.last_resume_at = now
        self.local_hotspot_sync_after = 0.0
        self.local_hotspot_sync_failures = 0
        self.target_relay_after = 0.0
        self.target_relay_failures = 0
        if self.save_state(
            "recovering-resume",
            self.previous_device(),
            health={"resume": "checking"},
            force=True,
        ):
            self.log("recovering-resume: validating transport, proxy, route, and DNS")

    def previous_device(self) -> pdalink_lite.AdbDevice | None:
        if not self.state.device_serial:
            return None
        return pdalink_lite.AdbDevice(self.state.device_serial, self.state.device_state or "device")

    def list_devices(self) -> tuple[list[pdalink_lite.AdbDevice], CommandResult]:
        result = self.run_read(self.adb_command(["devices", "-l"]), timeout=5.0)
        if result.returncode != 0:
            return [], result
        return pdalink_lite.parse_adb_devices(result.stdout), result

    def user_config(self) -> dict[str, str]:
        try:
            return pdalink_lite.load_user_config(self.config.config_file)
        except ValueError as exc:
            self.log(f"user config: invalid ({exc})")
            return pdalink_lite.default_user_config()

    def choose_device(self, devices: list[pdalink_lite.AdbDevice]) -> pdalink_lite.AdbDevice | None:
        ready = [device for device in devices if device.ok]
        if not self.config.require_trusted:
            return ready[0] if ready else None
        try:
            store = pdalink_lite.load_trusted_devices(self.config.trusted_devices_file)
        except ValueError as exc:
            self.log(f"trusted devices: invalid ({exc})")
            return None
        trusted = [device for device in ready if device.serial in store.devices]
        if not trusted:
            return None
        if store.default_serial:
            for device in trusted:
                if device.serial == store.default_serial:
                    return device
            return None
        if len(trusted) == 1:
            return trusted[0]
        return None

    def trust_block_reason(self, devices: list[pdalink_lite.AdbDevice]) -> str:
        ready = [device for device in devices if device.ok]
        if not ready:
            return ""
        if not self.config.require_trusted:
            return ""
        try:
            store = pdalink_lite.load_trusted_devices(self.config.trusted_devices_file)
        except ValueError as exc:
            return f"trusted devices invalid: {exc}"
        trusted = [device for device in ready if device.serial in store.devices]
        if not store.devices:
            return "no trusted Android device configured"
        if not trusted:
            return "authorized device is not trusted"
        if store.default_serial and all(device.serial != store.default_serial for device in trusted):
            return f"default trusted device {store.default_serial} is not connected"
        if len(trusted) > 1 and not store.default_serial:
            return "multiple trusted devices connected; set a default"
        return ""

    def forward_check(self, serial: str) -> ForwardCheck:
        result = self.run_read(self.adb_command(["forward", "--list"], serial=serial), timeout=5.0)
        if result.returncode != 0:
            return ForwardCheck(False, False, (result.stderr or result.stdout).strip() or "adb forward --list failed")

        for forward in pdalink_lite.parse_adb_forward_list(result.stdout):
            if forward.local_port != self.config.local_port:
                continue
            expected_remote = f"tcp:{self.config.remote_port}"
            expected_local = f"tcp:{self.config.local_port}"
            if forward.serial == serial and forward.local == expected_local and forward.remote == expected_remote:
                owned = (
                    self.state.forward_owned
                    and self.state.device_serial == serial
                    and self.state.local_port == self.config.local_port
                    and self.state.remote_port == self.config.remote_port
                )
                return ForwardCheck(True, owned)
            return ForwardCheck(
                False,
                False,
                f"tcp:{self.config.local_port} is already forwarded to {forward.remote} for {forward.serial}",
            )
        return ForwardCheck(False, False)

    def ensure_forward(self, device: pdalink_lite.AdbDevice) -> tuple[bool, str]:
        check = self.forward_check(device.serial)
        if check.conflict:
            return False, check.conflict
        if check.ok:
            self.state.forward_owned = check.owned
            return True, ""

        command = self.adb_command(
            ["forward", f"tcp:{self.config.local_port}", f"tcp:{self.config.remote_port}"],
            serial=device.serial,
        )
        result = self.run_forward(command, timeout=10.0)
        if result.returncode != 0:
            return False, (result.stderr or result.stdout).strip() or "adb forward failed"
        self.state.forward_owned = not self.config.dry_run
        return True, ""

    def start_android(self, device: pdalink_lite.AdbDevice) -> tuple[bool, str]:
        if self.config.no_start_android:
            return True, ""
        result = self.run_write(
            self.adb_command(
                ["shell", "am", "start-foreground-service", "-n", ANDROID_PROXY_SERVICE, "-a", ANDROID_ACTION_START],
                serial=device.serial,
            ),
            timeout=10.0,
        )
        if result.returncode != 0:
            return False, (result.stderr or result.stdout).strip() or "failed to start Android proxy"
        return True, ""

    def stop_android(self, device: pdalink_lite.AdbDevice | None) -> None:
        if self.config.no_stop_android or device is None:
            return
        self.run_write(
            self.adb_command(
                ["shell", "am", "start-foreground-service", "-n", ANDROID_PROXY_SERVICE, "-a", ANDROID_ACTION_STOP_USB],
                serial=device.serial,
            ),
            timeout=10.0,
        )

    def service_args(self, command: str) -> list[str]:
        user_config = self.user_config()
        args = shell_script_command(self.config.root / "tools" / "pdalink.sh")
        args.extend(["system", "service", command])
        args.extend(["--proxy-url", self.active_proxy_url])
        args.extend(["--route-mode", user_config["route_mode"]])
        args.extend(["--dns-mode", user_config["dns_mode"]])
        args.extend(self.config.system_arg)
        if command == "start" and self.selected_serial:
            args.extend(["--adb-serial", self.selected_serial])
        if command == "start":
            if self.config.no_dns:
                args.append("--no-dns")
            if self.config.tcp_idle_timeout is not None:
                args.extend(["--tcp-idle-timeout", str(self.config.tcp_idle_timeout)])
            if self.config.verbose_system:
                args.append("--verbose")
            if self.config.transport == "product-usb":
                state_path = self.config.product_usb_state_file or pdalink_lite.default_product_usb_state_path()
                args.extend(["--require-product-usb", "--product-usb-state-file", str(state_path)])
        return args

    def service_check(self) -> ServiceCheck:
        result = self.run_read(self.service_args("status"), timeout=10.0)
        running = "wrapper: RUNNING" in result.stdout
        saved_proxy = next((line.removeprefix("state-proxy: ").strip()
                            for line in result.stdout.splitlines()
                            if line.startswith("state-proxy: ")), "")
        healthy = (running and result.returncode == 0
                   and "upstream-device: UNBOUND" not in result.stdout
                   and (not saved_proxy or saved_proxy == self.active_proxy_url))
        detail = safe_detail(result.stderr or result.stdout, "system service status unavailable")
        return ServiceCheck(running, healthy, detail, saved_proxy)

    def service_running(self) -> bool:
        return self.service_check().running

    def start_service(self, *, require_owned: bool = False) -> tuple[bool, str]:
        if self.config.no_system_service:
            return True, ""
        check = self.service_check()
        if require_owned and check.running and not self.state.service_owned:
            return False, "the system service is owned by another PdaLink session"
        if check.healthy:
            self.state.service_owned = bool(self.state.service_owned)
            return True, ""
        if check.running:
            if not self.state.service_owned:
                return False, "system service is running but unhealthy and is not owned by this watcher"
            result = self.run_write(self.service_args("stop"), timeout=30.0)
            if result.returncode != 0:
                return False, safe_detail(
                    result.stderr or result.stdout,
                    "unhealthy system service could not be stopped safely",
                )
            self.state.service_owned = False
        try:
            result = self.run_write(self.service_args("start"), timeout=60.0)
        except (KeyboardInterrupt, StopRequested):
            # The wrapper may already have spawned its adapter when interrupted.
            self.state.service_owned = not self.config.dry_run
            raise
        if result.returncode != 0:
            return False, (result.stderr or result.stdout).strip() or "system service start failed"
        self.state.service_owned = not self.config.dry_run
        return True, ""

    def hotspot_backoff(self, failures: int) -> float:
        return (5.0, 15.0, 60.0, 300.0)[min(max(failures - 1, 0), 3)]

    def sync_local_hotspot_credentials(
            self,
            device: pdalink_lite.AdbDevice,
            user_config: dict[str, str]) -> dict[str, str]:
        health = {
            "hotspot": self.state.health.get("hotspot", "off"),
            "hotspot_target": self.state.health.get("hotspot_target", "off"),
        }
        mode = user_config.get("local_hotspot_credentials", "off")
        if mode == "off":
            return {"hotspot": "off", "hotspot_target": "off"}
        if time.monotonic() < self.local_hotspot_sync_after:
            return health
        command = [
            sys.executable,
            str(self.config.root / "linux" / "pdalink_lite.py"),
            "local-hotspot-sync",
            "--mode", mode,
            "--serial", device.serial,
            "--wait", "15" if self.force_hotspot_start else "0",
        ]
        if self.force_hotspot_start:
            command.append("--start-android")
        else:
            command.append("--if-active")
        join_policy = user_config.get("local_hotspot_join", "off")
        if self.force_hotspot_start or self.should_join_local_hotspot(join_policy):
            command.append("--connect")
        result = self.run_write(command, timeout=60.0)
        inactive = result.returncode == 0 and "inactive" in result.stdout
        self.force_hotspot_start = False
        if result.returncode != 0:
            self.local_hotspot_sync_failures += 1
            delay = self.hotspot_backoff(self.local_hotspot_sync_failures)
            self.local_hotspot_sync_after = time.monotonic() + delay
            detail = safe_detail(result.stderr or result.stdout, f"exit {result.returncode}")
            health["hotspot"] = f"error: {detail}"
            self.log(f"local-hotspot-sync: {detail}; retry in {int(delay)}s; USB remains active")
            return health

        self.local_hotspot_sync_failures = 0
        self.local_hotspot_sync_after = time.monotonic() + (30.0 if not inactive else 15.0)
        if inactive:
            health["hotspot"] = "inactive"
            return health

        fingerprint = parse_credential_fingerprint(result.stdout)
        if fingerprint:
            self.state.hotspot_credential_fingerprint = fingerprint
        health["hotspot"] = "ready"
        target = user_config.get("local_hotspot_target", "off")
        if target == "off":
            return health
        if fingerprint and fingerprint == self.state.hotspot_relay_fingerprint:
            health["hotspot_target"] = "ready"
            return health
        if time.monotonic() < self.target_relay_after:
            health["hotspot_target"] = "waiting-retry"
            return health

        relay_command = [
            sys.executable,
            str(self.config.root / "linux" / "pdalink_lite.py"),
            "local-hotspot-target-sync",
            "--serial", device.serial,
            "--target", target,
        ]
        relay = self.run_write(relay_command, timeout=50.0)
        if relay.returncode != 0:
            self.target_relay_failures += 1
            delay = self.hotspot_backoff(self.target_relay_failures)
            self.target_relay_after = time.monotonic() + delay
            self.local_hotspot_sync_after = min(self.local_hotspot_sync_after, self.target_relay_after)
            detail = safe_detail(relay.stderr or relay.stdout, f"exit {relay.returncode}")
            health["hotspot_target"] = f"error: {detail}"
            self.log(f"local-hotspot-target: {detail}; retry in {int(delay)}s")
            return health

        self.target_relay_failures = 0
        self.target_relay_after = 0.0
        if fingerprint:
            self.state.hotspot_relay_fingerprint = fingerprint
        health["hotspot_target"] = "ready"
        return health

    def should_join_local_hotspot(self, policy: str) -> bool:
        if policy == "off":
            return False
        if policy == "always":
            return True
        if policy != "if_disconnected":
            self.log(f"local-hotspot join: invalid policy {policy!r}")
            return False
        wifi_connections = [
            connection for connection in pdalink_lite.active_nm_connections()
            if connection.type == "802-11-wireless"
        ]
        return not wifi_connections or all(
            connection.name == pdalink_lite.LOCAL_HOTSPOT_PROFILE_NAME
            for connection in wifi_connections
        )

    def stop_service(self) -> None:
        if self.config.no_system_service or not self.state.service_owned:
            return
        check = self.service_check()
        if check.running and check.proxy_url and check.proxy_url != self.active_proxy_url:
            self.state.service_owned = False
            return
        result = self.run_write(self.service_args("stop"), timeout=30.0)
        if result.returncode == 0:
            self.state.service_owned = False

    def remove_forward(self, device: pdalink_lite.AdbDevice | None = None) -> None:
        if not self.state.forward_owned:
            return
        result = self.run_forward(
            self.adb_command(
                ["forward", "--remove", f"tcp:{self.config.local_port}"],
                serial=device.serial if device else self.state.device_serial,
            ),
            timeout=10.0,
        )
        if result.returncode == 0:
            self.state.forward_owned = False

    def cleanup(
        self,
        mode: str,
        device: pdalink_lite.AdbDevice | None,
        error: str = "",
        error_code: str = "",
        health: dict[str, str] | None = None,
        stop_android: bool = True,
        stop_device: pdalink_lite.AdbDevice | None = None,
    ) -> int:
        self.reset_internet_check()
        self.stop_service()
        self.remove_forward(stop_device or device)
        if stop_android:
            self.stop_android(stop_device or device)
        changed = self.save_state(mode, device, error, error_code, health)
        if changed:
            if error:
                self.log(f"{mode}: {error}")
            else:
                self.log(mode)
        return 1 if error else 0

    @property
    def active_transport(self) -> str:
        if (self.active_proxy_url == DIRECT_PROXY_URL or self.direct_registration_uuid
                or self.config.transport == "wifi-direct"):
            return "wifi-direct"
        return self.config.transport

    def release_direct_retry(self) -> None:
        if self.direct_retry_owner is not None:
            os.close(self.direct_retry_owner)
            self.direct_retry_owner = None

    def owns_direct_retry(self) -> bool:
        if self.direct_retry_owner is None:
            try:
                self.direct_retry_owner = pdalink_lite.wifi_direct_lock("reconnect", blocking=False)
            except BlockingIOError:
                return False
        return True

    def reset_direct_join(self) -> None:
        self.release_direct_retry()
        self.direct_join_health = ""
        self.direct_https_after = 0.0
        self.direct_pac_failures = 0
        self.direct_autoconnect_verified = False
        self.direct_retry = DirectRetry()
        self.direct_home_restore_requested = False
        self.direct_home_restore_until = None

    def wait_for_managed_home(self, registration: pdalink_lite.WifiDirectRegistration) -> bool:
        requested = pdalink_lite.deactivate_registered_wifi(
            registration, strict=True, restore=not self.direct_home_restore_requested, wait_for_restore=False)
        # A saved profile may be unavailable. Ask once before scanning, and
        # wait only while NetworkManager has an ordinary Wi-Fi activation in progress.
        if requested:
            self.direct_home_restore_requested = True
            self.direct_home_restore_until = self.boot_clock() + 15.0
            return True
        if not pdalink_lite.wifi_device_activating(registration.iface):
            return False
        now = self.boot_clock()
        if self.direct_home_restore_until is None:
            self.direct_home_restore_until = now + 15.0
        return now < self.direct_home_restore_until

    def switch_proxy(self, target: str, *, manage_service: bool = True) -> bool:
        if target == self.active_proxy_url:
            return True
        if manage_service and not self.config.no_system_service:
            check = self.service_check()
            if check.running and not self.state.service_owned:
                self.log("transport switch refused: service is not watcher-owned")
                return False
        self.stop_service()  # Uses the OLD URL for state ownership validation.
        if self.state.service_owned:
            self.log("transport switch refused: old service could not be stopped")
            return False
        self.active_proxy_url = target
        self.transport_since = self.boot_clock()
        self.reset_internet_check()
        return True

    def reconcile_registered_wifi(self, registration: pdalink_lite.WifiDirectRegistration,
                                  *, use_system_service: bool = False, usb_health: str = "") -> int:
        bundle = registration.bundle
        if registration.uuid != self.direct_registration_uuid:
            self.reset_direct_join()
            self.direct_registration_uuid = registration.uuid
        if not self.switch_proxy(bundle.proxy_url, manage_service=use_system_service):
            return 1
        health = {"wifi_link": "checking", "proxy": "not-checked", "internet": "not-checked",
                  "upstream": "not-checked"}
        if usb_health:
            health["usb"] = usb_health

        def cancelled():
            return (self.stopping or self.direct_stop_requested.is_set()
                    or pdalink_lite.current_wifi_direct_registration(registration) is None
                    or (self.config.transport == "adb"
                        and self.user_config()["auto_connect"] != "on_trusted_connect"))

        def recovering(error: str = "") -> None:
            if use_system_service:
                self.stop_service()
                health["system"] = "cleanup-failed" if self.state.service_owned else "parked"
            # Log transitions only; each retry updates the deadline without logging.
            starting = self.state.mode != "recovering-wifi-direct"
            self.save_state("recovering-wifi-direct", error=error,
                            error_code="wifi-direct-failed" if error else "", health=health)
            if starting:
                self.log("direct-join: recovering" + (": " + error if error else ""))

        owns_retry = False
        try:
            pdalink_lite.check_wifi_direct_cancelled(cancelled)
            owns_retry = (not self.config.dry_run and self.config.wifi_direct_join != "never"
                          and self.owns_direct_retry())
            if not self.direct_autoconnect_verified and owns_retry:
                # Migrate old native profiles before the first scan in an outage.
                pdalink_lite.verify_registered_wifi_autoconnect(registration)
                self.direct_autoconnect_verified = True
            if not pdalink_lite.wifi_direct_registered_link(registration):
                self.direct_https_after = 0.0
                self.direct_pac_failures = 0
                health["wifi_link"] = "down"
                self.direct_join_health = "backoff"
                recovering(self.state.last_error if self.state.mode == "recovering-wifi-direct" else "")
                if use_system_service and self.state.service_owned:
                    return 1  # Retry owned DNS/route cleanup before activation.
                if not owns_retry or not self.direct_retry.ready(self.boot_clock()):
                    return 1
                try:
                    lock = pdalink_lite.wifi_direct_lock("join", blocking=False)
                except BlockingIOError:
                    return 1  # Import or another watcher owns the activation.
                try:
                    pdalink_lite.check_wifi_direct_cancelled(cancelled)
                    if not registration.native and self.wait_for_managed_home(registration):
                        return 1
                    self.direct_home_restore_until = None
                    pdalink_lite.join_registered_wifi_direct(registration, cancelled, wait_for_restore=False)
                    registration = pdalink_lite.current_wifi_direct_registration(registration) or registration
                finally:
                    os.close(lock)

            health["wifi_link"] = "ready"
            pac, detail = pdalink_lite.expected_pdalink_pac_status(bundle.host, bundle.port, timeout=1.0)
            pdalink_lite.check_wifi_direct_cancelled(cancelled)
            health["proxy"] = pac
            if pac != "active":
                self.direct_pac_failures += 1
                raise pdalink_lite.WifiDirectError("Direct proxy listener/PAC: " + detail)
            self.direct_pac_failures = 0
            health["proxy"] = "ready"
            if self.boot_clock() >= self.direct_https_after:
                if not self.direct_retry.ready(self.boot_clock()):
                    recovering(self.state.last_error)
                    return 1
                result = pdalink_lite.check_wifi_proxy_https(bundle.host, bundle.port, cancelled=cancelled)
                health["upstream"] = "ready" if result.connect == 200 else "unreachable"
                health["internet"] = "ready" if result.ok else "unreachable"
                if not result.ok:
                    raise pdalink_lite.WifiDirectError(
                        f"Direct HTTPS request failed (CONNECT={result.connect:03d} HTTPS={result.http:03d})")
                if self.state.mode != "ready":
                    self.log(f"direct-verify: CONNECT={result.connect:03d} HTTPS={result.http:03d} "
                             f"total={result.elapsed}s")
                self.direct_https_after = self.boot_clock() + max(2.0, self.config.internet_check_interval)
            else:
                health.update(internet="ready", upstream="ready")
            pdalink_lite.check_wifi_direct_cancelled(cancelled)
        except pdalink_lite.WifiDirectCancelled:
            if use_system_service:
                self.stop_service()
            return 1
        except (OSError, pdalink_lite.WifiDirectError) as exc:
            self.direct_https_after = 0.0
            self.direct_join_health = "backoff"
            recovering(str(exc))
            # A managed connection has replaced the regular Wi-Fi. Restore it
            # whenever the proxy is unusable, even when NM still shows it up.
            # For native P2P, recycle stale local links after two failed PACs.
            restore_managed = not registration.native and health["wifi_link"] == "ready"
            if owns_retry and (restore_managed or self.direct_pac_failures >= 2):
                try:
                    lock = pdalink_lite.wifi_direct_lock("join", blocking=False)
                except BlockingIOError:
                    pass
                else:
                    try:
                        if not cancelled():
                            requested = pdalink_lite.deactivate_registered_wifi(registration, wait_for_restore=False)
                            if restore_managed and requested:
                                self.direct_home_restore_requested = True
                                self.direct_home_restore_until = self.boot_clock() + 15.0
                            self.direct_pac_failures = 0
                    finally:
                        os.close(lock)
            if self.direct_retry.ready(self.boot_clock()):
                self.direct_retry.failed(self.boot_clock())
            return 1

        self.direct_join_health = "ok"
        self.direct_retry = DirectRetry()
        self.direct_home_restore_requested = False
        self.direct_home_restore_until = None
        ok, error = self.start_service(require_owned=True) if use_system_service else (True, "")
        if cancelled():
            if use_system_service:
                self.stop_service()
            return 1
        health["system"] = ("ready" if use_system_service else "not-requested") if ok else "error"
        if self.save_state("ready" if ok else "service-start-failed", error=error, health=health) and ok:
            self.log("ready: wifi-direct -> " + bundle.proxy_url)
        return 0 if ok else 1

    def direct_registration_for_usb(self) -> pdalink_lite.WifiDirectRegistration | None:
        try:
            return pdalink_lite.load_wifi_direct_registration()
        except pdalink_lite.WifiDirectError as exc:
            self.log_error(f"Wi-Fi Direct registration: {exc}")
            return None

    def reconcile(self) -> int:
        if self.config.transport == "wifi-direct":
            ok, error = self.process_actions()
            if not ok:
                self.stop_service()
                self.save_state("control-failed", error=error, error_code="control-failed")
                return 1
            try:
                registration = pdalink_lite.load_wifi_direct_registration()
            except pdalink_lite.WifiDirectError as exc:
                self.stop_service()
                self.reset_direct_join()
                self.save_state("recovering-wifi-direct", error=str(exc), error_code="wifi-direct-failed")
                return 1
            if registration and registration.enabled:
                return self.reconcile_registered_wifi(registration, use_system_service=not self.config.no_system_service)
            self.stop_service()
            self.reset_direct_join()
            self.direct_registration_uuid = ""
            self.save_state("auto-connect-off", health={"wifi_link": "stopped", "proxy": "not-checked",
                                                        "internet": "not-checked", "upstream": "not-checked"})
            return 0 if not self.state.service_owned else 1
        registration = (self.direct_registration_for_usb()
                        if self.config.transport == "adb" and self.user_config()["auto_connect"] == "on_trusted_connect"
                        else None)
        if not registration or not registration.enabled:
            self.reset_direct_join()
            self.direct_registration_uuid = ""
            if not self.switch_proxy(self.config.effective_proxy_url, manage_service=False):
                return 1
            return self.reconcile_adb()
        actions_ok, error = self.process_actions()
        if not actions_ok:
            return self.cleanup("control-failed", self.previous_device(), error,
                                "control-failed", stop_android=False)
        if self.user_config()["auto_connect"] != "on_trusted_connect":
            return self.reconcile_adb()
        registration = self.direct_registration_for_usb()
        usb_url = self.config.effective_proxy_url
        devices, result = self.list_devices()
        device = self.choose_device(devices) if result.returncode == 0 else None
        usb_ok = False
        usb_error = (result.stderr or result.stdout).strip() if result.returncode else "unavailable"
        if device is not None:
            forward = self.forward_check(device.serial)
            usb_error = forward.conflict or "USB proxy unreachable"
            if not forward.conflict:
                if not forward.ok or not self.probe(usb_url, 2.0).ok:
                    started, usb_error = self.start_android(device)
                    if started:
                        forwarded, usb_error = self.ensure_forward(device)
                        if forwarded and self.state.forward_owned:
                            self.state.device_serial = device.serial
                            self.state.local_port = self.config.local_port
                            self.state.remote_port = self.config.remote_port
                usb_ok = self.forward_check(device.serial).ok and self.probe(usb_url, 2.0).ok
        if not usb_ok:
            usb_error = usb_error or "USB proxy unreachable"
            self.log_error("usb: " + usb_error)
        now = self.boot_clock()
        if not usb_ok:
            self.usb_healthy_since = None
        elif self.usb_healthy_since is None:
            self.usb_healthy_since = now
        if registration and registration.enabled:
            on_direct = self.active_proxy_url == registration.bundle.proxy_url
            keep_direct = on_direct and self.state.mode == "ready" and usb_ok and (
                now - self.usb_healthy_since < self.config.usb_return_delay
                or now - self.transport_since < self.config.transport_min_dwell)
            if not usb_ok or keep_direct:
                if device is None:
                    self.remove_forward(self.previous_device())
                status = self.reconcile_registered_wifi(
                    registration, use_system_service=self.config.wifi_direct_failover and not self.config.no_system_service,
                    usb_health="ready" if usb_ok else usb_error)
                if not usb_ok or status == 0:
                    return status
        self.reset_direct_join()
        self.direct_registration_uuid = ""
        if not self.switch_proxy(usb_url, manage_service=False):
            return 1
        return self.reconcile_adb()

    def reconcile_adb(self) -> int:
        if self.config.transport == "product-usb":
            return self.reconcile_product_usb()

        actions_ok, actions_error = self.process_actions()
        if not actions_ok:
            return self.cleanup(
                "control-failed",
                self.previous_device(),
                actions_error,
                "control-failed",
                {"control": "error"},
                stop_android=False,
            )

        user_config = self.user_config()
        if user_config["auto_connect"] == "off":
            return self.cleanup(
                "auto-connect-off",
                None,
                "auto_connect is off",
                "auto-connect-off",
                {"device": "not-checked", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
                stop_device=self.previous_device(),
            )
        if user_config["auto_connect"] == "when_offline":
            return self.cleanup(
                "waiting-offline-policy",
                None,
                "auto_connect=when_offline is not implemented yet; use on_trusted_connect for automatic routing",
                "offline-policy-unimplemented",
                {"device": "not-checked", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
                stop_device=self.previous_device(),
            )

        devices, result = self.list_devices()
        if result.returncode != 0:
            return self.cleanup(
                "adb-missing",
                None,
                safe_detail(result.stderr or result.stdout, "adb unavailable"),
                "adb-unavailable",
                {"device": "error", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
            )

        device = self.choose_device(devices)
        if device is None:
            trust_reason = self.trust_block_reason(devices)
            if trust_reason:
                return self.cleanup(
                    "waiting-trusted-device",
                    None,
                    trust_reason,
                    "device-untrusted",
                    {"device": "untrusted", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
                    stop_device=self.previous_device(),
                )
            if devices:
                states = ", ".join(f"{item.serial}:{item.state}" for item in devices)
                return self.cleanup(
                    "waiting-adb-authorization",
                    None,
                    f"no authorized Android device ({states})",
                    "adb-authorization-required",
                    {"device": "unauthorized", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
                )
            return self.cleanup(
                "waiting-usb",
                None,
                "no Android device listed",
                "usb-disconnected",
                {"device": "missing", "forward": "stopped", "proxy": "stopped", "system": "stopped"},
            )

        self.selected_serial = device.serial
        health = {"device": "ready", "forward": "checking", "proxy": "checking", "system": "checking"}

        preflight_forward = self.forward_check(device.serial)
        if preflight_forward.conflict:
            health.update({"forward": "conflict", "proxy": "not-checked", "system": "stopped"})
            return self.cleanup(
                "forward-failed",
                device,
                preflight_forward.conflict,
                "forward-conflict",
                health,
                stop_android=False,
            )

        proxy: ProxyCheck | None = None
        if preflight_forward.ok:
            self.state.forward_owned = preflight_forward.owned
            health["forward"] = "ready"
            proxy = self.probe(self.active_proxy_url, self.config.verify_timeout)
            if not proxy.ok:
                ok, error = self.start_android(device)
                if not ok:
                    health.update({"proxy": "error", "system": "stopped"})
                    return self.cleanup(
                        "android-start-failed", device, error, "android-start-failed", health, stop_android=False
                    )
        else:
            ok, error = self.start_android(device)
            if not ok:
                health.update({"forward": "missing", "proxy": "error", "system": "stopped"})
                return self.cleanup(
                    "android-start-failed", device, error, "android-start-failed", health, stop_android=False
                )
            ok, error = self.ensure_forward(device)
            if not ok:
                health.update({"forward": "error", "proxy": "not-checked", "system": "stopped"})
                return self.cleanup("forward-failed", device, error, "forward-create-failed", health)
            health["forward"] = "ready"

        if proxy is None or not proxy.ok:
            proxy = self.probe(self.active_proxy_url, self.config.verify_timeout)
        if not proxy.ok and preflight_forward.ok and self.state.forward_owned:
            self.remove_forward(device)
            ok, error = self.ensure_forward(device)
            if not ok:
                health.update({"forward": "error", "proxy": "unreachable", "system": "stopped"})
                return self.cleanup("forward-failed", device, error, "forward-repair-failed", health)
            health["forward"] = "repaired"
            proxy = self.probe(self.active_proxy_url, self.config.verify_timeout)
        if not proxy.ok:
            health.update({"proxy": "unreachable", "system": "stopped"})
            return self.cleanup(
                "proxy-unreachable", device, proxy.detail, "proxy-unreachable", health
            )
        health["proxy"] = "ready"

        ok, error = self.start_service()
        if not ok:
            health["system"] = "error"
            return self.cleanup(
                "service-start-failed", device, error, "system-service-failed", health
            )
        health["system"] = "ready"

        health.update(self.sync_local_hotspot_credentials(device, user_config))
        internet = self.check_internet()
        if internet:
            health["internet"] = internet

        if self.save_state("ready", device, health=health):
            self.log(f"ready: {device.serial} -> {self.active_proxy_url}")
        return 0

    def check_internet(self) -> str:
        """Return "ok"/"failing" for phone egress, re-probing on an interval.

        A failing check is reported, not acted on: tearing down the USB path
        because the phone's LTE is slow would make a flaky link worse.
        """
        interval = self.config.internet_check_interval
        if interval <= 0:
            return ""
        now = self.boot_clock()
        wait = INTERNET_FAILING_RECHECK if self.internet_health == "failing" else interval
        if self.internet_checked_at is not None and now - self.internet_checked_at < wait:
            return self.internet_health
        check = self.internet_probe(self.active_proxy_url, self.config.internet_check_timeout)
        self.internet_checked_at = self.boot_clock()
        previous = self.internet_health
        if check.ok:
            if previous == "failing":
                self.log(f"internet: recovered after {self.internet_failures} failed check(s) ({check.detail})")
            elif previous == "":
                self.log(f"internet: ok ({check.detail})")
            self.internet_failures = 0
            self.internet_health = "ok"
        else:
            self.internet_failures += 1
            self.log(f"internet: check {self.internet_failures} failed through proxy: {check.detail}")
            self.internet_health = "failing"
        return self.internet_health

    def reset_internet_check(self) -> None:
        self.internet_checked_at = None
        self.internet_health = ""
        self.internet_failures = 0

    def cleanup_product_usb(self, mode: str, error: str = "") -> int:
        self.stop_service()
        self.state.forward_owned = False
        self.save_state(mode, None, error)
        if error:
            self.log(f"{mode}: {error}")
        else:
            self.log(mode)
        return 1 if error else 0

    def product_usb_status(self) -> pdalink_lite.ProductUsbStatus:
        state_path = self.config.product_usb_state_file or pdalink_lite.default_product_usb_state_path()
        return pdalink_lite.product_usb_status_from_state(pdalink_lite.load_product_usb_state(state_path))

    def reconcile_product_usb(self) -> int:
        user_config = self.user_config()
        if user_config["auto_connect"] == "off":
            return self.cleanup_product_usb("auto-connect-off", "auto_connect is off")
        if user_config["auto_connect"] == "when_offline":
            return self.cleanup_product_usb(
                "waiting-offline-policy",
                "auto_connect=when_offline is not implemented yet; use on_trusted_connect for automatic routing",
            )

        try:
            product_status = self.product_usb_status()
        except ValueError as exc:
            return self.cleanup_product_usb("waiting-product-usb", str(exc))
        if not product_status.ready:
            return self.cleanup_product_usb("waiting-product-usb", product_status.readiness)

        proxy = self.probe(self.active_proxy_url, self.config.verify_timeout)
        if not proxy.ok:
            return self.cleanup_product_usb("proxy-unreachable", proxy.detail)

        if self.service_running() and not self.state.service_owned:
            return self.cleanup_product_usb(
                "service-conflict",
                "system service is already running outside product USB watcher",
            )

        ok, error = self.start_service()
        if not ok:
            return self.cleanup_product_usb("service-start-failed", error)

        self.state.forward_owned = False
        self.save_state("ready", None)
        self.log(f"ready: product-usb -> {self.active_proxy_url}")
        return 0

    def status(self) -> int:
        if self.config.transport == "wifi-direct":
            return pdalink_lite.wifi_status(argparse.Namespace(
                ports=str(pdalink_lite.DEFAULT_PORTS[0]), host=pdalink_lite.DEFAULT_HOST,
                iface=None, ssid_pattern="DIRECT-"))
        if self.config.transport == "product-usb":
            return self.status_product_usb()

        devices, result = self.list_devices()
        print("PdaLink watcher status", file=self.stdout)
        print(f"transport: {self.state.health.get('transport', self.active_transport)}", file=self.stdout)
        print(pdalink_lite.ADB_TRANSPORT_LINE, file=self.stdout)
        print(f"state-file: {self.config.state_file}", file=self.stdout)
        print(f"proxy: {self.active_proxy_url}", file=self.stdout)
        print(f"managed-forward: {'yes' if self.state.forward_owned else 'no'}", file=self.stdout)
        print(f"managed-service: {'yes' if self.state.service_owned else 'no'}", file=self.stdout)
        print(f"mode: {self.state.mode}", file=self.stdout)
        if self.state.last_transition_at:
            print(f"last-transition: {self.state.last_transition_at}", file=self.stdout)
        if self.state.last_resume_at:
            print(f"last-resume: {self.state.last_resume_at}", file=self.stdout)
        if result.returncode != 0:
            print(f"adb: FAIL {(result.stderr or result.stdout).strip()}", file=self.stdout)
            if self.active_transport != "wifi-direct":
                return 1
        device = self.choose_device(devices)
        if self.active_transport == "wifi-direct":
            proxy = self.probe(self.active_proxy_url, min(self.config.verify_timeout, 2.0))
            print(f"proxy: {'OK' if proxy.ok else 'FAIL'} {proxy.detail}", file=self.stdout)
        if device:
            print(f"device: OK {device.serial}", file=self.stdout)
            forward = self.forward_check(device.serial)
            if forward.conflict:
                print(f"forward: CONFLICT {forward.conflict}", file=self.stdout)
            else:
                print(f"forward: {'OK' if forward.ok else 'MISSING'} tcp:{self.config.local_port} -> tcp:{self.config.remote_port}", file=self.stdout)
            proxy = self.probe(self.active_proxy_url, min(self.config.verify_timeout, 2.0))
            print(f"proxy: {'OK' if proxy.ok else 'FAIL'} {proxy.detail}", file=self.stdout)
        elif devices:
            states = ", ".join(f"{item.serial}:{item.state}" for item in devices)
            print(f"device: FAIL {states}", file=self.stdout)
        else:
            print("device: MISSING", file=self.stdout)
        service = "RUNNING" if self.service_running() else "MISSING"
        print(f"system-service: {service}", file=self.stdout)
        if self.state.last_error:
            print(f"last-error: {self.state.last_error}", file=self.stdout)
        for name, value in sorted(self.state.health.items()):
            print(f"health-{name}: {value}", file=self.stdout)
        return 0

    def status_product_usb(self) -> int:
        print("PdaLink watcher status", file=self.stdout)
        print(f"transport: {self.state.health.get('transport', self.active_transport)}", file=self.stdout)
        print(pdalink_lite.PRODUCT_USB_TRANSPORT_LINE, file=self.stdout)
        print(f"state-file: {self.config.state_file}", file=self.stdout)
        product_state_path = self.config.product_usb_state_file or pdalink_lite.default_product_usb_state_path()
        print(f"product-usb-state: {product_state_path}", file=self.stdout)
        print(f"proxy: {self.active_proxy_url}", file=self.stdout)
        print(f"managed-service: {'yes' if self.state.service_owned else 'no'}", file=self.stdout)
        try:
            product_status = self.product_usb_status()
            print(f"product-usb-readiness: {product_status.readiness}", file=self.stdout)
        except ValueError as exc:
            print(f"product-usb-readiness: invalid ({exc})", file=self.stdout)
        service = "RUNNING" if self.service_running() else "MISSING"
        print(f"system-service: {service}", file=self.stdout)
        if self.state.last_error:
            print(f"last-error: {self.state.last_error}", file=self.stdout)
        return 0

    def request_stop(self, signum: int, frame) -> None:
        if self.config.transport != "wifi-direct" and not self.direct_registration_uuid:
            raise_stop_requested(signum, frame)
        # Let a finite D-Bus allocation finish so its group handle can be removed.
        self.stopping = True
        self.wake_event.set()

    def run_loop(self, max_loops: int | None = None) -> int:
        loops = 0
        status = 0
        last_awake = self.boot_clock()
        previous_handlers = install_stop_signal_handlers(self.request_stop)
        if self.config.enable_dbus and pdalink_dbus is not None:
            self.dbus_server = pdalink_dbus.PdaLinkDbusServer(
                state_file=self.config.state_file,
                on_action=self.enqueue_action,
                log=self.log,
            )
            self.dbus_server.start()
        try:
            while True:
                if self.stopping:
                    raise StopRequested("watcher stopping")
                self.wake_event.clear()
                now = self.boot_clock()
                if loops and now - last_awake > max(10.0, self.config.poll_interval * 5.0):
                    self.handle_resume()
                status = self.reconcile()
                if self.stopping:
                    raise StopRequested("watcher stopping")
                loops += 1
                if max_loops is not None and loops >= max_loops:
                    return status
                last_awake = self.boot_clock()
                delay = max(0.1, self.config.poll_interval)
                if self.sleeper is time.sleep:
                    self.wake_event.wait(delay)
                else:
                    self.sleeper(delay)
        except (KeyboardInterrupt, StopRequested):
            restore_signal_handlers(previous_handlers)
            previous_handlers = {}
            if self.active_transport == "wifi-direct" and (self.direct_registration_uuid
                                                            or self.config.transport == "wifi-direct"):
                self.stop_service()
                self.save_state("stopped", error="system route cleanup failed" if self.state.service_owned else "")
                return 1 if self.state.service_owned else 0
            devices, _ = self.list_devices()
            device = self.choose_device(devices)
            return self.cleanup("stopped", device)
        finally:
            self.release_direct_retry()
            if self.dbus_server is not None:
                self.dbus_server.stop()
            restore_signal_handlers(previous_handlers)


def install_stop_signal_handlers(handler) -> dict[int, signal.Handlers]:
    previous_handlers = {}
    for signum in (signal.SIGTERM, signal.SIGINT):
        previous_handlers[signum] = signal.getsignal(signum)
        signal.signal(signum, handler)
    return previous_handlers


def restore_signal_handlers(previous_handlers: dict[int, signal.Handlers]) -> None:
    for signum, handler in previous_handlers.items():
        signal.signal(signum, handler)


def raise_stop_requested(signum: int, _frame) -> None:
    name = signal.Signals(signum).name
    raise StopRequested(name)


def add_common_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--wifi-direct-failover", action="store_true",
                        default=os.getenv("PDALINK_WIFI_DIRECT_FAILOVER", "0") == "1")
    parser.add_argument("--wifi-direct-join", choices=("always", "never"),
                        default=os.getenv("PDALINK_WIFI_DIRECT_JOIN", "always"))
    parser.add_argument("--adb", default=default_adb_path())
    parser.add_argument("--no-adb-server-restart", dest="adb_server_restart", action="store_false",
                        default=os.getenv("PDALINK_ADB_SERVER_RESTART", "1") != "0")
    parser.add_argument("--adb-server-restart-backoff", type=float, default=300.0,
                        help="minimum seconds between adb server restart attempts (default: 300)")
    parser.add_argument("--transport", choices=("adb", "product-usb", "wifi-direct"), default=os.getenv("PDALINK_WATCH_TRANSPORT", "adb"))
    parser.add_argument("--local-port", type=int, default=DEFAULT_LOCAL_PORT)
    parser.add_argument("--remote-port", type=int, default=DEFAULT_REMOTE_PORT)
    parser.add_argument("--proxy-url", default=os.getenv("PDALINK_SYSTEM_PROXY", ""))
    parser.add_argument("--state-file", type=Path, default=Path(os.getenv("PDALINK_WATCH_STATE", DEFAULT_STATE_FILE)))
    parser.add_argument("--verify-timeout", "--probe-timeout", dest="verify_timeout", type=float, default=15.0)
    parser.add_argument("--poll-interval", type=float, default=2.0)
    parser.add_argument("--no-start-android", action="store_true")
    parser.add_argument("--no-stop-android", action="store_true")
    service_mode = parser.add_mutually_exclusive_group()
    service_mode.add_argument("--no-system-service", action="store_true")
    service_mode.add_argument("--system-service", action="store_true",
                              help="enable whole-system routing with the standalone Wi-Fi Direct watcher")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--allow-untrusted", dest="require_trusted", action="store_false")
    parser.add_argument("--trusted-devices-file", type=Path)
    parser.add_argument("--config-file", type=Path)
    parser.add_argument("--product-usb-state-file", type=Path)
    parser.add_argument("--no-dbus", dest="enable_dbus", action="store_false")
    parser.add_argument("--no-dns", action="store_true")
    parser.add_argument("--tcp-idle-timeout", type=float, default=0.0)
    parser.add_argument(
        "--internet-check-interval",
        type=float,
        default=float(os.getenv("PDALINK_INTERNET_CHECK_INTERVAL", "60")),
        help="seconds between end-to-end internet checks through the proxy while ready; 0 disables",
    )
    parser.add_argument("--verbose-system", action="store_true")
    parser.add_argument(
        "--system-arg",
        action="append",
        default=[],
        help="extra argument passed to system service commands; repeat for option names and values",
    )


def config_from_args(args: argparse.Namespace) -> WatchConfig:
    return WatchConfig(
        adb=args.adb,
        adb_server_restart=args.adb_server_restart,
        adb_server_restart_backoff=max(60.0, args.adb_server_restart_backoff),
        wifi_direct_failover=args.wifi_direct_failover,
        wifi_direct_join=args.wifi_direct_join,
        transport=args.transport,
        local_port=args.local_port,
        remote_port=args.remote_port,
        proxy_url=args.proxy_url,
        poll_interval=args.poll_interval,
        verify_timeout=args.verify_timeout,
        state_file=args.state_file,
        no_start_android=args.no_start_android,
        no_stop_android=args.no_stop_android,
        no_system_service=args.no_system_service or (args.transport == "wifi-direct" and not args.system_service),
        dry_run=args.dry_run,
        require_trusted=args.require_trusted,
        trusted_devices_file=args.trusted_devices_file,
        config_file=args.config_file,
        product_usb_state_file=args.product_usb_state_file,
        enable_dbus=args.enable_dbus,
        no_dns=args.no_dns,
        tcp_idle_timeout=args.tcp_idle_timeout,
        internet_check_interval=args.internet_check_interval,
        verbose_system=args.verbose_system,
        system_arg=tuple(args.system_arg),
    )


def direct_tunnel_pid(pid_file: Path, state_file: Path) -> int | None:
    try:
        pid = int(pid_file.read_text())
        if pid <= 1:
            return None
        command = (Path("/proc") / str(pid) / "cmdline").read_bytes().split(b"\0")
    except (OSError, ValueError):
        return None
    expected = [str(Path(__file__).resolve()), "run", "--transport", "wifi-direct",
                "--system-service", "--no-dbus", "--state-file", str(state_file)]
    if command[1:len(expected) + 1] == [os.fsencode(argument) for argument in expected]:
        return pid
    return None


def direct_tunnel_command(args: argparse.Namespace) -> int:
    runtime = Path(os.getenv("PDALINK_RUNTIME_DIR", str(RUNTIME_DIR)))
    runtime.mkdir(parents=True, exist_ok=True)
    pid_file = runtime / "pdalink-wifi-tunnel.pid"
    state_file = runtime / "pdalink-wifi-tunnel.json"
    log_file = runtime / "pdalink-wifi-tunnel.log"
    service_args = args.system_args

    child = None
    previous_state = state_file.stat().st_mtime_ns if state_file.exists() else None
    with (runtime / "pdalink-wifi-tunnel.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        pid = direct_tunnel_pid(pid_file, state_file)
        if args.action == "start" and pid is None:
            registration = pdalink_lite.load_wifi_direct_registration()
            if not registration or not registration.enabled:
                print("Enable automatic connection for a registered Wi-Fi Direct phone first.", file=sys.stderr)
                return 1
            command = [sys.executable, str(Path(__file__).resolve()), "run", "--transport", "wifi-direct",
                       "--system-service", "--no-dbus", "--state-file", str(state_file)]
            command.extend(f"--system-arg={argument}" for argument in service_args)
            with log_file.open("w", encoding="utf-8") as log:
                child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log,
                                         stderr=subprocess.STDOUT, start_new_session=True)
            pid = child.pid
            pid_file.write_text(f"{pid}\n", encoding="utf-8")
        elif args.action == "stop" and pid is not None:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass

    if args.action == "stop":
        deadline = time.monotonic() + 30.0
        while direct_tunnel_pid(pid_file, state_file) == pid and pid is not None and time.monotonic() < deadline:
            time.sleep(0.1)
        if pid is not None and direct_tunnel_pid(pid_file, state_file) == pid:
            print(f"Wi-Fi Direct tunnel has not stopped. See {log_file}", file=sys.stderr)
            return 1
        state = WatchState.load(state_file)
        if state.service_owned:
            print(f"Wi-Fi Direct tunnel cleanup is incomplete. See {log_file}", file=sys.stderr)
            return 1
        print("Wi-Fi Direct tunnel stopped.")
        return 0

    if args.action == "start":
        # Return when routing is ready or the watcher has entered recovery.
        deadline = time.monotonic() + 45.0
        detail = "did not become ready"
        while time.monotonic() < deadline:
            if direct_tunnel_pid(pid_file, state_file) != pid:
                break
            if state_file.exists() and (child is None or state_file.stat().st_mtime_ns != previous_state):
                state = WatchState.load(state_file)
                if state.mode in ("ready", "recovering-wifi-direct"):
                    print(f"Wi-Fi Direct tunnel: {state.mode}")
                    return 0
                if state.mode in ("service-start-failed", "control-failed", "auto-connect-off"):
                    detail = state.last_error or state.mode
                    break
            time.sleep(0.1)
        if child is not None and child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=30.0)
            except subprocess.TimeoutExpired:
                detail += "; watcher is still shutting down"
        print(f"Wi-Fi Direct tunnel: {detail}. See {log_file}", file=sys.stderr)
        return 1

    state = WatchState.load(state_file)
    print(f"Wi-Fi Direct tunnel: {state.mode if pid is not None else 'stopped'}", flush=True)
    print(f"watcher log: {log_file}", flush=True)
    proxy_url = state.proxy_url or DIRECT_PROXY_URL
    status = shell_script_command(ROOT / "tools/pdalink_system_service.sh")
    subprocess.run([*status, "status", "--proxy-url", proxy_url, *service_args], check=False)
    return 0 if pid is not None else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Watch USB/ADB state and manage the native Linux PdaLink internet path")
    sub = parser.add_subparsers(dest="command")

    tunnel_parser = sub.add_parser("wifi-tunnel", help="manage the registered Wi-Fi Direct system tunnel")
    tunnel_parser.add_argument("action", choices=("start", "stop", "status"))
    tunnel_parser.add_argument("system_args", nargs=argparse.REMAINDER)

    run_parser = sub.add_parser("run", help="run the watcher loop")
    add_common_args(run_parser)
    run_parser.add_argument("--max-loops", type=int)

    once_parser = sub.add_parser("once", help="reconcile once and exit")
    add_common_args(once_parser)

    status_parser = sub.add_parser("status", help="print watcher, ADB, forward, proxy, and service status")
    add_common_args(status_parser)

    return parser


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv:
        argv = ["run"]
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.command == "wifi-tunnel":
        try:
            return direct_tunnel_command(args)
        except (OSError, pdalink_lite.WifiDirectError) as exc:
            print(f"Wi-Fi Direct tunnel: {exc}", file=sys.stderr)
            return 1
    watcher = PdaLinkWatcher(config_from_args(args))
    if args.command == "run" and args.transport == "wifi-direct" and args.system_service:
        # Publish a fresh generation before reconciling a possibly stale state.
        watcher.save_state("starting", force=True)
    if args.command == "status":
        return watcher.status()
    if args.command == "once":
        return watcher.reconcile()
    return watcher.run_loop(args.max_loops)


if __name__ == "__main__":
    raise SystemExit(main())
