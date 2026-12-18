#!/usr/bin/env bash
# Build and validate a portable Linux AppImage for the host architecture (x86_64 / aarch64).
set -euo pipefail
cd "$(dirname "$0")/.."

skip_build=false
target=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --skip-build) skip_build=true; shift ;;
        --target) target="${2:?Missing value for --target}"; shift 2 ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

host_arch="$(uname -m)"
if [[ -n "$target" ]]; then
    case "$target" in
        x86_64-unknown-linux-gnu) arch="x86_64" ;;
        aarch64-unknown-linux-gnu) arch="aarch64" ;;
        *) echo "Unsupported Linux target for AppImage: $target" >&2; exit 1 ;;
    esac
    binary="target/$target/release/shadowfilesync"
    if [[ "$skip_build" != true || ! -x "$binary" ]]; then
        OPENSSL_STATIC=1 cargo build --locked --release --target "$target"
    fi
else
    arch="$host_arch"
    case "$arch" in
        x86_64|aarch64) ;;
        *)
            echo "Unsupported Linux architecture for AppImage: $arch" >&2
            exit 1
            ;;
    esac
    binary=target/release/shadowfilesync
    if [[ "$skip_build" != true || ! -x "$binary" ]]; then
        OPENSSL_STATIC=1 cargo build --locked --release
    fi
fi

if [[ "$arch" == "$host_arch" ]]; then
    version="$("$binary" --version | cut -d' ' -f2)"
else
    version="$(python3 -c 'import tomllib; print(tomllib.loads(open("Cargo.toml").read())["package"]["version"])')"
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

appdir="$tmp/ShadowFileSync.AppDir"
mkdir -p \
    "$appdir/usr/bin" \
    "$appdir/usr/lib" \
    "$appdir/usr/share/applications" \
    "$appdir/usr/share/icons/hicolor/scalable/apps" \
    "$appdir/usr/share/icons/hicolor/256x256/apps" \
    "$appdir/usr/share/metainfo" \
    "$appdir/usr/share/licenses/shadowfilesync" \
    target/dist

install -Dm755 "$binary" "$appdir/usr/bin/shadowfilesync"

# Bundle OpenSSL libraries if the native binary was built dynamically (e.g. local --skip-build).
if [[ "$arch" == "$host_arch" ]]; then
    while IFS= read -r lib; do
        [[ -n "$lib" && -f "$lib" ]] || continue
        cp -L "$lib" "$appdir/usr/lib/"
    done < <(ldd "$binary" | awk '/lib(ssl|crypto)\.so/ && $3 ~ /^\// { print $3 }')
fi

# Strip TryExec so desktop integration does not require shadowfilesync on host PATH.
grep -v '^TryExec=' packaging/linux/io.shadowfilesync.ShadowFileSync.desktop \
    >"$appdir/io.shadowfilesync.ShadowFileSync.desktop"
cp "$appdir/io.shadowfilesync.ShadowFileSync.desktop" \
    "$appdir/usr/share/applications/io.shadowfilesync.ShadowFileSync.desktop"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$appdir/io.shadowfilesync.ShadowFileSync.desktop"
fi

cp assets/shadowfilesync.svg "$appdir/io.shadowfilesync.ShadowFileSync.svg"
cp assets/shadowfilesync.svg "$appdir/usr/share/icons/hicolor/scalable/apps/io.shadowfilesync.ShadowFileSync.svg"
cp assets/shadowfilesync.png "$appdir/io.shadowfilesync.ShadowFileSync.png"
cp assets/shadowfilesync.png "$appdir/usr/share/icons/hicolor/256x256/apps/io.shadowfilesync.ShadowFileSync.png"
ln -s io.shadowfilesync.ShadowFileSync.png "$appdir/.DirIcon"

cp packaging/linux/io.shadowfilesync.ShadowFileSync.metainfo.xml \
    "$appdir/usr/share/metainfo/io.shadowfilesync.ShadowFileSync.metainfo.xml"
cp LICENSE-MIT LICENSE-APACHE "$appdir/usr/share/licenses/shadowfilesync/"
cp icons/LICENSE-LUCIDE "$appdir/usr/share/licenses/shadowfilesync/LICENSE-LUCIDE"

cat >"$appdir/AppRun" <<'APPRUN'
#!/bin/sh
set -eu
HERE="$(dirname "$(readlink -f "$0")")"
if [ -d "$HERE/usr/lib" ]; then
    export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
exec "$HERE/usr/bin/shadowfilesync" "$@"
APPRUN
chmod +x "$appdir/AppRun"

appimagetool="${APPIMAGETOOL:-}"
if [[ -z "$appimagetool" ]]; then
    if command -v appimagetool >/dev/null 2>&1; then
        appimagetool="$(command -v appimagetool)"
    else
        appimagetool="$tmp/appimagetool-$host_arch.AppImage"
        url="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$host_arch.AppImage"
        curl -fSL --retry 3 --retry-delay 2 "$url" -o "$appimagetool"
        chmod +x "$appimagetool"
    fi
fi

runtime_args=()
if [[ "$arch" != "$host_arch" ]]; then
    runtime="$tmp/runtime-$arch"
    curl -fSL --retry 3 --retry-delay 2 \
        "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$arch" \
        -o "$runtime"
    runtime_args=(--runtime-file "$runtime")
fi

out="target/dist/shadowfilesync-$version-linux-$arch.AppImage"
rm -f "$out" "$out.sha256"
ARCH="$arch" APPIMAGE_EXTRACT_AND_RUN=1 "$appimagetool" --no-appstream "${runtime_args[@]}" "$appdir" "$out"
chmod +x "$out"

if [[ "$arch" == "$host_arch" ]]; then
    # Smoke-test the produced AppImage without requiring FUSE on CI runners.
    APPIMAGE_EXTRACT_AND_RUN=1 "$out" --version
else
    readelf -h "$out" | grep -qi "AArch64\|X86-64"
fi
(cd target/dist && sha256sum "${out##*/}" >"${out##*/}.sha256")
echo "$out"
