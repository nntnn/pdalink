# PdaLink phone-to-host updates

The APK advertises its signed Linux x86-64 bundle after host approval. An AOA host with update support starts a download after its existing PAC and verified HTTPS CONNECT probes reach `proxy-ready`. A host at the same or a higher SemVer precedence keeps running its current version. The first APK for this workflow is 0.1.0(3) and carries host 0.1.1.

## Build an offline release on B450M

Work from the source commit that will appear in the signed manifest. Bump `desktop/pdalink-linux/Cargo.toml` and its lockfile for each new host version. Increase the APK versionCode for each APK release and supply that code to the script. The first release uses the mux v2 Android SDK, NDK and WireGuard JNI inputs.

```bash
export ANDROID_NDK_HOME=/media/nntnn/HDD4/NTN/root-data/home/nntnn/.local/share/pdalink-wireguard/toolchains/android-ndk-r28c
export PDALINK_NATIVE_JNI_DIR=/media/nntnn/HDD4/NTN/root-data/home/nntnn/.local/share/pdalink-syshotspot/source/android/app/build/generated/wireguardJni
tools/release.sh 3 /media/nntnn/HDD4/NTN/pdalink-autoupdate-build/review-3
```

Use `PDALINK_NATIVE_JNI_DIR` when the four prebuilt libraries correspond to the tagged WireGuard sources. With the variable unset, Gradle builds those libraries using the local NDK, cached Rust targets and offline dependencies. `PDALINK_ANDROID_TOOLS`, `PDALINK_SIGNING_VAULT` and `PDALINK_RELEASE_WORK` override the B450M defaults. The script takes the manifest timestamp from the source commit unless `SOURCE_DATE_EPOCH` is set. Reproduce a release with the same source commit, toolchain, JNI inputs and signing keys.

The release script prints the package version, signing certificate SHA-256 and artifact hashes. The generated directory holds `pdalink-aoa`, `PdaLink-AOA.apk`, `90-phone-host-autoupdate.conf` and `SHA256SUMS`. It uses the selected encrypted entries under `registered/services` through `sops exec-file`. The signing process uses a private temporary directory on tmpfs.

## One-time pilot bootstrap after deployment approval

1. Verify `sha256sum -c SHA256SUMS` and the APK's `apksigner verify --print-certs` fingerprint against the current APK. Preserve the existing APK, pilot executable and service drop-ins as separate backups. Use a maintenance window because active CONNECT streams may close.
2. Install the signed APK over the existing package and confirm that the approved USB connection returns to `proxy-ready`. The advertised version can be seen on the phone and in host status on an update-aware client.
3. Put the candidate into `~/.local/opt/pdalink-rust/pdalink-aoa` by staging beside it and renaming over it. Install a separate copy of the same candidate as `~/.local/opt/pdalink-rust/pdalink-aoa-guard`. The guard must keep its own stable executable path across automatic updates.
4. Put `90-phone-host-autoupdate.conf` under `~/.config/systemd/user/pdalink-rust-pilot.service.d/`. Run `systemctl --user daemon-reload` and restart `pdalink-rust-pilot.service`. Verify the unit, `pdalink-aoa status --json` and a verified CONNECT. Check the system tunnel after the user pilot is ready.

The pilot reads the boolean `"auto_update"` in `$PDALINK_CONFIG_HOME/pdalink/config.json`, which is `~/.config/pdalink-rust/pdalink/config.json` for the existing pilot. An absent field defaults to `true`. A later release follows the same build command with a higher APK versionCode and a higher compiled-in host version. Installing that APK is sufficient for enabled pilots. A system tunnel can surface an available offer in status and logs. Only the explicitly configured unprivileged AOA daemon can promote the executable.

## Health and rollback

A valid candidate is staged on the pilot filesystem. The previous executable remains as `pdalink-aoa.prev`. The `.update.json` journal tracks the pending file identity, boot deadline, startup attempts, confirmed version, backoff and blocked versions. `ExecStartPre` counts startup attempts before invoking the candidate. Once the D-Bus name has been acquired, `ExecStartPost` can independently expire the health gate. A successful AOA PAC and HTTPS CONNECT probe within 120 seconds confirms the candidate. After two unsuccessful starts or an expired gate, the guard restores `.prev`, records the blocked version and systemd starts the restored executable. Verification and transfer failures produce a one-hour backoff.

To roll back manually, stop the user pilot after approval, retain the update journal for diagnosis, stage a copy of the known-good binary beside the active executable and rename it over the active path. If restoring to a version before this bootstrap, restore the previous drop-ins and remove the auto-update drop-in before reloading systemd. An operator handling a pending transaction should retain and then move its `.update.json` out of the active directory before manual replacement. Restart the user pilot and verify the proxy and system tunnel. The old APK can then be restored with the existing signing certificate and the applicable Android downgrade procedure.

## Control transport

The host hello opts in with `host_bundle_protocol: 1`. The phone's optional `host_bundle` object advertises `version`, `sha256` and `size`. Bundle pulls use mux stream zero and carry the hello and request IDs. Each pull asks for a manifest, signature or executable chunk at an offset and receives one block of up to 8 KiB or an end status. Pulls have one outstanding response and their own transport lane. Offsets support bounded reads of a single session. A dropped session discards the staged bytes and later retries begin with the signed manifest.
