"""Linux fault injection and seeded two-way sync regression tests.

Run with Python 3.11+, strace and a built CLI. Only temporary roots are used.
No privileged mounts, network access or changes to the user's profile.
"""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep


class Pair:
    def __init__(self, base, binary):
        self.left, self.right = base / "left", base / "right"
        self.left.mkdir()
        self.right.mkdir()
        self.data = base / "data"
        self.trace = base / "trace"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("SFS_")}
        self.env.update(HOME=str(base), SFS_DATA_DIR=str(self.data),
                        XDG_DATA_HOME=str(base / "xdg"), XDG_CONFIG_HOME=str(base / "config"),
                        XDG_CACHE_HOME=str(base / "cache"))
        self.cmd = [binary, self.left, self.right, "--apply", "--json",
                    "--stop-on-difference", "false", "--retry", "0"]

    def run(self, *args, fault=None, conflict=False):
        cmd = [*self.cmd, *args]
        if fault:
            call, error, *nth = fault
            when = f":when={nth[0]}" if nth else ""
            cmd = ["strace", "-f", "-qq", "-yy", "-o", self.trace, "-e", f"trace={call}",
                   "-e", f"inject={call}:error={error}{when}", *cmd]
        result = subprocess.run(cmd, env=self.env, capture_output=True, timeout=60)
        if fault:
            trace = self.trace.read_text()
            assert "(INJECTED)" in trace and error in trace, trace
        assert result.stdout, result.stderr
        report = json.loads(result.stdout)
        if fault or conflict:
            assert result.returncode != 0 and report["syncResult"] == "error", report
            if conflict:
                assert report["conflicts"] > 0, report
        else:
            assert result.returncode == 0 and report["syncResult"] == "success", report
        return report

    def history(self):
        files = [*(self.data / "state").glob("*.json"),
                 *self.left.glob("*ffs_db"), *self.right.glob("*ffs_db")]
        return {f: f.read_bytes() for f in files}


def writeback(pair):
    opts = ["--mode", "two-way", "--portable-history", "true"]
    (pair.left / "existing").write_bytes(b"baseline")
    pair.run(*opts)
    before = pair.history()
    assert len(before) == 3, before.keys()
    (pair.left / "fresh").write_bytes(b"new file")
    pair.run(*opts, fault=("syncfs", "EIO"))
    assert pair.history() == before
    assert (pair.left / "fresh").read_bytes() == b"new file"
    pair.run(*opts)
    assert (pair.right / "fresh").read_bytes() == b"new file"
    assert pair.history() != before


def partial_rename(pair):
    opts = ["--mode", "two-way", "--compare", "content", "--details",
            "--deletion", "permanent", "--lock-directories", "false"]
    (pair.left / "a").write_text("first")
    pair.run(*opts)
    before = pair.history()
    (pair.left / "a").rename(pair.left / "A")
    (pair.left / "A").write_text("second")
    report = pair.run(*opts, fault=("renameat2", "EIO"))
    assert (pair.right / "a").read_text() == "second"
    assert not (pair.right / "A").exists()
    assert report["items"][0]["status"] == "notCompleted" and report["processedItems"] == 0
    assert pair.history() == before
    pair.run(*opts, conflict=True)
    assert (pair.left / "A").read_text() == "second"


def history_directory(pair):
    # No file writes or directory locks. The first fsync writes the JSON
    # contents, the second persists the directory entry after rename.
    for root in (pair.left, pair.right):
        (root / "same").write_bytes(b"same")
        os.utime(root / "same", (1700000000, 1700000000))
    opts = ["--mode", "two-way", "--lock-directories", "false"]
    pair.run(*opts, fault=("fsync", "EIO", 2))
    assert any("/data/state>" in line and "(INJECTED)" in line
               for line in pair.trace.read_text().splitlines())
    pair.run(*opts)
    assert len(pair.history()) == 1


def mirror(pair):
    opts = ["--mode", "mirror", "--deletion", "permanent", "--verify"]
    (pair.left / "x").write_bytes(b"replacement")
    (pair.right / "x").write_bytes(b"old")
    (pair.right / "obsolete").write_bytes(b"keep")
    # Isolate the data file fsync from the lock file's own directory sync.
    pair.run(*opts, "--lock-directories", "false", fault=("fsync", "ENOSPC"))
    assert (pair.right / "x").read_bytes() == b"old"
    assert not list(pair.right.glob("*.sfs_tmp"))
    pair.run(*opts, fault=("syncfs", "EIO"))
    assert (pair.right / "obsolete").read_bytes() == b"keep"
    pair.run(*opts)
    assert (pair.right / "x").read_bytes() == b"replacement"
    assert not (pair.right / "obsolete").exists()


def verified_batch(pair):
    opts = ["--mode", "mirror", "--deletion", "permanent", "--verify",
            "--left-drive", "ssd", "--right-drive", "ssd", "--lock-directories", "false"]
    for i in range(32):
        (pair.left / str(i)).write_bytes(b"new contents" + bytes([i]))
        (pair.right / str(i)).write_bytes(b"old")
    (pair.right / "obsolete").write_bytes(b"keep")
    for call in ("syncfs", "fsync"):
        pair.run(*opts, fault=(call, "EIO"))
        assert all((pair.right / str(i)).read_bytes() == b"old" for i in range(32))
        assert (pair.right / "obsolete").read_bytes() == b"keep"
        assert not list(pair.right.glob("*.sfs_tmp"))
    pair.run(*opts)
    assert not (pair.right / "obsolete").exists()
    assert all((pair.right / str(i)).read_bytes() == (pair.left / str(i)).read_bytes()
               for i in range(32))


def interrupted(pair):
    opts = ["--mode", "mirror", "--buffered", "--verify", "--buffer-kib", "64"]
    source, dest = pair.left / "large", pair.right / "large"
    with source.open("wb") as stream:
        stream.truncate(128 * 1024 * 1024)
    dest.write_bytes(b"only original")
    with subprocess.Popen([*pair.cmd, *opts], env=pair.env, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as child:
        try:
            deadline = monotonic() + 15
            while not list(pair.right.glob("*.sfs_tmp")):
                assert child.poll() is None and monotonic() < deadline
                sleep(0.001)
            child.kill()
            assert child.wait(timeout=10) == -signal.SIGKILL
        finally:
            if child.poll() is None:
                child.kill()
    assert dest.read_bytes() == b"only original"
    pair.run(*opts)
    assert not (pair.right / "sync.ffs_lock").exists()
    with source.open("rb") as a, dest.open("rb") as b:
        while block := a.read(1024 * 1024):
            assert b.read(len(block)) == block
        assert not b.read(1)


def random_edits(pair, seed, rounds, portable):
    rng = random.Random(seed)
    opts = ["--mode", "two-way", "--compare", "content",
            "--portable-history", str(portable).lower()]
    roots = [pair.left, pair.right]
    expected = {}
    for step in range(rounds):
        side = rng.choice(roots)
        for _ in range(5):
            name = f"entry-{rng.randrange(40)}.dat"
            path = side / name
            if name in expected and rng.randrange(3) == 0:
                del expected[name]
                if rng.randrange(2):
                    path.unlink()
                    continue
                name = f"moved-{step}-{name}"
                path = path.rename(side / name)
                expected[name] = path.read_bytes()
            else:
                # Same size and mtime even across edits.
                expected[name] = rng.randbytes(96)
                path.write_bytes(expected[name])
                os.utime(path, (1700000000, 1700000000))
        pair.run(*opts)
        for root in roots:
            actual = {f.name: f.read_bytes() for f in root.glob("*.dat")}
            assert actual == expected, (seed, portable, step, root, set(actual) ^ set(expected))
    # Independent edits to a common item must survive repeated conflict scans.
    for root in roots:
        (root / "conflict").write_bytes(b"base")
    pair.run(*opts)
    edits = [sha256(str(i).encode()).digest() for i in range(2)]
    for root, data in zip(roots, edits):
        (root / "conflict").write_bytes(data)
        os.utime(root / "conflict", (1700000000, 1700000000))
    for _ in range(2):
        pair.run(*opts, conflict=True)
        assert [(root / "conflict").read_bytes() for root in roots] == edits


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
    parser.add_argument("--seed", type=int, default=1707)
    parser.add_argument("--rounds", type=int, default=32)
    args = parser.parse_args()
    if not __debug__ or sys.platform != "linux" or args.rounds < 1:
        parser.error("Use Linux with assertions enabled and at least one round")
    for test in (writeback, partial_rename, history_directory, mirror, verified_batch, interrupted):
        with TemporaryDirectory(prefix="sfs-check-") as scratch:
            test(Pair(Path(scratch), args.bin.resolve()))
            print("Passed", test.__name__)
    for shared in (False, True):
        with TemporaryDirectory(prefix="sfs-check-") as scratch:
            random_edits(Pair(Path(scratch), args.bin.resolve()), args.seed, args.rounds, shared)
            print(f"Passed {args.rounds} rounds, seed={args.seed}, portable={shared}")
