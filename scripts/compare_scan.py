"""Compare two builds on flat and nested trees, then verify small-file copies.

python3 scripts/compare_scan.py /path/to/baseline target/release/shadowfilesync --disk /tmp
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter


def populate(roots, count, size, nested):
    expected = {}
    for i in range(count):
        folder = Path(f"packages/{i // 1000:04}/src/{i // 80:05}") if nested else Path()
        rel = folder / f"test_file_{i:08}.bin"
        data = os.urandom(size)
        for root in roots:
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            os.utime(path, (1700000000, 1700000000))
        if len(roots) == 1:
            expected[rel] = hashlib.sha256(data).digest()
    return expected


def measure(label, source, dest, options, expected=None):
    samples = [[], []]
    copying = expected is not None
    entries = sum(1 for _ in source.rglob("*"))
    for trial in range(args.rounds + 1):
        for index in (trial % 2, 1 - trial % 2):
            target = dest / f"out-{trial}-{index}" if copying else dest
            if copying:
                target.mkdir()
            cmd = [args.before if index == 0 else args.after, source, target, "--mode", "mirror",
                   "--json", "--summary", "--retry", "0", *options]
            start = perf_counter()
            result = subprocess.check_output(cmd, env=env, timeout=300)
            elapsed = 1000 * (perf_counter() - start)
            report = json.loads(result)
            assert report["syncResult"] == "success" and report["conflicts"] == 0, report
            assert report["comparedItems"] == entries and report["plannedDeletes"] == 0, report
            if copying:
                assert report["processedItems"] == entries and not report["preview"], report
                actual = {p.relative_to(target): hashlib.sha256(p.read_bytes()).digest()
                          for p in target.rglob("*") if p.is_file()}
                # The persistent lock is private to this scratch directory.
                actual.pop(Path(".shadowfilesync/writer.lock"), None)
                assert actual == expected, label
                if "--verify" in options:
                    assert report["verifiedBytes"] == args.copies * 2048, report
                shutil.rmtree(target)
            else:
                assert report["preview"] and report["totalItems"] == 0, report
                if "--compare" in options:
                    assert report["hashBytes"] == 2 * args.files * 32, report
            if trial:
                samples[index].append(elapsed)
    before, after = map(median, samples)
    print(f"{label:23} {before:8.2f} -> {after:8.2f} ms  {(after / before - 1):+6.1%}", flush=True)


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("before", type=Path)
parser.add_argument("after", type=Path)
parser.add_argument("--disk", type=Path, help="Parent directory for the temporary test trees")
parser.add_argument("--files", type=int, default=40000)
parser.add_argument("--copies", type=int, default=4000)
parser.add_argument("--rounds", type=int, default=7)
args = parser.parse_args()
if min(args.files, args.copies, args.rounds) < 1:
    parser.error("files, copies and rounds must be positive")

with TemporaryDirectory(prefix="sfs-scan-", dir=args.disk) as folder:
    home = Path(folder).resolve()
    env = {k: v for k, v in os.environ.items() if not k.startswith("SFS_")}
    env.update(HOME=str(home), SFS_DATA_DIR=str(home / "app"), XDG_DATA_HOME=str(home / "data"),
               XDG_CONFIG_HOME=str(home / "config"), XDG_CACHE_HOME=str(home / "cache"))
    print(f"Median elapsed time after warmup, {args.rounds} rounds, {args.files} files per side")
    for layout in ("flat", "nested"):
        left, right = home / layout / "left", home / layout / "right"
        populate([left, right], args.files, 32, layout == "nested")
        measure(layout + " metadata", left, right, [])
        measure(layout + " content", left, right, ["--compare", "content"])
        measure(layout + " byte comparison", left, right, ["--compare", "content", "--exact-content", "true"])
    source = home / "input"
    copies = populate([source], args.copies, 2048, True)
    print(f"{args.copies} files of 2 KiB, SHA-256 checked outside the timed interval")
    for verify in (False, True):
        with TemporaryDirectory(dir=home) as dest:
            measure("copy and verify" if verify else "copy", source, Path(dest),
                    ["--apply", "--verify"] if verify else ["--apply"], copies)
