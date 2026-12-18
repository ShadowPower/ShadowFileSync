"""Check v3 lock interoperability on private roots with a real FreeFileSync writer."""
import argparse
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

parser = argparse.ArgumentParser()
parser.add_argument("reference", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
args = parser.parse_args()
with TemporaryDirectory(prefix="sfs-lease-") as tmp:
    base = Path(tmp)
    left, right = base / "source", base / "target"
    left.mkdir()
    right.mkdir()
    env = dict(os.environ, HOME=tmp, XDG_CONFIG_HOME=str(base / "config"),
               SFS_DATA_DIR=str(base / "app"), XDG_DATA_HOME=str(base / "data"))
    paths = [args.bin.absolute(), left, right, "--mode", "mirror", "--deletion", "permanent"]
    job = base / "ref.ffs_batch"
    subprocess.run([*paths, "--export-ffs", job], check=True, env=env)
    for i in range(256):
        (left / str(i)).write_bytes(b"fixture" * 4096)
    lock = right / "sync.ffs_lock"
    # Capture a real v3 header while its owner is active. Let the peer exit
    # normally. Only recreate markers in this disposable test directory.
    header = None
    with subprocess.Popen([args.reference.absolute(), job], env=env) as ref:
        end = monotonic() + 30
        while ref.poll() is None and monotonic() < end and not header:
            try:
                data = lock.read_bytes()
                if data.startswith(b"FreeFileSync\0") and data.rstrip().endswith(b"x"):
                    header = data
            except FileNotFoundError:
                pass
            sleep(.001)
        assert ref.wait(timeout=30) in (0, 1)
    assert header and not lock.exists()
    (left / "next").write_bytes(b"independent")
    run = [*paths, "--json", "--apply"]
    lock.write_bytes(header)
    start = monotonic()
    with subprocess.Popen(run, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            sleep(7)
            assert proc.poll() is None and not (right / "next").exists()
            with lock.open("ab") as out:
                out.write(b" ")
            sleep(7)
            assert proc.poll() is None and not (right / "next").exists()
            assert lock.read_bytes() == header + b" "
            lock.unlink()
            out, err = proc.communicate(timeout=8)
            assert proc.returncode == 0, (out, err)
        finally:
            if proc.poll() is None:
                proc.kill()
    assert (right / "next").read_bytes() == b"independent"
    print("Passed: peer heartbeat kept the lock live for", round(monotonic() - start, 1), "seconds")
    (left / "after").write_bytes(b"after takeover")
    lock.write_bytes(header)
    start = monotonic()
    subprocess.run(run, check=True, env=env, timeout=25, stdout=subprocess.PIPE)
    assert monotonic() - start >= 12
    assert (right / "after").read_bytes() == b"after takeover"
    assert not list(right.glob("*.ffs_lock"))
    print("Passed: stale reference lock reclaimed after 12 seconds, deletion guard cleaned up")
