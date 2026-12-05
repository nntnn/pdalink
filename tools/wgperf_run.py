#!/usr/bin/env python3
"""Run an isolated gs43vr WireGuard benchmark with an ADB-only peer lease."""

import argparse
import base64
import datetime
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import select
import shlex
import signal
import subprocess
import sys
import time
import uuid


PACKAGE = "dev.pdalink.prototype"
RECEIVER = PACKAGE + "/.WireGuardPerfReceiver"
ACTIONS = {
    "download": ("wireguard", "download"),
    "parallel": ("wireguard", "parallel"),
    "upload": ("wireguard", "upload"),
    "pac": ("pac", "download"),
    "pac-upload": ("pac", "upload"),
}
DEFAULT_WORKLOADS = ("download", "parallel", "upload", "pac")


class BenchmarkError(Exception):
    pass


class Pause(BenchmarkError):
    pass


def emit(**entry):
    now = datetime.datetime.now().astimezone().isoformat(timespec="milliseconds")
    print(json.dumps({"time": now, **entry}, sort_keys=True), flush=True)


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


class Phone:
    def __init__(self, serial, pause_file):
        self.adb = ["adb", "-s", serial]
        self.pause_file = pause_file

    def check_pause(self):
        if self.pause_file.exists():
            raise Pause("PAUSE is present")

    def run(self, *args, payload=None, seconds=20):
        self.check_pause()
        with subprocess.Popen(
            [*self.adb, *args],
            stdin=subprocess.PIPE if payload is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        ) as child:
            expires = time.monotonic() + seconds
            try:
                while True:
                    self.check_pause()
                    if time.monotonic() >= expires:
                        raise BenchmarkError("ADB action timed out")
                    try:
                        result, _ = child.communicate(input=payload, timeout=0.1)
                        break
                    except subprocess.TimeoutExpired:
                        payload = None
            finally:
                stop(child)
            if child.returncode:
                raise BenchmarkError("ADB action failed")
            return result

    def control(self, request):
        file_id = uuid.uuid4().hex
        base = "cache/wgperf-" + file_id
        paths = [base + ".in", base + ".out"]
        try:
            write = "umask 077; cat > " + paths[0]
            self.run(
                "shell", "-T", "run-as", PACKAGE, "sh", "-c", shlex.quote(write),
                payload=json.dumps(request).encode("ascii"),
            )
            result = self.run(
                "shell", "am", "broadcast", "-n", RECEIVER, "-a", PACKAGE + ".WG_PERF",
                "--es", "request", file_id,
            )
            if b"Broadcast completed: result=-1" not in result:
                raise BenchmarkError("test-peer request rejected")
            if request["op"] != "remove":
                payload = self.run("exec-out", "run-as", PACKAGE, "cat", paths[1])
                try:
                    return json.loads(payload)
                except (UnicodeDecodeError, ValueError):
                    raise BenchmarkError("invalid test-peer response") from None
            return None
        finally:
            if not self.pause_file.exists():
                self.run("shell", "run-as", PACKAGE, "rm", "-f", *paths)

    def counters(self):
        command = (
            "dumpsys battery | awk '$1 == \"temperature:\" {print \"battery_deci_c\", $2}'; "
            "awk '$1 == \"Udp:\" {print}' /proc/net/snmp 2>/dev/null; "
            "dumpsys connectivity | awk '/Active default network:/{n=$NF} "
            "n != \"\" && /NetworkAgentInfo/ && index($0, \"network{\" n \"}\") "
            "{if (match($0,/Transports: [A-Z_]+/)) print substr($0,RSTART,RLENGTH)}'; "
            "awk '$2 ~ /:CA6C$/ {print \"wg_rx_queue_and_drops\", $5, $NF}' "
            "/proc/net/udp /proc/net/udp6 2>/dev/null; true"
        )
        return self.run("shell", command).decode("ascii", errors="replace").strip().splitlines()

    def top(self, log):
        self.check_pause()
        command = (
            "pid=$(pidof -s " + PACKAGE + "); test -n \"$pid\" && "
            "top -b -d 1 -n 200 -p \"$pid\" | "
            "awk '/dev.pdalink.prototype|PID / {print; fflush()}'"
        )
        return subprocess.Popen(
            [*self.adb, "shell", command], stdin=subprocess.DEVNULL, stdout=log,
            stderr=subprocess.DEVNULL,
        )


class Client:
    def __init__(self, command, check_pause):
        self.child = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            bufsize=0,
        )
        self.check_pause = check_pause
        self.buffer = bytearray()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.child.stdin.close()
        try:
            self.child.wait(timeout=4)
        except subprocess.TimeoutExpired:
            stop(self.child)
        self.child.stdout.close()

    def read(self, seconds=125):
        expires = time.monotonic() + seconds
        while time.monotonic() < expires:
            self.check_pause()
            line, separator, remainder = self.buffer.partition(b"\n")
            if separator:
                self.buffer[:] = remainder
                try:
                    return json.loads(line)
                except (UnicodeDecodeError, ValueError):
                    raise BenchmarkError("invalid benchmark response") from None
            if select.select([self.child.stdout], [], [], 0.1)[0]:
                data = os.read(self.child.stdout.fileno(), 16384)
                if not data:
                    raise BenchmarkError("benchmark client disconnected")
                self.buffer.extend(data)
                if len(self.buffer) > 65536:
                    raise BenchmarkError("oversized benchmark response")
        raise BenchmarkError("benchmark client timed out")

    def send(self, **command):
        self.check_pause()
        try:
            self.child.stdin.write(json.dumps(command).encode("ascii") + b"\n")
        except BrokenPipeError:
            raise BenchmarkError("benchmark client disconnected") from None

    def expect(self, message_type, seconds=125):
        message = self.read(seconds)
        if message.get("type") != message_type:
            raise BenchmarkError("benchmark client rejected " + message_type)
        return message


def public_key(value):
    try:
        decoded = base64.b64decode(value, validate=True)
        if len(decoded) == 32 and base64.b64encode(decoded).decode("ascii") == value:
            return decoded
    except (TypeError, ValueError):
        pass
    raise BenchmarkError("invalid WireGuard public key")


def capture_run(phone, client, args, path, workload, number, lease):
    def sample(stage):
        if args.observe_dir:
            counters = phone.counters()
            native = phone.control({"op": "stats", "lease": lease}) if args.native_stats else None
            emit(event="counters", path=path, workload=workload, run=number, stage=stage,
                 android=counters, native=native)
    sample("start")
    emit(event="start", path=path, workload=workload, run=number)
    stream = None
    top = None
    try:
        if args.observe_dir:
            stream = (args.observe_dir / f"top-{path}-{workload}-{number}.txt").open("wb")
            top = phone.top(stream)
        options = {}
        if workload == "upload" and args.upload_origin_ipv4:
            options["origin_ipv4"] = str(args.upload_origin_ipv4)
        client.send(action="benchmark", path=path, workload=workload,
                    url=args.upload_url if workload == "upload" else args.download_url,
                    bytes=args.bytes, **options)
        client.expect("benchmark_start", 10)
        result = client.expect("benchmark_result", 155)
        emit(event="result", path=path, workload=workload, run=number, result=result)
    finally:
        if top:
            stop(top)
        if stream:
            stream.close()
    sample("end")
    return result.get("success") is True or result.get("success") == (
        4 if workload == "parallel" else 1
    )


def run(args, phone):
    success = True
    use_tunnel = any(name != "pac" and name != "pac-upload" for name in args.workload)
    lease = uuid.uuid4().hex
    phone.check_pause()
    with Client(args.client, phone.check_pause) as client:
        attempted_registration = False
        try:
            key = client.expect("public_key", 15)["public_key"]
            public_key(key)
            if use_tunnel:
                attempted_registration = True
                config = phone.control({"op": "add", "lease": lease, "public_key": key,
                                        "ttl_seconds": args.ttl_seconds})
                fingerprint = hashlib.sha256(public_key(config["server_public_key"])).hexdigest()
                client.send(action="configure", **config)
                if client.expect("ready", 15)["server_fingerprint"] != fingerprint:
                    raise BenchmarkError("server fingerprint mismatch")
                emit(event="peer_registered", server_fingerprint=fingerprint)

            for number in range(1, args.runs + 1):
                for name in args.workload:
                    path, workload = ACTIONS[name]
                    success = capture_run(phone, client, args, path, workload, number, lease) and success
            if use_tunnel:
                client.send(action="status")
                emit(event="client_status", status=client.expect("status", 5))
        finally:
            if attempted_registration and not phone.pause_file.exists():
                phone.control({"op": "remove", "lease": lease})
                emit(event="peer_removed")
    return 0 if success else 1


def interrupted(_number, _frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serial", required=True)
    parser.add_argument("--pause-file", type=Path, required=True)
    parser.add_argument("--download-url", required=True)
    parser.add_argument("--upload-url")
    parser.add_argument("--upload-origin-ipv4", type=ipaddress.IPv4Address)
    parser.add_argument("--bytes", type=int, default=25_000_000)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--ttl-seconds", type=int, default=1800)
    parser.add_argument("--observe-dir", type=Path)
    parser.add_argument("--native-stats", action="store_true")
    parser.add_argument("--workload", nargs="+", choices=ACTIONS, default=DEFAULT_WORKLOADS)
    parser.add_argument("client", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.client[:1] == ["--"]:
        args.client.pop(0)
    if not args.client:
        args.client = ["pdalink-wg-bench"]
    if not 1 <= args.ttl_seconds <= 7200 or args.runs < 1 or args.bytes < 1:
        parser.error("invalid run count, transfer length, or peer TTL")
    if {"upload", "pac-upload"} & set(args.workload) and not args.upload_url:
        parser.error("--upload-url is needed for an upload workload")
    if args.observe_dir:
        args.observe_dir.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, interrupted)
    try:
        return run(args, Phone(args.serial, args.pause_file))
    except Pause:
        emit(event="pause", detail="PAUSE is present")
        return 75
    except BenchmarkError as error:
        emit(event="error", detail=str(error))
        return 1
    except (KeyboardInterrupt, OSError, KeyError, TypeError):
        emit(event="error", detail="benchmark interrupted or invalid response")
        return 1


if __name__ == "__main__":
    sys.exit(main())
