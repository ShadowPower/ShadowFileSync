"""Compare two installed batch executables on identical, isolated local jobs.

The reference executable must be able to start in a desktop session.
Both tools measure launch-to-exit, including logging, with warm caches.
"""
import argparse
import hashlib
import os
from pathlib import Path
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter
from xml.sax.saxutils import escape

parser = argparse.ArgumentParser()
parser.add_argument("reference", type=Path)
parser.add_argument("source_disk", type=Path)
parser.add_argument("target_disk", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--files", type=int, default=4000)
parser.add_argument("--size-kib", type=int, default=1)
parser.add_argument("--alternate-kib", type=int, help="Size of every second file in KiB")
parser.add_argument("--rounds", type=int, default=5)
args = parser.parse_args()
if min(args.files, args.size_kib, args.rounds) < 1 or (args.alternate_kib is not None and args.alternate_kib < 1):
    parser.error("files, size and rounds must be positive")


def write_job(path, left, right, method):
    path.write_text(f'''<?xml version="1.0" encoding="utf-8"?>
<FreeFileSync XmlType="BATCH" XmlFormat="23">
<Notes/>
<Compare><Variant>{method}</Variant><Symlinks>Exclude</Symlinks><IgnoreTimeShift/></Compare>
<Synchronize><Differences LeftOnly="right" LeftNewer="right" RightNewer="right" RightOnly="right"/>
<DeletionPolicy>Permanent</DeletionPolicy><VersioningFolder Style="Replace"/></Synchronize>
<Filter><Include><Item>*</Item></Include><Exclude/><TimeSpan Type="None">0</TimeSpan>
<SizeMin Unit="None">0</SizeMin><SizeMax Unit="None">0</SizeMax></Filter>
<FolderPairs><Pair><Left>{escape(str(left))}</Left><Right>{escape(str(right))}</Right></Pair></FolderPairs>
<Errors Ignore="false" Retry="0" Delay="5"/><PostSyncCommand Condition="Completion"/>
<LogFolder/><EmailNotification Condition="Always"/><GridViewType>Difference</GridViewType>
<Batch><ProgressDialog Minimized="true" AutoClose="true"/><ErrorDialog>Cancel</ErrorDialog>
<PostSyncAction>None</PostSyncAction></Batch></FreeFileSync>
''', encoding="utf8")


def checksum(path):
    with path.open("rb") as reader:
        return hashlib.file_digest(reader, "sha256").digest()


def run(name, program):
    start = perf_counter()
    result = subprocess.run(program, capture_output=True, env=env, timeout=120)
    elapsed = perf_counter() - start
    if result.returncode != 0:
        raise RuntimeError((program, result.stdout.decode(errors="replace"), result.stderr.decode(errors="replace")))
    if iteration > 0:
        records.setdefault(name, []).append(1000 * elapsed)


with TemporaryDirectory(dir=args.source_disk) as a, TemporaryDirectory(dir=args.target_disk) as b:
    home = Path(a).absolute()
    env = {**os.environ, "HOME": str(home), "XDG_DATA_HOME": str(home / "state"),
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_CACHE_HOME": str(home / "cache")}
    job = home / "comparison.ffs_batch"
    source = home / "source"
    source.mkdir()
    expected = {}
    for i in range(args.files):
        size = args.alternate_kib if i % 2 and args.alternate_kib else args.size_kib
        block = os.urandom(size * 1024 + i % 8)
        path = source / f"sample-{i:05}.dat"
        path.write_bytes(block)
        expected[path.name] = hashlib.sha256(block).digest()
    records = {}
    programs = [
        ("FreeFileSync", [args.reference.absolute(), job]),
        ("ShadowFileSync", [args.bin.absolute(), "--job", job, "--apply", "--summary", "--task-log"]),
    ]
    for iteration in range(args.rounds + 1):
        for label, command in programs:
            with TemporaryDirectory(dir=b) as folder:
                dest = Path(folder).absolute()
                write_job(job, source, dest, "TimeAndSize")
                run(label + "/copy", command)
                assert {p.name: checksum(p) for p in dest.glob("*.dat")} == expected
                write_job(job, source, dest, "Content")
                run(label + "/content", command)
                assert {p.name: checksum(p) for p in dest.glob("*.dat")} == expected
        programs.reverse()
    sizes = f"{args.size_kib}/{args.alternate_kib}" if args.alternate_kib else args.size_kib
    print(f"{args.files} × {sizes} KiB, {args.rounds} rounds after warmup, SHA-256 passed")
    for key, samples in records.items():
        print(f"{key:26} median {median(samples):9.2f} ms   samples", *(round(x, 2) for x in samples))
