"""Measure two builds on a matched pair of large files in isolated folders."""
import argparse
import os
from pathlib import Path
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter

parser = argparse.ArgumentParser()
parser.add_argument("baseline", type=Path)
parser.add_argument("left_disk", type=Path)
parser.add_argument("right_disk", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--size-mib", type=int, default=256)
parser.add_argument("--rounds", type=int, default=9)
args = parser.parse_args()
if min(args.size_mib, args.rounds) <= 0:
    parser.error("size and rounds must be positive")

with TemporaryDirectory(dir=args.left_disk) as a, TemporaryDirectory(dir=args.right_disk) as b:
    root = Path(a).resolve()
    left, right = root / "left", Path(b).resolve()
    left.mkdir()
    env = {**os.environ, "XDG_DATA_HOME": str(root / "data")}
    with (left / "blob").open("wb") as f, (right / "blob").open("wb") as g:
        for _ in range(args.size_mib):
            block = os.urandom(1024 * 1024)
            f.write(block)
            g.write(block)
    programs = [args.baseline, args.bin]
    data = {key: [] for key in programs}
    for n in range(args.rounds + 1):
        for program in programs:
            start = perf_counter()
            result = subprocess.run(
                [program, left, right, "--summary", "--compare", "content", "--mode", "mirror"],
                env=env, capture_output=True, encoding="utf8", check=True, timeout=120
            )
            elapsed = 1000 * (perf_counter() - start)
            assert "计划 0 项" in result.stdout and "冲突 0" in result.stdout, result.stdout
            if n:
                data[program].append(round(elapsed, 2))
        programs.reverse()
    for name, samples in data.items():
        print(f"{name}: median {median(samples):.2f} ms, samples {samples}")
