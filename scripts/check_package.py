"""Check packaged binaries and Finder declarations in a disposable mirror."""
import argparse
import json
import os
import plistlib
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import zipfile


def check_notarization(result):
    submission = result.get("id")
    status = result.get("status")
    if not submission or status != "Accepted":
        raise ValueError(f"Apple notarization failed for {submission}: {status}. "
                         "Use notarytool log with the submission ID for details.")
    return submission


def check_finder_types(info):
    if info["CFBundleIdentifier"] != "io.shadowfilesync.ShadowFileSync" or info["CFBundlePackageType"] != "APPL":
        raise ValueError("Incorrect application identity")
    task = "io.shadowfilesync.task"
    viewers = {
        kind
        for entry in info["CFBundleDocumentTypes"]
        if entry["CFBundleTypeRole"] == "Viewer" and entry["LSHandlerRank"] == "Alternate"
        for kind in entry["LSItemContentTypes"]
    }
    if not {task, "public.folder"} <= viewers:
        raise ValueError("Missing Finder task or folder association")
    declaration, = (t for t in info["UTImportedTypeDeclarations"] if t["UTTypeIdentifier"] == task)
    extensions = declaration["UTTypeTagSpecification"]["public.filename-extension"]
    if set(extensions) != {"ffs_gui", "ffs_batch", "ffs_real"} or "public.xml" not in declaration["UTTypeConformsTo"]:
        raise ValueError("Unexpected Finder task file types")


def finder_binary(app):
    contents = app / "Contents"
    with (contents / "Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    check_finder_types(info)
    icon = contents / "Resources" / (info["CFBundleIconFile"] + ".icns")
    if not icon.is_file() or info["CFBundleExecutable"] != "shadowfilesync":
        raise ValueError("Missing app icon or incorrect bundle executable")
    binary = contents / "MacOS" / "shadowfilesync"
    version = subprocess.check_output([binary, "--version"], text=True, timeout=30).split()[1]
    if version != info["CFBundleShortVersionString"] or version != info["CFBundleVersion"]:
        raise ValueError("Version mismatch between binary and Finder")
    print("Passed: Finder bundle identity, version, icon and task and folder associations")
    return binary


def check(binary, base, wine):
    left, right = base / "左 侧", base / "右 侧"
    left.mkdir()
    right.mkdir()
    command = [str(binary.resolve()), str(left), str(right)]
    data = str(base / "profile")
    if wine:
        data = "Z:" + data.replace("/", "\\")
        command = ["wine", command[0], *("Z:" + path.replace("/", "\\") for path in command[1:])]

    def sync():
        result = subprocess.run(
            [*command, "--mode", "mirror", "--deletion", "versions", "--json", "--verify", "--apply"],
            capture_output=True, timeout=90, env={**os.environ, "SFS_DATA_DIR": data},
        )
        if result.returncode:
            raise RuntimeError((result.returncode, result.stdout, result.stderr))
        report = json.loads(result.stdout)
        assert report["syncResult"] == "success", report
        return report["processedItems"]

    src = left / "中文.txt"
    original = "sample中文".encode()
    src.write_bytes(original)
    assert sync() == 1
    assert (right / src.name).read_bytes() == original
    assert sync() == 0
    src.write_bytes(b"update")
    assert sync() == 1
    assert (right / src.name).read_bytes() == src.read_bytes()
    archive = right / ".shadowfilesync/versions"
    assert any(p.read_bytes() == original for p in archive.rglob("*.txt"))
    print("Passed: Unicode paths, verification, clean rescan, overwrite and versioning")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("artifact", type=Path)
    parser.add_argument("--wine", action="store_true")
    parser.add_argument("--notary-result", action="store_true")
    args = parser.parse_args()
    if args.notary_result:
        submission = check_notarization(json.loads(args.artifact.read_bytes()))
        print("Apple accepted submission", submission)
        raise SystemExit(0)
    with TemporaryDirectory(prefix="sfs-验证-") as tmp:
        base = Path(tmp)
        binary = args.artifact
        if binary.suffix == ".app":
            binary = finder_binary(binary)
        elif binary.suffix == ".zip":
            with zipfile.ZipFile(binary) as package:
                binary = Path(package.extract("shadowfilesync.exe", base))
        check(binary, base, args.wine)
