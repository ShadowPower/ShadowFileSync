"""Alternate two builds on repeated, same-volume folder pairs. No writes outside temporary data."""
import argparse
import json
import os
from pathlib import Path
from statistics import median
from subprocess import check_output
from tempfile import TemporaryDirectory
from time import perf_counter

parser = argparse.ArgumentParser()
parser.add_argument("before", type=Path)
parser.add_argument("after", type=Path)
parser.add_argument("--pairs", type=int, default=100)
parser.add_argument("--runs", type=int, default=11)
args = parser.parse_args()

with TemporaryDirectory(prefix="sfs-pairs-") as tmp:
    home = Path(tmp)
    env = {**os.environ, "HOME": tmp, "XDG_DATA_HOME": str(home / "data")}
    job = home / "pairs.json"
    pairs = []
    for i in range(args.pairs):
        left, right = home / f"left-{i}", home / f"right-{i}"
        left.mkdir()
        right.mkdir()
        (left / "note").write_bytes(b"x" * 4096)
        pairs.append({"left": str(left), "right": str(right)})
    job.write_text(json.dumps({"mode": "mirror", "pairs": pairs}))
    times = [[], []]
    for trial in range(args.runs + 1):
        for i in (trial % 2, 1 - trial % 2):
            binary = [args.before, args.after][i]
            start = perf_counter()
            output = check_output([binary, job, "--json", "--summary"], env=env)
            elapsed = (perf_counter() - start) * 1000
            report = json.loads(output)
            assert report["preview"] and report["totalItems"] == args.pairs
            assert report["totalBytes"] == args.pairs * 4096
            if trial:
                times[i].append(elapsed)
    print(f"{args.pairs} pairs, {args.runs} runs, median ms: {median(times[0]):.2f} -> {median(times[1]):.2f}")
