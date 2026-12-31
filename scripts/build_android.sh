#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK_DIR="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Android/Sdk}}"
ANDROID_API="${ANDROID_API:-26}"
BUILD_MODE="debug"
LIBS_ONLY=0
LOCKED=0
OFFLINE=0
ABIS="arm64-v8a,x86_64"

for arg in "$@"; do
  case "$arg" in
    --release) BUILD_MODE="release" ;;
    --libs-only) LIBS_ONLY=1 ;;
    --locked) LOCKED=1 ;;
    --offline) OFFLINE=1 ;;
    --abis=*) ABIS="${arg#*=}" ;;
    *) echo "Unknown argument: $arg" >&2; exit 2 ;;
  esac
done

if [[ ! -d "$SDK_DIR/ndk" ]]; then
  echo "Android NDK not found under $SDK_DIR/ndk. Set ANDROID_SDK_ROOT." >&2
  exit 1
fi

NDK_DIR="${ANDROID_NDK_HOME:-$(ls -d "$SDK_DIR"/ndk/* | sort -V | tail -n 1)}"
HOST_TAG="linux-x86_64"
case "$(uname -s)" in
  Darwin) HOST_TAG="darwin-x86_64" ;;
esac
TOOLCHAIN="$NDK_DIR/toolchains/llvm/prebuilt/$HOST_TAG/bin"

if [[ ! -d "$TOOLCHAIN" ]]; then
  echo "NDK LLVM toolchain not found at $TOOLCHAIN" >&2
  exit 1
fi

echo "==> Using NDK: $NDK_DIR (API $ANDROID_API)"

build_abi() {
  local abi="$1"
  local target=""
  local clang_prefix=""
  local env_upper=""
  local env_lower=""

  case "$abi" in
    arm64-v8a)
      target="aarch64-linux-android"
      clang_prefix="aarch64-linux-android${ANDROID_API}"
      env_upper="AARCH64_LINUX_ANDROID"
      env_lower="aarch64_linux_android"
      ;;
    x86_64)
      target="x86_64-linux-android"
      clang_prefix="x86_64-linux-android${ANDROID_API}"
      env_upper="X86_64_LINUX_ANDROID"
      env_lower="x86_64_linux_android"
      ;;
    *)
      echo "Unsupported ABI: $abi" >&2
      exit 1
      ;;
  esac

  local cc="$TOOLCHAIN/${clang_prefix}-clang"
  local cxx="$TOOLCHAIN/${clang_prefix}-clang++"
  local ar="$TOOLCHAIN/llvm-ar"
  local ranlib="$TOOLCHAIN/llvm-ranlib"

  echo "==> Building libsfs_android.so for $abi ($target)..."
  (
    cd "$ROOT_DIR"
    export "CARGO_TARGET_${env_upper}_LINKER=$cc"
    export "CC_${env_lower}=$cc"
    export "CXX_${env_lower}=$cxx"
    export "AR_${env_lower}=$ar"
    export "RANLIB_${env_lower}=$ranlib"
    # Ensure 16 KB page alignment on Android 15+ devices
    export "CARGO_TARGET_${env_upper}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384"
    local cargo_args=(build --release -p sfs-android-jni --target "$target")
    if [[ "$LOCKED" -eq 1 ]]; then
      cargo_args+=(--locked)
    fi
    cargo "${cargo_args[@]}"
  )

  local dst_dir="$ROOT_DIR/android/app/src/main/jniLibs/$abi"
  mkdir -p "$dst_dir"
  cp "$ROOT_DIR/target/$target/release/libsfs_android.so" "$dst_dir/libsfs_android.so"
  ls -lh "$dst_dir/libsfs_android.so"
}

IFS=',' read -ra ABI_LIST <<< "$ABIS"
for abi in "${ABI_LIST[@]}"; do
  build_abi "$abi"
done

if [[ "$LIBS_ONLY" -eq 1 ]]; then
  echo "==> Native Android libraries built successfully."
  exit 0
fi

GRADLE_BIN=""
if [[ -x "$ROOT_DIR/android/gradlew" ]]; then
  GRADLE_BIN="$ROOT_DIR/android/gradlew"
elif command -v gradle >/dev/null 2>&1; then
  GRADLE_BIN="$(command -v gradle)"
else
  CACHED_GRADLE="$(find "$HOME/.gradle/wrapper/dists" -maxdepth 6 -type f -name gradle -executable 2>/dev/null | sort -V | tail -n 1 || true)"
  if [[ -n "$CACHED_GRADLE" ]]; then
    GRADLE_BIN="$CACHED_GRADLE"
  fi
fi

if [[ -z "$GRADLE_BIN" ]]; then
  echo "Gradle not found. Install Gradle or add android/gradlew." >&2
  exit 1
fi

echo "==> Building Android APK ($BUILD_MODE) with $GRADLE_BIN..."
export ANDROID_HOME="$SDK_DIR"
export ANDROID_SDK_ROOT="$SDK_DIR"
cd "$ROOT_DIR/android"
local_gradle_args=()
if [[ "$OFFLINE" -eq 1 ]]; then
  local_gradle_args+=(--offline)
fi
if [[ "$BUILD_MODE" == "release" ]]; then
  "$GRADLE_BIN" assembleRelease "${local_gradle_args[@]}"
  echo "==> APK: $ROOT_DIR/android/app/build/outputs/apk/release/app-release.apk"
else
  "$GRADLE_BIN" assembleDebug "${local_gradle_args[@]}"
  echo "==> APK: $ROOT_DIR/android/app/build/outputs/apk/debug/app-debug.apk"
fi
