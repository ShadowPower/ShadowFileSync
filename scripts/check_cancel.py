"""Exercise batch cancellation with real process signals in an isolated directory."""
import argparse
import json
import os
import select
from pathlib import Path
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
args = parser.parse_args()
if os.name != "posix":
    parser.error("This check uses POSIX signals")

with TemporaryDirectory(prefix="sfs-cancel-") as directory:
    base = Path(directory)
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    env = {**os.environ, "HOME": directory, "XDG_DATA_HOME": str(base / "app")}
    common = [args.bin.absolute(), left, right, "--json", "--ffs-exit-codes"]
    # Wait for an observable result to avoid sending a signal before startup.
    with subprocess.Popen([*common, "--watch", "3600"], env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            assert select.select([child.stdout], [], [], 10)[0], "Timed out waiting for watch result"
            assert json.loads(child.stdout.readline())["syncResult"] == "success"
            child.send_signal(signal.SIGINT)
            assert child.wait(timeout=5) == 3
        finally:
            if child.poll() is None:
                child.kill()
    # Catch a large ordinary copy after staging, before publication.
    with (left / "large").open("wb") as handle:
        handle.truncate(256 * 1024 * 1024)
    (right / "large").write_bytes(b"keep")
    with subprocess.Popen([*common, "--mode", "mirror", "--buffered", "--apply",
                           "--buffer-kib", "64", "--verify"], env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            start = monotonic()
            while not list(right.glob("*.sfs_tmp")):
                assert child.poll() is None and monotonic() - start < 10
                sleep(0.001)
            assert (right / "sync.ffs_lock").read_bytes().startswith(b"FreeFileSync\0")
            assert not (left / "sync.ffs_lock").exists()
            child.send_signal(signal.SIGINT)
            stdout, stderr = child.communicate(timeout=10)
            assert child.returncode == 3, (stdout, stderr)
            result = json.loads(stdout)
            assert result["syncResult"] == "cancelled" and result["processedItems"] == 0
            assert (right / "large").read_bytes() == b"keep"
            assert not list(right.glob("*.sfs_tmp"))
            assert not (right / "sync.ffs_lock").exists()
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: cancelled watch and staged copy, preserved original and cleaned up")
