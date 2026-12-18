"""Package a built Windows binary (x64 or arm64) and its offline documentation."""
import argparse
import hashlib
from pathlib import Path
import tomllib
import zipfile

PE_ARCH = {
    b"PE\x00\x00\x64\x86": "x64",
    b"PE\x00\x00\x64\xaa": "arm64",
}

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=root / "target/release/shadowfilesync.exe")
binary = parser.parse_args().bin
version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
with binary.open("rb") as exe:
    if exe.read(2) != b"MZ":
        raise ValueError("Expected a Windows executable")
    exe.seek(60)
    exe.seek(int.from_bytes(exe.read(4), "little"))
    sig = exe.read(6)
    arch = PE_ARCH.get(sig)
    if arch is None:
        raise ValueError(f"Expected an x64 or ARM64 PE executable, got {sig!r}")
archive = root / f"target/dist/shadowfilesync-{version}-windows-{arch}.zip"
archive.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as package:
    package.write(binary, "shadowfilesync.exe")
    package.write(root / "README.md", "README.md")
    package.write(root / "LICENSE-MIT", "LICENSE-MIT")
    package.write(root / "LICENSE-APACHE", "LICENSE-APACHE")
    package.write(root / "icons/LICENSE-LUCIDE", "LICENSE-LUCIDE")
    for path in sorted((root / "docs").glob("*.md")):
        if path.is_file() and not path.is_symlink():
            package.write(path, path.relative_to(root))
with zipfile.ZipFile(archive) as package:
    if package.testzip() is not None:
        raise ValueError("ZIP integrity check failed")
digest = hashlib.sha256(archive.read_bytes()).hexdigest()
archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
print(archive)
