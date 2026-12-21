#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
identity=${SFS_MAC_SIGN_IDENTITY:-}
profile=${SFS_MAC_NOTARY_PROFILE:-}
universal=${SFS_MAC_UNIVERSAL:-0}
if [[ -n "$profile" && -z "$identity" || "$identity" == "-" ]]; then
    echo "Specify a Developer ID Application identity for release signing" >&2
    exit 1
fi
# A DMG must run on Macs without Homebrew's OpenSSL installation.
tmp=$(mktemp -d)
mountpoint="$tmp/mounted"
mounted=false
detach_image() {
    local device="$mountpoint" retry
    for retry in 1 2 3 4 5; do
        if hdiutil detach "$device"; then
            mounted=false
            return 0
        fi
        # Finder may briefly hold the image open. A failed eject can still
        # unmount the volume, so look up our image again before retrying.
        sleep 1
        device=$(hdiutil info -plist | python3 -c '
import os, plistlib, sys
for image in plistlib.loads(sys.stdin.buffer.read())["images"]:
    if os.path.realpath(image["image-path"]) == os.path.realpath(sys.argv[1]):
        print(image["system-entities"][0]["dev-entry"])
        break
else:
    if os.path.ismount(sys.argv[2]):
        sys.exit(1)
' "$dmg" "$mountpoint") || return 1
        if [[ -z "$device" ]]; then
            mounted=false
            return 0
        fi
    done
    return 1
}
cleanup() {
    if [[ "$mounted" == true ]]; then
        # Never recurse into a directory if the disk could still be mounted.
        detach_image || return 1
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT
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
if [[ "$universal" == "1" ]]; then
    OPENSSL_STATIC=1 cargo build --locked --release --target aarch64-apple-darwin
    OPENSSL_STATIC=1 cargo build --locked --release --target x86_64-apple-darwin
    binary="$tmp/shadowfilesync"
    lipo -create \
        target/aarch64-apple-darwin/release/shadowfilesync \
        target/x86_64-apple-darwin/release/shadowfilesync \
        -output "$binary"
    arch="universal"
elif [[ -n "$target" ]]; then
    case "$target" in
        aarch64-apple-darwin) arch="arm64" ;;
        x86_64-apple-darwin) arch="x86_64" ;;
        *) echo "Unsupported macOS target: $target" >&2; exit 1 ;;
    esac
    binary="target/$target/release/shadowfilesync"
    if [[ "$skip_build" != true || ! -x "$binary" ]]; then
        OPENSSL_STATIC=1 cargo build --locked --release --target "$target"
    fi
else
    binary=target/release/shadowfilesync
    if [[ "$skip_build" != true || ! -x "$binary" ]]; then
        OPENSSL_STATIC=1 cargo build --locked --release
    fi
    arch="$host_arch"
fi
if [[ "$arch" == "$host_arch" || "$arch" == "universal" ]]; then
    version=$("$binary" --version | cut -d' ' -f2)
else
    version=$(python3 -c 'import tomllib; print(tomllib.loads(open("Cargo.toml").read())["package"]["version"])')
    actual_arch="$(lipo -archs "$binary")"
    if [[ "$actual_arch" != "$arch" ]]; then
        echo "Expected $arch Mach-O binary, got $actual_arch" >&2
        exit 1
    fi
fi
app="$tmp/image/ShadowFileSync.app"
contents="$app/Contents"
icons="$tmp/AppIcon.iconset"
mkdir -p "$contents/MacOS" "$contents/Resources" "$icons" target/dist
cp "$binary" "$contents/MacOS/shadowfilesync"
cp LICENSE-MIT LICENSE-APACHE icons/LICENSE-LUCIDE "$contents/Resources/"
if otool -L "$binary" | grep -E '^[[:space:]]+(/opt/|/usr/local/|/Users/|/private/|@rpath/lib(crypto|ssl|ssh2))'; then
    echo "Unbundled runtime dependency in $binary" >&2
    exit 1
fi
cargo run --quiet --locked --release -p cpui-icons --example macos_icon -- "$icons"
iconutil -c icns "$icons" -o "$contents/Resources/AppIcon.icns"
cat >"$contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>shadowfilesync</string>
  <key>CFBundleName</key><string>ShadowFileSync</string>
  <key>CFBundleDisplayName</key><string>ShadowFileSync</string>
  <key>CFBundleIdentifier</key><string>io.shadowfilesync.ShadowFileSync</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSHumanReadableCopyright</key><string>Copyright © 2026 ShadowFileSync Contributors (MIT OR Apache-2.0)</string>
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>FreeFileSync task</string>
      <key>CFBundleTypeRole</key><string>Viewer</string>
      <key>LSHandlerRank</key><string>Alternate</string>
      <key>LSItemContentTypes</key>
      <array><string>io.shadowfilesync.task</string></array>
    </dict>
    <dict>
      <key>CFBundleTypeName</key><string>Folder</string>
      <key>CFBundleTypeRole</key><string>Viewer</string>
      <key>LSHandlerRank</key><string>Alternate</string>
      <key>LSItemContentTypes</key><array><string>public.folder</string></array>
    </dict>
  </array>
  <key>UTImportedTypeDeclarations</key>
  <array>
    <dict>
      <key>UTTypeIdentifier</key><string>io.shadowfilesync.task</string>
      <key>UTTypeDescription</key><string>FreeFileSync task</string>
      <key>UTTypeConformsTo</key><array><string>public.xml</string></array>
      <key>UTTypeTagSpecification</key>
      <dict>
        <key>public.filename-extension</key>
        <array><string>ffs_gui</string><string>ffs_batch</string><string>ffs_real</string></array>
      </dict>
    </dict>
  </array>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$contents/Info.plist"
chmod -R u+rwX,go+rX,go-w "$app"
chmod 755 "$contents/MacOS/shadowfilesync"
xattr -cr "$app"
if [[ -n "$identity" ]]; then
    codesign --force --deep --options runtime --timestamp --sign "$identity" "$app"
    # Apple's Developer ID Application certificate extension. A valid local
    # development signature alone cannot be distributed outside the App Store.
    requirement='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists'
    codesign --verify --deep --strict -R="$requirement" "$app"
else
    # Ad-hoc test signature with stable bundle identifier so Apple Silicon runs
    # the app and subsequent drag-to-Applications replacements stay valid.
    codesign --force --deep --sign - --identifier io.shadowfilesync.ShadowFileSync "$app"
fi
codesign --verify --deep --strict "$app"
cp "$contents/Resources/AppIcon.icns" "$tmp/image/.VolumeIcon.icns"
if command -v SetFile >/dev/null 2>&1; then
    SetFile -a C "$tmp/image" || true
fi
ln -s /Applications "$tmp/image/Applications"
dmg="$tmp/ShadowFileSync.dmg"
hdiutil create -volname ShadowFileSync -srcfolder "$tmp/image" -format UDZO "$dmg"
if [[ -n "$identity" ]]; then
    codesign --force --timestamp --sign "$identity" "$dmg"
    codesign --verify --strict -R="$requirement" "$dmg"
fi
if [[ -n "$profile" ]]; then
    if ! xcrun notarytool submit "$dmg" --keychain-profile "$profile" --wait --output-format json >"$tmp/notary.json"; then
        cat "$tmp/notary.json" >&2
        exit 1
    fi
    python3 scripts/check_package.py "$tmp/notary.json" --notary-result
    xcrun stapler staple "$dmg"
    xcrun stapler validate "$dmg"
    spctl --assess --type open --context context:primary-signature --verbose "$dmg"
fi
hdiutil verify "$dmg"
mkdir -p "$mountpoint"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mountpoint" "$dmg"
mounted=true
bundle="$mountpoint/ShadowFileSync.app"
[[ "$(readlink "$mountpoint/Applications")" == /Applications ]]
codesign --verify --deep --strict "$bundle"
if [[ -n "$profile" ]]; then
    spctl --assess --type execute --verbose "$bundle"
fi
# Simulate drag-to-Applications first install and overwrite upgrade.
install_root="$tmp/Applications"
mkdir -p "$install_root"
ditto "$bundle" "$install_root/ShadowFileSync.app"
codesign --verify --deep --strict "$install_root/ShadowFileSync.app"
if [[ "$arch" == "$host_arch" || "$arch" == "universal" ]]; then
    "$install_root/ShadowFileSync.app/Contents/MacOS/shadowfilesync" --version
fi
rm -rf "$install_root/ShadowFileSync.app"
ditto "$bundle" "$install_root/ShadowFileSync.app"
codesign --verify --deep --strict "$install_root/ShadowFileSync.app"
if [[ "$arch" == "$host_arch" || "$arch" == "universal" ]]; then
    python3 scripts/check_package.py "$install_root/ShadowFileSync.app"
fi
detach_image
dest="target/dist/shadowfilesync-$version-macos-$arch.dmg"
mv "$dmg" "$dest"
(cd target/dist && shasum -a 256 "${dest##*/}" > "${dest##*/}.sha256")
