#!/usr/bin/env bash
# Build and validate a portable Linux AppImage for the host architecture (x86_64 / aarch64).
set -euo pipefail
cd "$(dirname "$0")/.."

arch="$(uname -m)"
case "$arch" in
    x86_64|aarch64) ;;
    *)
        echo "Unsupported Linux architecture for AppImage: $arch" >&2
        exit 1
        ;;
esac

binary=target/release/shadowfilesync
if [[ "${1:-}" != "--skip-build" || ! -x "$binary" ]]; then
    OPENSSL_STATIC=1 cargo build --locked --release
fi

version="$("$binary" --version | cut -d' ' -f2)"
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

# Bundle OpenSSL libraries if the binary was built dynamically (e.g. local --skip-build).
while IFS= read -r lib; do
    [[ -n "$lib" && -f "$lib" ]] || continue
    cp -L "$lib" "$appdir/usr/lib/"
done < <(ldd "$binary" | awk '/lib(ssl|crypto)\.so/ && $3 ~ /^\// { print $3 }')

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
        appimagetool="$tmp/appimagetool-$arch.AppImage"
        url="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$arch.AppImage"
        curl -fSL --retry 3 --retry-delay 2 "$url" -o "$appimagetool"
        chmod +x "$appimagetool"
    fi
fi

out="target/dist/shadowfilesync-$version-linux-$arch.AppImage"
rm -f "$out" "$out.sha256"
ARCH="$arch" APPIMAGE_EXTRACT_AND_RUN=1 "$appimagetool" --no-appstream "$appdir" "$out"
chmod +x "$out"

# Smoke-test the produced AppImage without requiring FUSE on CI runners.
APPIMAGE_EXTRACT_AND_RUN=1 "$out" --version
(cd target/dist && sha256sum "${out##*/}" >"${out##*/}.sha256")
echo "$out"
