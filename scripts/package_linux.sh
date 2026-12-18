#!/usr/bin/env bash
# Build and validate an installable archive without modifying the host desktop.
set -euo pipefail
cd "$(dirname "$0")/.."
binary=target/release/shadowfilesync
if [[ "${1:-}" != "--skip-build" || ! -x "$binary" ]]; then
    cargo build --locked --release
fi
name="shadowfilesync-$( "$binary" --version | cut -d' ' -f2 )-linux-$(uname -m)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/$name" target/dist
cp packaging/linux/* "$binary" assets/shadowfilesync.svg LICENSE-MIT LICENSE-APACHE icons/LICENSE-LUCIDE README.md "$tmp/$name/"
make -C "$tmp/$name" install DESTDIR="$tmp/stage" PREFIX=/usr
root="$tmp/stage/usr"
"$root/bin/shadowfilesync" --version
desktop-file-validate "$root"/share/applications/*.desktop
XDG_DATA_DIRS="$root/share:/usr/share" update-mime-database "$root/share/mime"
update-desktop-database "$root/share/applications"
for kind in gui batch real; do
    grep -Fq "application/x-freefilesync-$kind:*.ffs_$kind" "$root/share/mime/globs"
done
make -C "$tmp/$name" uninstall DESTDIR="$tmp/stage" PREFIX=/usr
test ! -e "$root/bin/shadowfilesync"
tar -C "$tmp" -czf "target/dist/$name.tar.gz" "$name"
(cd target/dist && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
