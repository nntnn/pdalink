#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ! $1 =~ ^[1-9][0-9]{0,9}$ ]] || (( $1 < 3 || $1 > 2100000000 )); then
    echo 'Usage: tools/release.sh <APK versionCode >= 3> <new output directory>' >&2
    exit 2
fi
apk_code=$1
output=$(realpath -m -- "$2")
repo=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)
if [[ -n $(git -C "$repo" status --porcelain --untracked-files=no) || -e $output ]]; then
    echo 'Release requires a clean tracked tree and a new output directory.' >&2
    exit 2
fi

toolchain=${PDALINK_ANDROID_TOOLS:-/media/nntnn/HDD4/codex-embedded-termux-lab/build-tools-20261101}
vault=${PDALINK_SIGNING_VAULT:-$HOME/.local/share/local-secrets}
build_root=${PDALINK_RELEASE_WORK:-/media/nntnn/HDD4/NTN/pdalink-autoupdate-build}
export JAVA_HOME="$toolchain/jdk17"
export ANDROID_HOME="$toolchain/sdk"
export GRADLE_USER_HOME="$toolchain/gradle-home"
export PATH="$JAVA_HOME/bin:$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$build_root/target}"
export CARGO_NET_OFFLINE=true
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$repo" show -s --format=%ct HEAD)}"
export LC_ALL=C TZ=UTC
build_tools="$ANDROID_HOME/build-tools/35.0.0"
host_key="$vault/registered/services/pdalink-host-bundle-ed25519.sops.json"
apk_key="$vault/registered/services/pdalink-apk-debug-keystore.sops.json"
public_key="$repo/desktop/pdalink-linux/keys/host-bundle.pub"
expected_cert=22bc52ebe12916c5abd75af4dec6cf70bfc984b051a95c4010fe7f8b7cc58b5d
for file in "$host_key" "$apk_key" "$public_key"; do test -r "$file"; done
test "$(uname -m)" = x86_64
test "$(findmnt -n -o FSTYPE -T /dev/shm)" = tmpfs

mkdir -p -- "$build_root" "$(dirname -- "$output")"
build=$(mktemp -d "$build_root/release.XXXXXXXX")
candidate=$(mktemp -d "$(dirname -- "$output")/.pdalink-release.XXXXXXXX")
sign_tmp=$(mktemp -d /dev/shm/pdalink-release-sign.XXXXXXXX)
cleanup() {
    python3 - "$sign_tmp" "$build" "$candidate" <<'PY'
import pathlib
import shutil
import sys

for directory in map(pathlib.Path, sys.argv[1:]):
    if directory.is_dir():
        shutil.rmtree(directory)
PY
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

cargo build --manifest-path "$repo/desktop/Cargo.toml" --offline --locked \
    --target x86_64-unknown-linux-gnu --release -p pdalink-linux
install -m 755 "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/pdalink" "$candidate/pdalink-aoa"
install -m 644 "$repo/desktop/pdalink-linux/systemd/90-phone-host-autoupdate.conf" "$candidate/"
read -r program host_version < <("$candidate/pdalink-aoa" --version)
test "$program" = pdalink
test -n "$host_version"

export BUNDLE_DIR="$build/assets/host-bundle/linux-x86_64"
mkdir -p -- "$BUNDLE_DIR"
install -m 644 "$candidate/pdalink-aoa" "$BUNDLE_DIR/pdalink-aoa"
commit=$(git -C "$repo" rev-parse HEAD)
python3 - "$BUNDLE_DIR" "$host_version" "$commit" <<'PY'
import datetime
import hashlib
import json
import os
import pathlib
import sys

directory, host_version, commit = sys.argv[1:]
directory = pathlib.Path(directory)
binary = directory / "pdalink-aoa"
with binary.open("rb") as stream:
    digest = hashlib.file_digest(stream, "sha256").hexdigest()
timestamp = datetime.datetime.fromtimestamp(int(os.environ["SOURCE_DATE_EPOCH"]), datetime.timezone.utc)
manifest = {
    "bundle_version": host_version,
    "git_commit": commit,
    "target": "linux-x86_64",
    "sha256": digest,
    "size": binary.stat().st_size,
    "min_updater_version": "0.1.0",
    "created_at": timestamp.isoformat(timespec="seconds").replace("+00:00", "Z"),
}
(directory / "manifest.json").write_bytes((json.dumps(manifest, separators=(",", ":")) + "\n").encode())
PY
TMPDIR="$sign_tmp" sops exec-file --no-fifo --input-type json --output-type binary "$host_key" \
    'openssl pkeyutl -sign -rawin -inkey "{}" -in "$BUNDLE_DIR/manifest.json" -out "$BUNDLE_DIR/manifest.json.sig"'
openssl pkeyutl -verify -rawin -pubin -inkey "$public_key" \
    -in "$BUNDLE_DIR/manifest.json" -sigfile "$BUNDLE_DIR/manifest.json.sig"

git -C "$repo" archive HEAD android tools/build_android_wireguard.sh | tar -x -C "$build"
printf 'sdk.dir=%s\n' "$ANDROID_HOME" > "$build/android/local.properties"
if [[ -n ${ANDROID_NDK_HOME:-} ]]; then
    printf 'ndk.dir=%s\n' "$ANDROID_NDK_HOME" >> "$build/android/local.properties"
fi
jni_task=()
if [[ -n ${PDALINK_NATIVE_JNI_DIR:-} ]]; then
    for abi in arm64-v8a armeabi-v7a x86_64 x86; do
        lib="$abi/libpdalink_wireguard.so"
        install -D -m 644 "$PDALINK_NATIVE_JNI_DIR/$lib" "$build/android/app/build/generated/wireguardJni/$lib"
        (cd "$PDALINK_NATIVE_JNI_DIR" && sha256sum -- "$lib")
    done
    jni_task=(-x :app:buildWireGuard)
fi
"$toolchain/gradle-8.11.1/bin/gradle" --offline --no-daemon -p "$build/android" \
    -PpdalinkUnsignedDebug=true -PpdalinkVersionCode="$apk_code" -PpdalinkHostBundleAssets="$build/assets" \
    :app:assembleDebug :app:testDebugUnitTest "${jni_task[@]}"
python3 - "$build/android/app/build/test-results/testDebugUnitTest" <<'PY'
import pathlib
import sys
import xml.etree.ElementTree as ET

reports = [ET.parse(path).getroot() for path in pathlib.Path(sys.argv[1]).glob("TEST-*.xml")]
if not reports:
    raise SystemExit("Android unit test reports are missing")
totals = {name: sum(int(report.get(name, 0)) for report in reports)
          for name in ("tests", "failures", "errors", "skipped")}
print("Android unit tests " + " ".join(f"{name}={value}" for name, value in totals.items()))
PY

"$build_tools/zipalign" -f -P 16 4 \
    "$build/android/app/build/outputs/apk/debug/app-debug-unsigned.apk" "$build/aligned.apk"
export APK_SIGNER="$build_tools/apksigner" APK_ALIGNED="$build/aligned.apk" APK_OUTPUT="$candidate/PdaLink-AOA.apk"
export PDALINK_ANDROID_STORE_PASSWORD=${PDALINK_ANDROID_STORE_PASSWORD:-android}
TMPDIR="$sign_tmp" sops exec-file --no-fifo --input-type json --output-type binary "$apk_key" \
    '"$APK_SIGNER" sign --ks "{}" --ks-key-alias androiddebugkey --ks-pass env:PDALINK_ANDROID_STORE_PASSWORD --key-pass env:PDALINK_ANDROID_STORE_PASSWORD --v4-signing-enabled false --out "$APK_OUTPUT" "$APK_ALIGNED"'
cert=$("$APK_SIGNER" verify --print-certs "$APK_OUTPUT" | awk '/^Signer #[0-9]+ certificate SHA-256 digest:/ {print $NF}')
if [[ $cert != "$expected_cert" ]]; then
    echo 'APK certificate does not match the installed PdaLink signing certificate.' >&2
    exit 1
fi
"$build_tools/zipalign" -c -P 16 4 "$APK_OUTPUT"
"$build_tools/aapt" dump badging "$APK_OUTPUT" | awk -v code="$apk_code" '
    /^package:/ { print; valid = $2 == "name=\047dev.pdalink.prototype\047" && $3 == "versionCode=\047" code "\047" && $4 == "versionName=\0470.1.0\047" }
    END { exit !valid }
'
python3 - "$APK_OUTPUT" "$BUNDLE_DIR" <<'PY'
import hashlib
import json
import pathlib
import sys
import zipfile

apk, bundle = sys.argv[1:]
with zipfile.ZipFile(apk) as archive:
    base = "assets/host-bundle/linux-x86_64/"
    for name in ("manifest.json", "manifest.json.sig"):
        if archive.read(base + name) != (pathlib.Path(bundle) / name).read_bytes():
            raise SystemExit(f"APK bundle {name} differs from signed input")
    manifest = json.loads(archive.read(base + "manifest.json"))
    binary = archive.getinfo(base + "pdalink-aoa")
    if binary.compress_type != zipfile.ZIP_STORED or binary.file_size != manifest["size"]:
        raise SystemExit("APK bundle must be stored uncompressed with the signed size")
    with archive.open(binary) as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != manifest["sha256"]:
            raise SystemExit("APK bundle SHA-256 does not match signed manifest")
PY

(cd "$candidate" && sha256sum pdalink-aoa PdaLink-AOA.apk 90-phone-host-autoupdate.conf > SHA256SUMS)
chmod 755 -- "$candidate"
mv -Tn -- "$candidate" "$output"
test ! -e "$candidate"
printf 'APK certificate SHA-256 %s\n' "$cert"
cat "$output/SHA256SUMS"
printf 'Release output %s\n' "$output"
