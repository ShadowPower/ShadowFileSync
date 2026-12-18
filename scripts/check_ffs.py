"""Check read-only history import and XML interoperability with an installed FreeFileSync.

Both programs run on new data in a temporary directory. A usable desktop
session is required by the reference program, including for batch jobs.
"""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import sleep

parser = argparse.ArgumentParser()
parser.add_argument("reference", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync" + (".exe" if os.name == "nt" else "")))
parser.add_argument("--ids-on", type=Path, metavar="VOLUME",
                    help="Run only the two-writer file ID check in a new temporary folder on this volume")
args = parser.parse_args()


def run(program, *params, first=False):
    result = subprocess.run(
        [program.absolute(), *params], env=env, capture_output=True, timeout=90
    )
    if result.returncode and not (first and result.returncode == 1):
        raise RuntimeError((result.returncode, result.stdout, result.stderr))
    return result.stdout.decode(errors="replace")


def original_history(root):
    files = [path for path in root.iterdir() if path.name in (".sync.ffs_db", "sync.ffs_db")]
    assert len(files) == 1, files
    return hashlib.sha256(files[0].read_bytes()).digest()


def check_shared_ids(base):
    # Four files with identical size and timestamp, including identical data.
    # Track the actual file identities on both sides across alternating writers.
    left, right = base / "one", base / "two"
    for folder in (left, right):
        for sub in ("old", "new"):
            (folder / sub).mkdir(parents=True)
    contents = [b"aaaa", b"same", b"same", b"bbbb"]
    for i, data in enumerate(contents):
        file = left / "old" / str(i)
        file.write_bytes(data)
        os.utime(file, (1700000000, 1700000000))
    job = home / "ids.ffs_batch"
    run(args.bin, left, right, "--mode", "two-way", "--compare", "time",
        "--deletion", "permanent", "--export-ffs", job)
    run(args.reference, job, first=True)
    paths = ["old/" + str(i) for i in range(4)]
    ids = [[(folder / name).stat().st_ino for name in paths] for folder in (left, right)]
    for folder, values in zip((left, right), ids):
        assert all(values) and len(set(values)) == len(contents), (folder, "missing or repeated IDs", values)
    for step, (source, program) in enumerate([
            (left, args.bin), (right, args.reference),
            (right, args.bin), (left, args.reference)]):
        names = [("new/" if (step + i) % 2 else "old/") + f"v{step}-{3-i}" for i in range(4)]
        for old, new in zip(paths, names):
            (source / old).rename(source / new)
        if program == args.bin:
            result = run(program, job, "--portable-history", "true", "--apply")
            assert "已读取 FreeFileSync 历史" in result and "移动 4" in result, result
        else:
            run(program, job)
        for side, folder in enumerate((left, right)):
            assert not any((folder / name).exists() for name in paths), (side, step)
            for i, name in enumerate(names):
                assert (folder / name).read_bytes() == contents[i], (side, step, name)
                assert (folder / name).stat().st_ino == ids[side][i], (side, step, name, "copied")
        paths = names
    print("Passed: 16 same-stamp moves in both directions with both writers, original file IDs retained")


with TemporaryDirectory(prefix="sfs-migration-") as temp:
    home = Path(temp).resolve()
    env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_CACHE_HOME": str(home / "cache"),
    }
    if args.ids_on is not None:
        if os.name == "nt" and sys.version_info < (3, 12):
            parser.error("Python 3.12 or newer is required for 128-bit ReFS file IDs")
        env["SFS_DATA_DIR"] = str(home / "shadow-profile")
        with TemporaryDirectory(prefix="sfs-ids-", dir=args.ids_on.resolve(strict=True)) as directory:
            check_shared_ids(Path(directory))
        sys.exit(0)
    a, b = home / "A & B", home / "目标"
    a.mkdir()
    b.mkdir()
    cache = Path("docs") / ".cache"
    for root in [a, b]:
        (root / cache).mkdir(parents=True)
    (a / cache / "skip").write_bytes(b"not shared")
    (b / cache / "keep").write_bytes(b"not shared either")
    (a / "docs/照片.png").write_bytes(b"image")
    (a / "ReadMe.txt").write_bytes(b"case only")
    (a / "Photos").mkdir()
    (a / "Photos/first.JPG").write_bytes(b"picture")
    (a / "delete").write_bytes(b"old")
    (a / "edit").write_bytes(b"before")
    extra = []
    if os.name == "posix":
        (a / "dangling").symlink_to("../missing")
        extra = ["--direct-links", "true"]
    batch = home / "generated.ffs_batch"
    run(args.bin, a, b, "--mode", "two-way", "--deletion", "permanent",
        "--retry", "1", "--retry-delay", "1", "--workers", "2",
        *extra, "--export-ffs", batch)
    document = batch.read_bytes()
    # FreeFileSync can return a warning on the first run without a database.
    run(args.reference, batch, first=True)
    assert not (b / cache / "skip").exists()
    assert not (a / cache / "keep").exists()
    assert (b / "docs/照片.png").read_bytes() == b"image"
    assert (b / "delete").read_bytes() == b"old"
    assert (b / "edit").read_bytes() == b"before"
    before = [original_history(root) for root in (a, b)]
    (a / "docs/照片.png").rename(a / "docs/new.png")
    (b / "ReadMe.txt").rename(b / "README.txt")
    (a / "Photos").rename(a / "photos")
    (b / "Photos/first.JPG").write_bytes(b"edited on the other side")
    (a / "delete").unlink()
    (b / "edit").write_bytes(b"modified in B")
    if extra:
        assert os.readlink(b / "dangling") == "../missing"
        (a / "dangling").unlink()
    result = run(args.bin, batch, "--apply", "--verify")
    assert "已读取 FreeFileSync 历史" in result, result
    assert "移动 3" in result, result
    for root in [a, b]:
        assert "README.txt" in os.listdir(root)
        assert "photos" in os.listdir(root)
        assert (root / "README.txt").read_bytes() == b"case only"
        assert (root / "photos/first.JPG").read_bytes() == b"edited on the other side"
        assert not (root / "delete").exists()
        assert not (root / "docs/照片.png").exists()
        assert (root / "docs/new.png").read_bytes() == b"image"
        assert (root / "edit").read_bytes() == b"modified in B"
        assert not (root / "dangling").is_symlink()
    assert [original_history(root) for root in (a, b)] == before
    assert batch.read_bytes() == document
    repeat = run(args.bin, batch, "--summary")
    assert "计划 0 项" in repeat and "冲突 0" in repeat, repeat
    assert "已读取 FreeFileSync 历史" not in repeat
    print("Passed: exported batch, filters, database migration, edit, rename, nested case changes, deletion, clean recheck")

    # Keep the two copies independent. One matching side is sufficient,
    # but size minimum and maximum must be met by the same side.
    import xml.etree.ElementTree as ET

    def compare_filters(program, label):
        src, dst = home / (label + "-left"), home / (label + "-right")
        src.mkdir()
        dst.mkdir()
        for name, left, right in [
            ("left", b"333", b"1"), ("right", b"1", b"55555"),
            ("neither", b"1", b"666666"), ("q/z", b"4444", b"1"),
            ("q_z", b"4444", b"1"), ("absent", None, b"55555"),
            ("protected", None, b"666666"),
        ]:
            for root, data in [(src, left), (dst, right)]:
                if data is not None:
                    (root / name).parent.mkdir(exist_ok=True)
                    (root / name).write_bytes(data)
        cfg = home / (label + ".ffs_batch")
        run(args.bin, src, dst, "--mode", "mirror", "--compare", "size",
            "--deletion", "permanent", "--export-ffs", cfg)
        doc = ET.parse(cfg)
        rules = doc.find("Filter")
        rules.find("SizeMin").set("Unit", "Byte")
        rules.find("SizeMin").text = "3"
        ET.SubElement(rules.find("Exclude"), "Item").text = "q?z"
        local = ET.SubElement(doc.find("FolderPairs/Pair"), "Filter")
        for tag, value in [("Include", "*"), ("Exclude", "*.bak")]:
            ET.SubElement(ET.SubElement(local, tag), "Item").text = value
        ET.SubElement(local, "SizeMin", Unit="None").text = "0"
        ET.SubElement(local, "SizeMax", Unit="Byte").text = "5"
        ET.SubElement(local, "TimeSpan", Type="None").text = "0"
        doc.write(cfg, encoding="utf-8", xml_declaration=True)
        run(program, cfg, *(["--apply"] if program == args.bin else []), first=True)
        return {f.relative_to(dst).as_posix(): f.read_bytes() for f in dst.rglob("*")
                if f.is_file() and ".shadowfilesync" not in f.parts}

    expected = {"left": b"333", "right": b"1", "neither": b"666666",
                "q/z": b"4444", "q_z": b"1", "protected": b"666666"}
    for app, label in [(args.reference, "ffs"), (args.bin, "sfs")]:
        result = compare_filters(app, label)
        assert result == expected, (label, result)
    print("Passed: matching side, intersected size limits, ?, and filtered mirror deletions")

    # Exercise the exported masks in both applications. Test the original
    # layers separately so the exporter cannot hide an over-broad rewrite.
    for app, label in [(args.reference, "original"), (args.bin, "shadow")]:
        def apply_masks(file):
            run(app, file, *(["--apply"] if app == args.bin else []), first=True)

        def files_in(folder):
            return {p.relative_to(folder).as_posix() for p in folder.rglob("*")
                    if p.is_file() and ".shadowfilesync" not in p.parts}

        names = {"a中.txt", "b中.txt", "eé.txt", "ax.txt", "q_z", "q/z", "docs/b.txt", "other/docs/z"}
        for index, expr in enumerate(["/*", "*/*", "a?.txt|b???.txt|e??.txt|q?z", "*/docs/*"]):
            if index == 2 and not sys.platform.startswith("linux"):
                continue
            base = home / f"{label}-mask-{index}"
            src, dst = base / "left", base / "right"
            dst.mkdir(parents=True)
            for name in names:
                path = src / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"x")
            cfg = base / "mask.ffs_batch"
            run(args.bin, src, dst, "--mode", "mirror", "--deletion", "permanent",
                "--ffs-include", expr, "--export-ffs", cfg)
            apply_masks(cfg)
            expected = [names, names, {"b中.txt", "eé.txt", "ax.txt", "q_z"},
                        {"docs/b.txt", "other/docs/z"}][index]
            assert files_in(dst) == expected, (label, expr, files_in(dst))

        jobs = []
        for n, (directory, extension) in enumerate([("docs", "txt"), ("图片", "png")]):
            base = home / f"{label}-scoped-{n}"
            src, dst = base / "left", base / "right"
            dst.mkdir(parents=True)
            for name in [f"{directory}/root.{extension}", f"{directory}/dir.{extension}/child",
                         f"other/root.{extension}", f"{directory}/x.bak", f"{directory}/index.md", f"归档{n}/text.md"]:
                path = src / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"sample")
            (dst / "keep.txt").write_bytes(b"protected")
            cfg = base / "pair.ffs_batch"
            run(args.bin, src, dst, "--mode", "mirror", "--deletion", "permanent",
                "--ffs-include", f"*.{extension}|*.md", "--export-ffs", cfg)
            scoped = base / "scoped.ffs_batch"
            run(args.bin, cfg, "--ffs-include", f"{directory}/*|归档{n}/*", "--export-ffs", scoped)
            jobs.append(scoped)
        combined = home / f"{label}-combined.ffs_batch"
        run(args.bin, *jobs, "--merge", "--export-ffs", combined)
        apply_masks(combined)
        for n, (directory, extension) in enumerate([("docs", "txt"), ("图片", "png")]):
            files = files_in(jobs[n].parent / "right")
            assert files == {"keep.txt", f"{directory}/root.{extension}",
                             f"{directory}/dir.{extension}/child", f"{directory}/index.md", f"归档{n}/text.md"}, (label, files)
    print("Passed: FFS root wildcards, UTF-8 byte masks, scoped unions and merged folder rules")

    # Compare native Git rules directly with both readers of their XML.
    # An existing global FFS include must remain an independent condition.
    for app, label in [(args.bin, "native"), (args.reference, "original"), (args.bin, "roundtrip")]:
        base = home / f"git-{label}"
        src, dst = base / "left", base / "right"
        keep = {"docs/2024/keep~", "docs/2024/01/safe", "docs/left.004", "else/drop.001"}
        # Keep the mask test below the separate significant-difference warning threshold.
        common = {f"docs/same{i}.001" for i in range(96)}
        # Keep the parent present on both sides to isolate the file mask.
        common.add("docs/2024/33/sub/common")
        copies = {"docs/one.001", "docs/sub/two.002", "docs/2024/text.md",
                  "docs/dir.003/nested", "docs/sub/2024/file"}
        copies.update({"docs/55/file", "docs/55/folder/child", "docs/sub/55/data",
                       "docs/66/direct", "docs/sub/66/dir/leaf"})
        keep.update({"docs/file/55", "docs/path/66"})
        copies.update({"docs/data.007", "docs/88/34-a", "docs/88/甲/乙/34-b",
                       "docs/nest/88/x/34-dir/child", "docs/extra-567-name", "docs/x567/child"})
        keep.update({"docs/protected.006", "docs/88/other/43-keep", "docs/5/67"})
        ignored = {"docs/reject.004", "docs/2024/01/skip.002", "docs/2024/file~",
                   "docs/2024/._temp", "else/file.003", "else/2024/text.md"}
        ignored.update({"docs/data.006", "docs/88/甲/43-skip", "docs/5/67-new",
                        "docs/2024/33/70-text", "docs/2024/33/nested/71-file"})
        keep.update({"docs/2024/33/71-keep", "docs/2024/33/sub/70-keep"})
        stale = {"docs/old.003", "docs/2024/stale", "docs/88/34-old", "docs/88/sub/34-old",
                 "docs/test567-old", "docs/old.007"}
        copies.update({"docs/77/direct.801", "docs/77/sub/深/part.8023",
                       "docs/outer/77/more.801/nested", "docs/77/x-910-y/child",
                       "docs/77/#_1", "docs/77/!&.9"})
        ignored.update({"docs/77/sub/part.802", "docs/other.801",
                        "docs/77/more/#_2", "docs/77/sub/keep.8023~"})
        keep.update({"docs/other.8023", "docs/77/unrelated.8010"})
        stale.update({"docs/77/stale.801", "docs/77/sub/stale.8023"})
        copies.update({"docs/照片/sub/风景.JpG", "docs/图片/文件.jpg", "docs/a.TxT",
                       "docs/目录.TXT/child", "docs/.yarn/子目录/save.001"})
        ignored.update({"docs/其他/文件.JPG", "docs/照片/备份/文件.jpg", "docs/a.txt1", "docs/缓存/文件.001"})
        stale.update({"docs/图片/old.JPG", "docs/old.tXt"})
        keep.update({"docs/照片/备份/保留.JPG", "docs/other.jpg"})
        for root, names in [(src, copies | ignored | common), (dst, keep | common | stale)]:
            for name in names:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"data")
        options = [src, dst, "--mode", "mirror", "--deletion", "permanent",
                   "--ffs-include", "docs/", "--include", "*.00[1-37]", "--include", "**/2024/",
                   "--include", "**/55/*", "--include", "**/66/**/*",
                   "--include", "**/88/**/34*", "--include", "*567*",
                   "--include", "**/77/**/**/*.80{1,23}", "--include", "**/77/**/*910*/",
                   "--include", r"\#[-_.]1", "--include", r"\!&.[[:digit:]]",
                   "--include", "**/{图片,照片}/**/*.[Jj][Pp][Gg]", "--include", "*.[Tt][Xx][Tt]",
                   "--exclude", "缓存/", "--exclude", "备份/",
                   "--exclude", "**/33/**/7[01]*", "--exclude", "*~", "--exclude", "._*", "--exclude", "01/"]
        if label == "native":
            run(app, *options, "--apply")
        else:
            cfg = base / "converted.ffs_batch"
            run(args.bin, *options, "--export-ffs", cfg)
            run(app, cfg, *(["--apply"] if app == args.bin else []), first=True)
        actual = files_in(dst)
        assert actual == keep | common | copies, (label, actual ^ (keep | common | copies))
    print("Passed: Git classes, Chinese alternatives, paired cases, Chinese exclusions and FFS include intersection")

    # The preset also contains Cache/. FFS ignores case even on Linux,
    # so a nested lowercase cache directory remains a documented difference.
    for app, label in [(args.bin, "native"), (args.reference, "original"), (args.bin, "roundtrip")]:
        base = home / f"preset-{label}"
        src, dst = base / "left", base / "right"
        dst.mkdir(parents=True)
        for name in [".yarn/cache/root", "docs/.yarn/cache/sub", "docs/Cache/skip", "docs/keep"]:
            path = src / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"data")
        options = [src, dst, "--mode", "mirror", "--deletion", "permanent", "--exclude-caches"]
        if label == "native":
            run(app, *options, "--apply")
            assert files_in(dst) == {"docs/keep", "docs/.yarn/cache/sub"}
        else:
            cfg = base / "presets.ffs_batch"
            message = run(args.bin, *options, "--export-ffs", cfg)
            assert "预设排除规则中的大小写" in message
            xml = cfg.read_text(encoding="utf-8").replace(chr(92), "/")
            assert ".yarn/cache/" in xml and "*/.yarn/cache/" not in xml
            run(app, cfg, *(["--apply"] if app == args.bin else []), first=True)
            assert files_in(dst) == {"docs/keep"}, (label, files_in(dst))
    print("Passed: root-relative preset export and warning for FFS case-insensitive exclusions")

    # A whole directory removed by FFS 14.13 goes through
    # removeFolderIfExistsRecursion, including children hidden by filters.
    # Use a direct FFS mask here, independent of Git rule translation.
    for app, label in [(args.bin, "shadow"), (args.reference, "original")]:
        base = home / f"directory-deletion-{label}"
        src, dst = base / "left", base / "right"
        src.mkdir(parents=True)
        for root in (src, dst):
            root.mkdir(exist_ok=True)
            for i in range(6):
                (root / str(i)).write_bytes(b"common")
        child = dst / "orphan/keep.tmp"
        child.parent.mkdir()
        child.write_bytes(b"excluded")
        (child.parent / "stale").write_bytes(b"old")
        cfg = base / "parent.ffs_batch"
        run(args.bin, src, dst, "--mode", "mirror", "--deletion", "permanent",
            "--ffs-exclude", "*.tmp", "--export-ffs", cfg)
        run(app, cfg, *(["--apply"] if app == args.bin else []), first=True)
        assert not (child.parent / "stale").exists()
        if app == args.bin:
            assert child.read_bytes() == b"excluded"
        else:
            assert not child.parent.exists()
    print("Passed: excluded child retained locally and recursive parent removal confirmed in FreeFileSync 14.13")

    # Each pair has two unrelated includes. Merging different globals
    # forces the exported pair filters to represent both requirements.
    # Run the same original two layers independently as a behavioral oracle.
    samples = {
        "images/a.png", "images/c.txt", "images/.png", "images/b.png/child",
        "dir/images/test.png", "dir/images/video.png/sub/file",
        "dir/images/dir/img.png", "dir/img.png/images/keep.txt",
        "dir/img.png/images2/skip.txt", "images.txt", "images/q/a.gif",
        "nested/images/report.png", "nested/summary.png", "a.png/stale",
        "abc.csv", "folder/abc.csv/child",
        "aabbc.csv", "ac.csv", "abc.txt", "root/abc.csv", "a1/filebc.csv",
        "docs/data.txt", "docs/more/data.txt", "old/docs/data.txt",
        "dir/docs/more/data.txt", "dir/other/file.txt", "notdocs/foo.txt",
    }
    # A Cartesian product would exceed the export budget, but only a few
    # subtrees overlap. Exercise both parent orders and mixed case.
    roots = [f"archive/{i:04}/" for i in range(150)]
    first_list = "|".join([*roots, "IMAGES/", "dir/docs/data.txt:", "dir/docs/more/data.txt:"])
    second_list = "|".join([*(f"{p}item:" for p in roots[100:]), "images/*.png:", "dir/docs/"])
    # Filtering an existing file-only list creates no new alternatives.
    # Keep over 4096 matching literals, including inherited folder matches.
    explicit_files = "|".join([*(f"x{i}:" for i in range(4200)),
                               *(f"images/common-{i}.png:" for i in range(30)),
                               "images/a.png:", "images/delete.png:", "other/safe.png:",
                               "images/b.png/child:", "dir/docs/data.txt:"])
    patterns = [("*.png", "*/images/?*"), ("a?*:", "*bc.csv:"),
                ("/*/docs/*", "*/d?ta.txt:"), (first_list, second_list),
                ("x*:|images/*.png:|*/docs/", explicit_files)]
    results = {}
    for app, label, combine in [(args.reference, "separate", False),
                                (args.reference, "merged", True), (args.bin, "shadow", True)]:
        jobs = []
        for n, (first, second) in enumerate(patterns):
            base = home / f"products-{label}-{n}"
            src, dst = base / "left", base / "right"
            # Give the reference a common baseline so its unrelated-folder
            # warning does not cancel the batch before any filter is applied.
            common = {f"images/common-{i}.png" for i in range(30)}
            common.update(f"a{i}bc.csv" for i in range(10, 25))
            common.update(f"x{i}/docs/data.txt" for i in range(5))
            stale = {"images/delete.png", "other/safe.png", "a0bc.csv", "abc.csv.bak",
                     "dir/docs/data.txt", "docs/dXta.txt"}
            for folder, names in [(src, samples | common), (dst, stale | common)]:
                for name in names:
                    path = folder / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(b"sample")
            cfg = base / "job.ffs_batch"
            run(args.bin, src, dst, "--mode", "mirror", "--deletion", "permanent",
                "--ffs-include", first, "--export-ffs", cfg)
            pair = base / "pair.ffs_batch"
            run(args.bin, cfg, "--ffs-include", second, "--export-ffs", pair)
            jobs.append(pair)
        if combine:
            combined = home / f"product-{label}.ffs_batch"
            run(args.bin, *jobs, "--merge", "--export-ffs", combined)
            run(app, combined, *(["--apply"] if app == args.bin else []), first=True)
        else:
            for job in jobs:
                run(app, job, first=True)
        results[label] = [files_in(job.parent / "right") for job in jobs]
    expected = results["separate"]
    assert "images/delete.png" not in expected[0] and "other/safe.png" in expected[0]
    assert "dir/img.png/images/keep.txt" in expected[0] and "images/b.png/child" in expected[0]
    assert "abc.csv" in expected[1] and "a0bc.csv" not in expected[1]
    assert "dir/docs/more/data.txt" in expected[2] and "docs/more/data.txt" not in expected[2]
    assert "images/a.png" in expected[3] and "images/b.png/child" not in expected[3]
    assert "images/delete.png" not in expected[3] and "dir/docs/data.txt" not in expected[3]
    assert "dir/docs/more/data.txt" in expected[3]
    assert "images/c.txt" not in expected[3] and "docs/dXta.txt" in expected[3]
    assert "images/a.png" in expected[4] and "images/b.png/child" not in expected[4]
    assert "images/delete.png" not in expected[4] and "other/safe.png" in expected[4]
    assert "dir/docs/data.txt" not in expected[4]
    for label in ("merged", "shadow"):
        assert results[label] == expected, (label, results[label], expected)
    print("Passed: merged wildcard intersections match separate FFS jobs, including mirror deletions")

    # significantDifferenceDetected compares logical rows per pair.
    # Test the exact 50% boundary, one row above it, and Ignore.
    for label, program in [("reference", args.reference), ("shadow", args.bin)]:
        for same, ignore, code in [(10, False, 0), (9, False, 3), (9, True, 1)]:
            base = home / f"difference-{label}-{same}-{ignore}"
            left, right = base / "left", base / "right"
            for folder in (left, right):
                folder.mkdir(parents=True)
                for n in range(same):
                    (folder / f"equal-{n}").write_bytes(b"same")
                for n in range(5):
                    (folder / f"{folder.name}-{n}").write_bytes(b"test")
            cfg = base / "difference.ffs_batch"
            run(args.bin, left, right, "--mode", "mirror", "--deletion", "permanent",
                "--continue-on-error", str(ignore).lower(), "--export-ffs", cfg)
            command = [program.absolute(), cfg]
            if program == args.bin:
                command += ["--apply", "--ffs-exit-codes"]
            result = subprocess.run(command, env=env, capture_output=True, timeout=90)
            assert result.returncode == code, (label, same, ignore, result)
            for n in range(5):
                assert (right / f"right-{n}").exists() == (code == 3)
                assert (right / f"left-{n}").exists() == (code != 3)
    print("Passed: FFS significant-difference threshold, cancellation before writes and Ignore exit codes")

    if os.name == "posix":
        for program, label in [(args.reference, "ffs"), (args.bin, "sfs")]:
            left, right = home / (label + "-space-a"), home / (label + "-space-b")
            left.mkdir()
            right.mkdir()
            (left / " File.txt ").write_bytes(b"same")
            old = right / "file.txt"
            old.write_bytes(b"same")
            ino = old.stat().st_ino
            cfg = home / (label + "-space.ffs_batch")
            run(args.bin, left, right, "--mode", "mirror", "--compare", "content",
                "--deletion", "permanent", "--export-ffs", cfg)
            run(program, cfg, *(["--apply"] if program == args.bin else []), first=True)
            assert not old.exists() and (right / " File.txt ").stat().st_ino == ino, label
        print("Passed: whitespace and case differences rename without copying")
        # A timestamp-only pair of links may be equal even when the link
        # text differs. Size and Content must inspect the actual link text.
        for variant in ("time", "size", "content"):
            for program, label in [(args.reference, "ffs"), (args.bin, "sfs")]:
                prefix = f"{label}-link-{variant}"
                left, right = home / (prefix + "-a"), home / (prefix + "-b")
                left.mkdir()
                right.mkdir()
                for leaf, delta in [("same", 0), ("older", 120)]:
                    for folder, target, sec in [(left, "missing-A", 1700000000),
                                                (right, "missing-B", 1700000000 - delta)]:
                        link = folder / leaf
                        link.symlink_to(target)
                        os.utime(link, (sec, sec), follow_symlinks=False)
                cfg = home / (prefix + ".ffs_batch")
                run(args.bin, left, right, "--mode", "mirror", "--compare", variant,
                    "--direct-links", "true", "--deletion", "permanent", "--export-ffs", cfg)
                run(program, cfg, *(["--apply"] if program == args.bin else []), first=True)
                expected = "missing-B" if variant == "time" else "missing-A"
                assert os.readlink(right / "same") == expected, (prefix, "same")
                assert os.readlink(right / "older") == "missing-A", (prefix, "older")
                assert (right / "older").lstat().st_mtime == 1700000000, prefix
        print("Passed: direct symlink comparison in all three modes and link timestamps")

        for program, label in [(args.reference, "ffs"), (args.bin, "sfs")]:
            base = home / (label + "-follow")
            left, right, outside = (base / n for n in ("left", "right", "outside"))
            for folder in (left, right, outside, outside / "folder", outside / "drop",
                           outside / "edit", left / "edit"):
                folder.mkdir(parents=True)
            (outside / "file").write_bytes(b"source")
            (outside / "folder/nested").write_bytes(b"tree")
            (outside / "overwrite").write_bytes(b"old")
            (outside / "drop/child").write_bytes(b"safe")
            (outside / "keep").write_bytes(b"safe")
            (outside / "edit/existing").write_bytes(b"first")
            (left / "alias").symlink_to("../outside/file")
            (left / "folder").symlink_to("../outside/folder")
            (left / "overwrite").write_bytes(b"new")
            (left / "edit/existing").write_bytes(b"other")
            (left / "edit/added").write_bytes(b"added")
            (left / "ignored").symlink_to("broken")
            (right / "ignored").write_bytes(b"protected")
            for name in ("overwrite", "drop", "keep", "edit"):
                (right / name).symlink_to("../outside/" + name)
            cfg = base / "follow.ffs_batch"
            run(args.bin, left, right, "--mode", "mirror", "--compare", "content",
                "--links", "follow", "--deletion", "permanent", "--export-ffs", cfg)
            doc = ET.parse(cfg)
            assert doc.findtext("Compare/Symlinks") == "Follow"
            ET.SubElement(doc.find("Filter/Exclude"), "Item").text = "ignored"
            doc.write(cfg, encoding="utf-8", xml_declaration=True)
            params = ["--apply", "--allow-external-links", "--verify"] if program == args.bin else []
            run(program, cfg, *params, first=True)
            assert not (right / "alias").is_symlink()
            assert not (right / "folder").is_symlink()
            assert (right / "alias").read_bytes() == b"source"
            assert (right / "folder/nested").read_bytes() == b"tree"
            assert (right / "ignored").read_bytes() == b"protected"
            assert os.readlink(right / "overwrite") == "../outside/overwrite"
            assert (outside / "overwrite").read_bytes() == b"new"
            assert os.readlink(right / "edit") == "../outside/edit"
            assert (outside / "edit/existing").read_bytes() == b"other"
            assert (outside / "edit/added").read_bytes() == b"added"
            for name in ("drop", "keep"):
                assert not os.path.lexists(right / name)
            assert (outside / "drop/child").read_bytes() == b"safe"
            assert (outside / "keep").read_bytes() == b"safe"
            repeat = run(args.bin, cfg, "--summary", "--allow-external-links")
            assert "计划 0 项" in repeat and "冲突 0" in repeat, repeat
        print("Passed: Follow reads, file and folder updates, unlink, excluded dangling link and clean recheck")

        for program, label in [(args.reference, "ffs"), (args.bin, "sfs")]:
            base = home / (label + "-broken")
            left, right = base / "left", base / "right"
            left.mkdir(parents=True)
            right.mkdir()
            (left / "alias").symlink_to("missing")
            (right / "alias").write_bytes(b"protected")
            (left / "independent").write_bytes(b"new")
            cfg = base / "broken.ffs_batch"
            run(args.bin, left, right, "--mode", "mirror", "--compare", "content",
                "--links", "follow", "--continue-on-error", "true",
                "--deletion", "permanent", "--export-ffs", cfg)
            params = ["--apply", "--ffs-exit-codes"] if program == args.bin else []
            result = subprocess.run([program.absolute(), cfg, *params],
                                    env=env, capture_output=True, timeout=90)
            assert result.returncode == 2, (label, result)
            assert (right / "alias").read_bytes() == b"protected"
            assert (right / "independent").read_bytes() == b"new"
        print("Passed: unfiltered dangling link with Ignore protects its peer and allows independent copies")

    # Alternate writers. Deleting an older file and modifying a newer one
    # distinguishes valid baselines from first-run comparisons in either app.
    for variant in ("time", "content", "size"):
        base = home / ("portable-" + variant)
        left, right = base / "one", base / "two"
        (left / "相册").mkdir(parents=True)
        right.mkdir()
        (left / "相册/first").write_bytes(b"first")
        (left / "相册/second").write_bytes(b"second")
        (left / "edit").write_bytes(b"old")
        (left / "empty").mkdir()
        if os.name == "posix":
            (left / "alias").symlink_to("missing")
        job = base / "portable.ffs_batch"
        run(args.bin, left, right, "--mode", "two-way", "--compare", variant,
            "--deletion", "permanent", "--links", "direct", "--export-ffs", job)
        options = [job, "--portable-history", "true", "--apply"]
        run(args.bin, *options)
        before = [original_history(root) for root in (left, right)]
        if variant == "content":
            prefix = b"ShadowFileSync/Hash/v1\0"
            db = next(left.glob("*ffs_db")).read_bytes()
            start = db.index(prefix)
            original_table = db[start:start + len(prefix) + 16]
        run(args.bin, *options)
        assert before == [original_history(root) for root in (left, right)]
        (right / "相册/first").unlink()
        (right / "edit").write_bytes(b"from reference")
        (right / "from-ffs").write_bytes(b"copy")
        if os.name == "posix":
            (right / "alias").unlink()
        run(args.reference, job)
        for folder in (left, right):
            assert not (folder / "相册/first").exists(), variant
            assert (folder / "edit").read_bytes() == b"from reference", variant
            assert not os.path.lexists(folder / "alias"), variant
        (left / "from-ffs").unlink()
        result = run(args.bin, *options)
        assert "已读取 FreeFileSync 历史" in result, result
        assert not (right / "from-ffs").exists(), variant
        if variant == "content":
            db = next(left.glob("*ffs_db")).read_bytes()
            assert original_table not in db and db.count(prefix) == 1
        (left / "相册/second").unlink()
        run(args.reference, job)
        assert not (right / "相册/second").exists(), variant
    print("Passed: alternating paired history writers, all comparison modes, nested paths and link deletion")

    check_shared_ids(home / "matching-ids")

    # BatchStatusHandler logs conflicts as warnings when Ignore is enabled.
    # Compare actual results and exit codes with separate histories.
    for label, program in [("reference", args.reference), ("shadow", args.bin)]:
        left, right = home / f"conflict-{label}-l", home / f"conflict-{label}-r"
        left.mkdir()
        right.mkdir()
        job = home / f"conflict-{label}.ffs_batch"
        (left / "both").write_bytes(b"initial")
        run(args.bin, left, right, "--mode", "two-way", "--compare", "content",
            "--deletion", "permanent", "--continue-on-error", "true", "--export-ffs", job)
        run(args.reference, job, first=True)
        assert (right / "both").read_bytes() == b"initial"
        (left / "both").write_bytes(b"local revision")
        (right / "both").write_bytes(b"different remote revision")
        (left / "independent").write_bytes(b"copy")
        command = [program.absolute(), job]
        if program == args.bin:
            command += ["--apply", "--ffs-exit-codes", "--portable-history", "true"]
        result = subprocess.run(command, env=env, capture_output=True, timeout=90)
        assert result.returncode == 1, (label, result)
        assert (left / "both").read_bytes() == b"local revision"
        assert (right / "both").read_bytes() == b"different remote revision"
        assert (right / "independent").read_bytes() == b"copy"
    print("Passed: both applications return a warning and commit only independent changes on conflict")

    # A dual rename within a directory is one conflict. Across directories
    # the two arrivals are independent. Check what survives a database write.
    for label, program in [("reference", args.reference), ("shadow", args.bin)]:
        left, right = home / f"dual-{label}-l", home / f"dual-{label}-r"
        for folder in (left, right):
            for sub in ("a", "b"):
                (folder / sub).mkdir(parents=True)
        job = home / f"dual-{label}.ffs_batch"
        for name in ("same", "apart"):
            (left / name).write_bytes(b"identical")
            os.utime(left / name, (1700000000, 1700000000))
        run(args.bin, left, right, "--mode", "two-way", "--compare", "time",
            "--deletion", "permanent", "--continue-on-error", "true", "--export-ffs", job)
        run(args.reference, job, first=True)
        (left / "same").rename(left / "one")
        (right / "same").rename(right / "two")
        (left / "apart").rename(left / "a/first")
        (right / "apart").rename(right / "b/second")
        command = [program.absolute(), job]
        if program == args.bin:
            command += ["--apply", "--ffs-exit-codes", "--portable-history", "true"]
        for attempt, expected in enumerate((1, 0)):
            result = subprocess.run(command, env=env, capture_output=True, timeout=90)
            assert result.returncode == expected, (label, attempt, result)
            for folder, own, peer in [(left, "one", "two"), (right, "two", "one")]:
                for name in (own, "a/first", "b/second"):
                    assert (folder / name).read_bytes() == b"identical", (label, attempt, folder, name)
                assert (folder / peer).exists() == bool(attempt), (label, attempt, folder)
    print("Passed: concurrent renames, different directories and next sync after a skipped conflict")

    # FFS waits for a change in the pair before applying a new limit.
    # The two writers use separate stores with different naming conventions.
    for style in ("folder", "file"):
        stores = []
        for label, program in [("reference", args.reference), ("shadow", args.bin)]:
            base = home / f"retention-{style}-{label}"
            src, dst, vault = [base / n for n in ("source", "dest", "versions")]
            for folder in [src, dst, vault]:
                folder.mkdir(parents=True)
            opts = (src, dst, "--mode", "mirror", "--versions-dir", vault,
                    "--version-style", style)
            jobs = [base / f"{limit}.ffs_batch" for limit in (0, 1)]
            for limit, job in enumerate(jobs):
                run(args.bin, *opts, "--keep-max", str(limit), "--export-ffs", job)
            stores.append((program, dst, vault, jobs))
        for revision in ("first", "second"):
            for program, dst, vault, jobs in stores:
                (dst / "nested").mkdir(exist_ok=True)
                (dst / "nested/data.txt").write_text(revision)
                run(program, jobs[0], *(["--apply"] if program == args.bin else []), first=True)
                assert not (dst / "nested/data.txt").exists()
            if revision == "first":
                sleep(1.1)  # FFS archive timestamps have whole-second precision.
        for program, dst, vault, jobs in stores:
            versions = [p for p in vault.rglob("*.txt") if p.is_file()]
            assert sorted(p.read_text() for p in versions) == ["first", "second"], versions
            expired = next(p for p in versions if p.read_text() == "first")
            run(program, jobs[1], *(["--apply"] if program == args.bin else []), first=True)
            assert expired.exists(), (program, style)
            (dst.parent / "source/new").write_text("trigger")
            run(program, jobs[1], *(["--apply"] if program == args.bin else []))
            assert (dst / "new").read_text() == "trigger"
            assert [p.read_text() for p in vault.rglob("*.txt")] == ["second"], (program, style)
            if style == "folder":
                assert not expired.parent.parent.exists(), (program, expired)
            assert vault.is_dir()
    print("Passed: both writers defer retention until the next change and remove empty timestamp folders")
