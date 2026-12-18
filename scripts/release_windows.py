"""Sign the x64 application, ZIP contents, Inno installer and uninstaller."""
import argparse
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tomllib


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--thumbprint", required=True, help="SHA-1 identifier of code signing certificate in CurrentUser/My")
    parser.add_argument("--iscc", default="ISCC.exe")
    parser.add_argument("--signtool", default="signtool.exe")
    parser.add_argument("--makeappx", default="makeappx.exe")
    parser.add_argument("--update-url", help="HTTPS directory for MSIX and App Installer files")
    parser.add_argument("--publisher", help="Signing certificate subject for MSIX")
    args = parser.parse_args()
    if bool(args.update_url) != bool(args.publisher):
        parser.error("Use --update-url and --publisher together")
    if not re.fullmatch("[a-fA-F0-9]{40}", args.thumbprint):
        parser.error("Expected a certificate thumbprint with 40 hexadecimal digits")
    tool = shutil.which(args.signtool)
    compiler = shutil.which(args.iscc)
    if not tool or not compiler:
        parser.error("Windows SDK SignTool and Inno Setup 6 are required")
    root = Path(__file__).resolve().parents[1]
    version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    binary = root / "target/release/shadowfilesync.exe"
    output = root / f"target/dist/shadowfilesync-{version}-windows-x64.exe"
    sign = [tool, "sign", "/sha1", args.thumbprint, "/fd", "SHA256",
            "/tr", "https://timestamp.digicert.com", "/td", "SHA256"]
    verify = [tool, "verify", "/pa", "/all", "/tw", "/v"]

    def run(*command):
        subprocess.run(command, cwd=root, check=True)

    run("cargo", "build", "--locked", "--release")
    run(*sign, binary)
    run(*verify, binary)
    run(sys.executable, "scripts/package_windows.py")
    run(sys.executable, "scripts/check_package.py", output.with_suffix(".zip"))
    # ISCC substitutes the quoted installer and uninstaller paths for $f.
    command = subprocess.list2cmdline(sign).replace("$", "$$") + " $f"
    run(compiler, f"/Ssfs={command}", "/DSignRelease", f"/DAppVersion={version}", "packaging/windows.iss")
    run(*verify, output)
    if args.update_url:
        import windows_update
        windows_update.build(
            root, version, args.publisher, args.update_url, binary, sign, verify,
            makeappx=args.makeappx,
        )
    digest = hashlib.sha256(output.read_bytes()).hexdigest()
    output.with_suffix(".exe.sha256").write_text(f"{digest}  {output.name}\n", encoding="ascii")


if __name__ == "__main__":
    main()
