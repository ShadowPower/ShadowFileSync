"""Exercise native filesystem semantics in disposable directories and a macOS disk image."""
import argparse
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
from tempfile import TemporaryDirectory
import uuid
import struct
import zlib
from time import monotonic, sleep


def set_link_time(path, stamp):
    if os.name != "nt":
        os.utime(path, ns=(stamp.st_atime_ns, stamp.st_mtime_ns), follow_symlinks=False)
        return
    # Python 3.12 on Windows cannot set a dangling symlink's own timestamp
    # with os.utime. Open the reparse point itself, with FILE_WRITE_ATTRIBUTES.
    import ctypes as ct
    from ctypes import wintypes as win
    kernel = ct.WinDLL("kernel32", use_last_error=True)
    create = kernel.CreateFileW
    create.argtypes = [win.LPCWSTR, win.DWORD, win.DWORD, win.LPVOID,
                       win.DWORD, win.DWORD, win.HANDLE]
    create.restype = win.HANDLE
    kernel.CloseHandle.argtypes = [win.HANDLE]
    kernel.SetFileTime.argtypes = [win.HANDLE] + [ct.POINTER(win.FILETIME)] * 3
    handle = create(str(path), 0x100, 7, None, 3, 0x00200000, None)
    if handle == win.HANDLE(-1).value:
        raise ct.WinError(ct.get_last_error())
    try:
        ticks = stamp.st_mtime_ns // 100 + 116444736000000000
        time = win.FILETIME(ticks & 0xffffffff, ticks >> 32)
        if not kernel.SetFileTime(handle, None, None, ct.byref(time)):
            raise ct.WinError(ct.get_last_error())
    finally:
        kernel.CloseHandle(handle)


def foreign_marker():
    body = b"FreeFileSync\0" + struct.pack("<i", 3)
    for field in (uuid.uuid4().bytes, b"fixture-host", b"fixture-user"):
        body += struct.pack("<I", len(field)) + field
    body += struct.pack("<QQ", 0, 1)
    return body + struct.pack("<I", zlib.crc32(body)) + b"x"


def check(binary, home, volume, *, network=False):
    left = home / "source"
    right = volume / "目标"
    left.mkdir()
    right.mkdir()

    def sync(profile, *options, expected=0):
        result = subprocess.run(
            [binary, left, right, "--apply", "--json", "--ffs-exit-codes", *options],
            env={**os.environ, "SFS_DATA_DIR": str(home / profile)},
            capture_output=True, timeout=90,
        )
        if result.returncode != expected:
            raise RuntimeError((result.returncode, result.stdout, result.stderr))
        return json.loads(result.stdout)

    # Use a foreign v3 marker so the waiter cannot use local process
    # information. Observe the actual wait before releasing the marker.
    marker = foreign_marker()
    lock = right / "sync.ffs_lock"
    lock.write_bytes(marker)
    (left / "wait").write_bytes(b"after release")
    log = home / "wait.log"
    with log.open("wb") as err, subprocess.Popen(
        [binary, left, right, "--apply", "--mode", "mirror", "--json"],
        env={**os.environ, "SFS_DATA_DIR": str(home / "wait-profile")},
        stderr=err, stdout=subprocess.PIPE,
    ) as proc:
        try:
            deadline = monotonic() + 30
            while "正在等待 FreeFileSync".encode() not in log.read_bytes():
                assert proc.poll() is None and monotonic() < deadline, log.read_bytes()
                sleep(.05)
            assert lock.read_bytes() == marker and not (right / "wait").exists()
            lock.unlink()
            out, _ = proc.communicate(timeout=30)
            assert proc.returncode == 0, (out, log.read_bytes())
        finally:
            if proc.poll() is None:
                proc.kill()
    assert (right / "wait").read_bytes() == b"after release"
    assert not list(right.glob("*.ffs_lock"))
    print("Passed: foreign v3 lock blocks publication until release")

    before, after = "café.txt", "资料.txt"
    (left / before).write_bytes(b"history")
    options = ("--portable-history", "true", "--compare", "content", "--verify")
    sync("first", *options)
    identity = (right / before).stat().st_ino
    (left / before).rename(left / after)
    report = sync("second", *options)
    assert report["plannedMoves"] == 1 and report["processedBytes"] == 0, report
    assert not (right / before).exists()
    assert (right / after).stat().st_ino == identity
    assert (right / after).read_bytes() == b"history"
    assert sync("first", *options)["processedItems"] == 0
    print("Passed: portable history, independent profiles and destination file ID after rename")

    # Move in the other direction. Only the portable database is available
    # to the new profile. A network test deliberately changes the source IDs
    # while keeping both full contents and timestamps unchanged.
    for name, data in [("甲", b"first"), ("乙", b"other")]:
        path = right / name
        path.write_bytes(data)
        os.utime(path, (1700000000, 1700000000))
    sync("volume-create", *options)
    expected = {}
    for name, new in [("甲", "移动一"), ("乙", "移动二")]:
        path = right / name
        dest = right / new
        expected[new] = ((left / name).stat().st_ino, path.read_bytes())
        if network:
            # Allocate before unlinking so the original ID is still in use.
            dest.write_bytes(path.read_bytes())
            stamp = path.stat()
            os.utime(dest, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            assert dest.stat().st_ino != stamp.st_ino or not stamp.st_ino
        else:
            path.rename(dest)
    if network:
        for name in ("甲", "乙"):
            (right / name).unlink()
    report = sync("volume-move", *options)
    assert report["plannedMoves"] == 2 and report["processedBytes"] == 0, report
    for name, (original, data) in expected.items():
        assert original and (left / name).stat().st_ino == original
        assert (left / name).read_bytes() == data
    assert not (left / "甲").exists() and not (left / "乙").exists()
    assert sync("volume-recheck", *options)["processedItems"] == 0
    print("Passed: reverse same-stamp moves preserve host IDs across profiles",
          "with replaced share IDs" if network else "with native volume IDs")

    # Preserve even the subsecond modification time. The newly opened
    # profile can only infer the edited side from the shared digest.
    for profile, source, destination, data in [
        ("third", right, left, b"changed"),
        ("fourth", left, right, b"reverse"),
    ]:
        file = source / after
        stamp = file.stat()
        file.write_bytes(data)
        os.utime(file, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        result = sync(profile, *options)
        assert result["conflicts"] == 0 and result["processedItems"] == 1, result
        assert (destination / after).read_bytes() == data
    print("Passed: portable same-size edits in both directions with unchanged timestamps")

    # Some network clients translate link timestamps to a request which
    # follows the target. Check only a disposable, dangling test link.
    link_times = True
    if network and os.name != "nt":
        probe = right / "probe"
        probe.symlink_to("missing")
        try:
            os.utime(probe, (946684800, 946684800), follow_symlinks=False)
            link_times = probe.lstat().st_mtime_ns == 946684800000000000
        except (NotImplementedError, OSError):
            link_times = False
        finally:
            probe.unlink()
    if not link_times:
        (left / "unsupported").symlink_to("missing")
        (left / "other-file").write_bytes(b"ok")
        error = sync("unsupported", "--mode", "mirror", "--links", "direct",
                     "--continue-on-error", "true", expected=2)
        assert (right / "other-file").read_bytes() == b"ok", error
        assert not (right / "unsupported").is_symlink()
        assert not list(right.glob(".shadow-*.sfs_tmp"))
        assert "符号链接" in json.dumps(error, ensure_ascii=False), error
        (left / "unsupported").unlink()
        print("Passed: unsupported link timestamps fail independently without publishing the link")
    else:
        # Exercise the actual destination volume, including the APFS image.
        # File symlink creation requires Developer Mode or privilege on Windows.
        local_link, peer_link = left / "direct", right / "direct"
        try:
            local_link.symlink_to("previous-target")
        except OSError as error:
            if os.name != "nt" or error.winerror != 1314:
                raise
            print("Skipped direct link history because Windows denied symlink creation")
        else:
            direct = (*options, "--links", "direct")
            sync("direct-first", *direct)
            assert os.readlink(peer_link) == "previous-target"

            def retarget(path, text):
                stamp = path.lstat()
                path.unlink()
                path.symlink_to(text)
                set_link_time(path, stamp)
                assert path.lstat().st_mtime_ns // 10**9 == stamp.st_mtime_ns // 10**9

            retarget(peer_link, "changed-target")
            report = sync("direct-second", *direct)
            assert report["conflicts"] == 0 and report["processedItems"] == 1, report
            assert os.readlink(local_link) == "changed-target"
            retarget(local_link, "surviving-target")
            peer_link.unlink()
            report = sync("direct-third", *direct, expected=2)
            assert report["conflicts"] == 1 and report["processedItems"] == 0, report
            assert os.readlink(local_link) == "surviving-target" and not peer_link.is_symlink()
            local_link.unlink()
            print("Passed: same-second direct link edits and edit/delete conflict after profile changes")

    # The target may be on APFS, a network share or tmpfs. Keep the
    # version folder on the host, and exercise both replacement and removal.
    vault = home / "archive"
    settings = ("--mode", "mirror", "--compare", "content", "--versions-dir", vault,
                "--version-style", "replace", "--verify", "--links", "direct")
    (right / "tracked").write_bytes(b"previous")
    if os.name != "nt" and link_times:
        (right / "pointer").symlink_to("previous")
    for old, new in [("previous", "updated"), ("updated", "current")]:
        (left / "tracked").write_bytes(new.encode())
        if os.name != "nt" and link_times:
            (left / "pointer").unlink(missing_ok=True)
            (left / "pointer").symlink_to(new)
        sync("versions", *settings)
        assert (right / "tracked").read_bytes() == new.encode()
        assert [entry.read_bytes() for entry in vault.rglob("tracked")] == [old.encode()]
        if os.name != "nt" and link_times:
            assert os.readlink(right / "pointer") == new
            assert [os.readlink(entry) for entry in vault.rglob("pointer")] == [old]
    (left / "tracked").unlink()
    if os.name != "nt" and link_times:
        (left / "pointer").unlink()
    sync("versions", *settings)
    assert not (right / "tracked").exists()
    assert [entry.read_bytes() for entry in vault.rglob("tracked")] == [b"current"]
    if os.name != "nt" and link_times:
        assert not (right / "pointer").is_symlink()
        assert [os.readlink(entry) for entry in vault.rglob("pointer")] == ["current"]
    print("Passed: replace-style host archive survives repeated overwrites and mirror deletion")

    link = left / "alias"
    if os.name == "nt":
        target = left / "missing"
        target.mkdir()
        subprocess.run(["cmd.exe", "/D", "/C", "mklink", "/J", "alias", "missing"],
                       cwd=left, check=True)
        target.rmdir()
    else:
        link.symlink_to("missing")
    (right / "alias").write_bytes(b"protected")
    (left / "independent").write_bytes(b"new")
    sync("links", "--links", "follow", "--mode", "mirror", "--continue-on-error", "true", expected=2)
    assert (right / "alias").read_bytes() == b"protected"
    assert (right / "independent").read_bytes() == b"new"
    print("Passed: broken junction or symlink protects counterpart and permits independent copies")


def check_apfs(binary, home):
    name = "SFS-" + uuid.uuid4().hex[:12]
    image = home / "test.dmg"
    subprocess.run(["hdiutil", "create", "-size", "256m", "-fs", "APFS",
                    "-volname", name, image], check=True)
    reply = subprocess.check_output(["hdiutil", "attach", "-nobrowse", "-noautoopen", "-plist", image])
    entities = plistlib.loads(reply)["system-entities"]
    disk = next(e["dev-entry"] for e in entities if "dev-entry" in e)
    try:
        mount, = [Path(e["mount-point"]) for e in entities if "mount-point" in e]
        assert mount == Path("/Volumes") / name and mount.is_mount()
        with TemporaryDirectory(dir=mount) as temporary:
            check(binary, home, Path(temporary))
    finally:
        subprocess.run(["hdiutil", "detach", disk], check=True)
    # A disconnected named volume must not turn into a local destination.
    result = subprocess.run(
        [binary, home / "source", mount / "offline", "--mode", "mirror", "--json"],
        env={**os.environ, "SFS_DATA_DIR": str(home / "offline-profile")},
        capture_output=True, timeout=30,
    )
    assert result.returncode != 0 and not mount.exists(), result
    assert "卷未挂载" in result.stderr.decode(errors="replace") + result.stdout.decode(errors="replace"), result
    print("Passed: detached APFS volume refused during preview")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync" + (".exe" if os.name == "nt" else "")))
    parser.add_argument("--volume", type=Path, help="existing directory on a mounted test volume")
    parser.add_argument("--network", action="store_true",
                        help="exercise changed file IDs on a mounted network --volume")
    args = parser.parse_args()
    if args.network and args.volume is None:
        parser.error("--network requires --volume")
    with TemporaryDirectory(prefix="sfs-native-") as tmp:
        root = Path(tmp).resolve()
        if args.volume is not None:
            with TemporaryDirectory(prefix="sfs-volume-", dir=args.volume.resolve(strict=True)) as dest:
                check(args.bin.resolve(), root, Path(dest), network=args.network)
        elif sys.platform == "darwin":
            check_apfs(args.bin.resolve(), root)
        else:
            check(args.bin.resolve(), root, root)
