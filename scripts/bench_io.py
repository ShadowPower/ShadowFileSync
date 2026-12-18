"""Repeatable, non-destructive CLI benchmark in two scratch directories."""
import argparse
import hashlib
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

parser = argparse.ArgumentParser()
parser.add_argument("source_disk", type=Path)
parser.add_argument("target_disk", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--files", type=int, default=8)
parser.add_argument("--size-kib", type=int, default=16384)
parser.add_argument("--rounds", type=int, default=3)
parser.add_argument("--workers", type=int, default=0)
parser.add_argument("--buffered", action="store_true")
args = parser.parse_args()
if min(args.files, args.size_kib, args.rounds) < 1:
    parser.error("files, size and rounds must be positive")


def run(task, *extra, timed=True):
    cmd = [args.bin, source, dest, "--mode", "mirror", "--summary", "--workers", str(args.workers), *extra]
    if args.buffered:
        cmd.append("--buffered")
    start = time.perf_counter()
    proc = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True, encoding="utf8", env=env)
    seconds = time.perf_counter() - start
    if timed:
        samples.setdefault(task, []).append(seconds)
    if len(samples) == 1 and len(samples[task]) == 1:
        print(proc.stdout.splitlines()[0], flush=True)


def checksum(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").digest()


samples = {}
with tempfile.TemporaryDirectory(dir=args.source_disk) as first, tempfile.TemporaryDirectory(dir=args.target_disk) as second:
    env = {**os.environ, "XDG_DATA_HOME": str(Path(first).absolute() / "data")}
    source = Path(first) / "input"
    source.mkdir()
    expected = {}
    for index in range(args.files):
        buf = os.urandom(args.size_kib * 1024 + index % 8)
        name = f"test{index:06}.bin"
        (source / name).write_bytes(buf)
        expected[name] = hashlib.sha256(buf).digest()
    for n in range(args.rounds):
        for verified in [False, True]:
            with tempfile.TemporaryDirectory(dir=second) as output:
                dest = Path(output)
                if verified:
                    run("copy and verify", "--apply", "--verify")
                else:
                    run("copy", "--apply")
                run("compare metadata")
                run("compare content", "--compare", "content")
                assert {p.name: checksum(p) for p in dest.glob("*.bin")} == expected
                old = dest / "test000000.bin"
                new = dest / "renamed.bin"
                old.rename(new)
                run("rename", "--apply")
                assert old.is_file() and not new.exists() and checksum(old) == expected[old.name]
    print(f"{args.files} files × {args.size_kib} KiB + 0–7 B, {args.rounds} rounds, warm filesystem cache, SHA-256 passed")
    for name, results in samples.items():
        print(f"{name:20} median {statistics.median(results) * 1000:9.2f} ms  n={len(results)}")
