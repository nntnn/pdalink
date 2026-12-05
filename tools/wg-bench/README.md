# WireGuard performance client

The helper runs the reference wireguard-go client with a gVisor network stack. It uses the
existing Rust pilot's Wi-Fi Direct link. It leaves the host's routes, DNS and network
namespaces alone. The client generates its private key in process memory.

Build on a Linux host with Go, then make the binary and launcher available on gs43vr.
The launcher requires an on-link route to the PdaLink group owner.

```sh
tools/wg-bench/build.sh /path/to/pdalink-wg-bench
```

Use the temporary performance APK built with `PDALINK_WG_PERF=1` for the manual Android
build or `-PpdalinkWireGuardPerf=true` for Gradle `assembleDebug`. Install the APK with
the same signing certificate as the existing PdaLink APK. Keep the Direct group running
and the authorized ADB device visible to the Python controller.

```sh
tools/wgperf_run.py --serial ADB_SERIAL --pause-file /path/to/PAUSE \
  --download-url https://download.example/25mb-or-larger \
  --upload-url https://upload.example/post --observe-dir /path/to/logs -- \
  ssh -T gs43vr /path/to/launch.sh /path/to/pdalink-wg-bench
```

Use a download origin that supports byte ranges and an upload endpoint accepting the full
requested POST. Run the launcher directly in place of SSH when the controller also runs on
gs43vr. The controller registers a lease with Android through ADB and releases it on exit.
If the controller loses ADB or encounters PAUSE, it closes the client and the server expires
the lease. The client also exits after three minutes without a controller command so a
half-open SSH connection cannot keep an idle client running. The standard APK is available with the performance build options omitted.
