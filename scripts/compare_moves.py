"""Measure rename-heavy two-way jobs after a database has been established."""
import argparse
from hashlib import sha256
import os
from pathlib import Path
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter

parser = argparse.ArgumentParser()
parser.add_argument("reference", type=Path)
parser.add_argument("volume", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--files", type=int, default=2000)
parser.add_argument("--rounds", type=int, default=5)
args = parser.parse_args()
if min(args.files, args.rounds) < 1:
    parser.error("files and rounds must be positive")


def run(program, *params, first=False):
    start = perf_counter()
    proc = subprocess.run([program.absolute(), *params], env=env, timeout=120, capture_output=True)
    elapsed = 1000 * (perf_counter() - start)
    if proc.returncode != 0 and not (first and proc.returncode == 1):
        raise RuntimeError((proc.returncode, proc.stdout, proc.stderr))
    return elapsed, proc.stdout.decode(errors="replace")


def name(i, step):
    return f"{'in' if (step + i) % 2 else 'out'}/round-{step}-{i:05}"


with TemporaryDirectory(dir=args.volume) as scratch:
    home = Path(scratch).resolve()
    env = {**os.environ, "HOME": str(home), "XDG_DATA_HOME": str(home / "state"),
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_CACHE_HOME": str(home / "cache")}
    samples, expected, identities = {}, {}, {}
    programs = [("ShadowFileSync", args.bin), ("FreeFileSync", args.reference)]
    for label, app in programs:
        left, right = [home / label / side for side in ("left", "right")]
        for root in (left, right):
            for child in ("in", "out"):
                (root / child).mkdir(parents=True)
        job = home / (label + ".ffs_batch")
        run(args.bin, left, right, "--mode", "two-way", "--deletion", "permanent", "--export-ffs", job)
        for i in range(args.files):
            data = sha256(str(i // 2).encode()).digest() * 128
            file = left / name(i, 0)
            file.write_bytes(data)
            os.utime(file, (1700000000, 1700000000))
            expected[i] = sha256(data).digest()
        run(args.reference, job, first=True)
        for root in (left, right):
            identities[root] = [(root / name(i, 0)).stat().st_ino for i in range(args.files)]
        samples[label] = []

    for step in range(1, args.rounds + 2):
        for label, app in programs:
            job = home / (label + ".ffs_batch")
            left, right = [home / label / side for side in ("left", "right")]
            source = left if step % 2 else right
            for i in range(args.files):
                (source / name(i, step - 1)).rename(source / name(i, step))
            options = ["--portable-history", "true", "--summary", "--apply", "--task-log"] if app == args.bin else []
            elapsed, output = run(app, job, *options)
            if app == args.bin:
                assert f"移动 {args.files}" in output and "冲突 0" in output, output
            for root in (left, right):
                assert sum(1 for _ in root.glob("*/round-*")) == args.files
                for i in range(args.files):
                    current = root / name(i, step)
                    assert current.stat().st_ino == identities[root][i], (label, i, "identity changed")
                    assert sha256(current.read_bytes()).digest() == expected[i], (label, i, "content changed")
            if step > 1:
                samples[label].append(elapsed)
        programs.reverse()

    print(f"{args.files} × 4 KiB moves per round, original IDs and SHA-256 verified")
    for label, values in samples.items():
        print(f"{label} median {median(values):.2f} ms", *(round(v, 2) for v in values))
