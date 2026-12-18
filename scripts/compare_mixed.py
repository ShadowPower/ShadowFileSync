"""Alternate two builds on a mix of tiny and large files. Verify outside the timed region."""
from argparse import ArgumentParser
from hashlib import file_digest
import os
from pathlib import Path
from statistics import median
from subprocess import run
from tempfile import TemporaryDirectory
from time import perf_counter

parser = ArgumentParser()
parser.add_argument("previous", type=Path)
parser.add_argument("source_disk", type=Path)
parser.add_argument("target_disk", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--pairs", type=int, default=256)
parser.add_argument("--rounds", type=int, default=5)
parser.add_argument("--small", action="store_true",
                    help="Only 4 KiB files plus 0–7 bytes, with four workers and task logs")
args = parser.parse_args()
if min(args.pairs, args.rounds) < 1:
    parser.error("pairs and rounds must be positive")


def digest(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").digest()


with TemporaryDirectory(dir=args.source_disk) as source:
    root = Path(source).resolve()
    env = {**os.environ, "XDG_DATA_HOME": str(root / "state")}
    folder = root / "src"
    folder.mkdir()
    files = {}
    for n in range(2 * args.pairs):
        path = folder / f"test-{n:06}.dat"
        size = 4096 + n % 8 if args.small else (4 if n % 2 == 0 else 320) * 1024
        path.write_bytes(os.urandom(size))
        files[path.name] = digest(path)
    options = ["--workers", "4", "--json", "--task-log"] if args.small else ["--summary"]
    builds = [("previous", args.previous), ("current", args.bin)]
    times = {label: [] for label, _ in builds}
    for i in range(args.rounds + 1):
        for label, program in builds:
            with TemporaryDirectory(dir=args.target_disk) as target:
                start = perf_counter()
                run([program.absolute(), folder, Path(target).absolute(), "--mode", "mirror",
                     *options, "--apply"], capture_output=True, check=True, env=env, timeout=120)
                elapsed = 1000 * (perf_counter() - start)
                assert {p.name: digest(p) for p in Path(target).glob("*.dat")} == files
                if i:
                    times[label].append(elapsed)
        builds.reverse()
    sizes = "4 KiB plus 0–7 bytes" if args.small else "alternating 4 KiB and 320 KiB"
    print(f"{len(files)} files, {sizes}, SHA-256 passed")
    for name, values in times.items():
        print(name, f"median {median(values):.2f} ms", *(round(v, 2) for v in values))
