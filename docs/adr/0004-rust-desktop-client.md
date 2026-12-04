# ADR-0004 — Rust desktop clients

## Status

Accepted for Phase A on 2026-12-05. The existing ADR-0004 on the Windows
prototype continues to govern that prototype.

## Context

PdaLink's desktop clients consume the connection payload and HTTP CONNECT/PAC
contract already used by Android and iOS. Those clients use tun2proxy 0.8.2.
The Linux implementation spans Python, shell, NetworkManager and systemd.
The Windows prototype spans Python, PowerShell and Wintun. We need a Linux
CLI and a Windows tray application that can be shipped as native executables
without installing a language runtime. The desktop clients need independent
link, proxy, HTTPS and upstream status so a healthy local link does not mask
an unavailable upstream.

## Options

| Option | Benefits | Costs for PdaLink |
| --- | --- | --- |
| Rust | Shares tun2proxy in process with mobile. zbus provides D-Bus bindings, windows-rs provides WLAN and WinINET bindings, and tray-icon and muda cover the Windows UI. Explicit ownership fits cancellable sessions, cleanup, and erasure of owned secret buffers. | Builds require a cross-linker for Windows and OS libraries still have platform-specific requirements. Windows and Linux behavior both need native validation. |
| Go | Straightforward native builds and concurrency, with existing D-Bus packages. | Sharing tun2proxy requires a C ABI, cgo and matching target toolchains, or a second tunnel process. The Windows integration still needs platform-specific work. |
| C#/.NET | Strong Windows integration and mature Windows UI tooling. Self-contained and Native AOT deployment are available. | Native tunnel calls still need interop. Linux services and Windows UI need distinct deployment and integration work, and AOT constraints depend on the libraries used. |
| Python | Preserves current behavior with the lowest initial migration cost. | Packaged executables still embed Python and ship native dependencies. Reusing the mobile tunnel engine still needs interop or a helper. The current Linux diagnostic packet engine has the limitations described in ADR-0003. |

## Decision

Use Rust with a shared core and tunnel crate, a Linux CLI and user-session
D-Bus daemon, and a Windows tray application with platform adapters. Pin the
mobile engine's tun2proxy 0.8.2 version and use virtual DNS. Stage the Linux
and Windows binaries alongside the Python tools. Switch the installed client
only after live parity testing and explicit user approval.

Phase A validates the connection contract and core state transitions with
fixtures and a loopback CONNECT proxy. It builds both targets on Linux. The
Windows full-tunnel action stays a stub until the native Wintun integration
can be tested. The single-executable distribution goal excludes language
runtime installs. Linux still uses its system ABI and services, and Windows
Wintun mode will require the signed Wintun driver described in the existing
Windows ADR.

## References

- [Long-lived TCP data path options](0003-long-lived-tcp-data-path-options.md)
- [Windows Wi-Fi Direct tunnel prototype](0004-windows-wifi-direct-tunnel.md)
- [Mobile tunnel pin and build](../../tools/build_ios.sh)
- [tun2proxy 0.8.2 source](https://github.com/tun2proxy/tun2proxy/tree/eed123fbbec06295bf83f9be36d5a0f64ed9a8cb)
