#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CRATE="$ROOT/android/wireguard"
OUT_DIR="${1:?provide the output directory for ABI-specific libraries}"
SDK_DIR="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$ROOT/.tools/android-sdk}}"
NDK_DIR="${ANDROID_NDK_HOME:-$SDK_DIR/ndk/28.2.13676358}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$CRATE/target}"

case "$(uname -s)" in
  Linux) host=linux-x86_64 ;;
  Darwin) host=darwin-x86_64 ;;
  MINGW*|MSYS*|CYGWIN*) host=windows-x86_64 ;;
  *) echo "No Android NDK distribution for this build host." >&2; exit 1 ;;
esac
toolchain="$NDK_DIR/toolchains/llvm/prebuilt/$host/bin"
suffix=""
ar="$toolchain/llvm-ar"
if [[ "$host" == windows-* ]]; then
  suffix=".cmd"
  ar="$ar.exe"
fi

if [[ ! -d "$toolchain" ]]; then
  echo "Android NDK 28.2.13676358 is required. Set ANDROID_NDK_HOME or run tools/bootstrap_android_tools.sh." >&2
  exit 127
fi
if ! command -v cargo >/dev/null; then
  echo "Rust 1.91+ and its Android targets are required to build the WireGuard server." >&2
  exit 127
fi

perf_flags=()
if [[ ${PDALINK_WG_PERF:-0} == 1 ]]; then
  perf_flags=(--features test-peer)
fi

read -r -a abis <<< "${PDALINK_WIREGUARD_ABIS:-arm64-v8a armeabi-v7a x86_64 x86}"
for abi in "${abis[@]}"; do
  case "$abi" in
    arm64-v8a) target=aarch64-linux-android; clang=aarch64-linux-android ;;
    armeabi-v7a) target=armv7-linux-androideabi; clang=armv7a-linux-androideabi ;;
    x86_64) target=x86_64-linux-android; clang=x86_64-linux-android ;;
    x86) target=i686-linux-android; clang=i686-linux-android ;;
    *) echo "Unsupported Android ABI $abi" >&2; exit 1 ;;
  esac
  target_env="${target//-/_}"
  linker="$toolchain/${clang}23-clang$suffix"
  env "CC_$target_env=$linker" "AR_$target_env=$ar" \
    "CARGO_TARGET_${target_env^^}_LINKER=$linker" \
    cargo build --release --locked --manifest-path "$CRATE/Cargo.toml" --target "$target" "${perf_flags[@]}"
  mkdir -p "$OUT_DIR/$abi"
  cp "$CARGO_TARGET_DIR/$target/release/libpdalink_wireguard.so" "$OUT_DIR/$abi/"
done
