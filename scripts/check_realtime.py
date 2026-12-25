"""Exercise waiting for offline roots and safe rebinding in an isolated mirror."""
import argparse
import os
from pathlib import Path
import select
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
args = parser.parse_args()
if os.name != "posix":
    parser.error("This check uses POSIX signals")


def expect(child, message):
    end = monotonic() + 10
    buf = b""
    while message.encode() not in buf:
        assert child.poll() is None, (child.returncode, buf)
        assert select.select([child.stdout], [], [], max(0, end - monotonic()))[0], (message, buf)
        chunk = os.read(child.stdout.fileno(), 16384)
        assert chunk, (message, buf)
        buf += chunk


def cancel(child):
    child.send_signal(signal.SIGINT)
    assert child.wait(timeout=5) == 3


with TemporaryDirectory(prefix="sfs-watch-") as directory:
    base = Path(directory)
    left, right, unplugged = base / "left", base / "right", base / "unplugged"
    left.mkdir()
    (left / "file").write_text("before")
    env = {**os.environ, "HOME": directory, "XDG_DATA_HOME": str(base / "app")}
    cmd = [args.bin.absolute(), left, right, "--json", "--ffs-exit-codes",
           "--mode", "mirror", "--realtime", "1", "--apply"]
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, "等待原目录")
            assert not right.exists()
            right.mkdir()
            expect(child, '"syncResult":"success"')
            assert (right / "file").read_text() == "before"
            left.rename(unplugged)
            left.mkdir()
            expect(child, "等待原目录")
            sleep(1.5)
            assert (right / "file").read_text() == "before"
            assert not list(left.iterdir())
            (unplugged / "file").write_text("after reconnect")
            left.rmdir()
            unplugged.rename(left)
            expect(child, '"syncResult":"success"')
            assert (right / "file").read_text() == "after reconnect"
            (left / "new").write_text("after resubscription")
            # A published file can be visible before the writer completes
            # its final flush and lock check. Disconnect between sync passes.
            expect(child, '"syncResult":"success"')
            assert (right / "new").read_text() == "after resubscription"
            right.rename(unplugged)
            expect(child, "等待原目录")
            cancel(child)
            assert not right.exists()
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: waited at startup, protected mirror from replacement, resumed and cancelled")

    # The same root can stay online while its contents disappear. Stop
    # the automatic mirror before it propagates the unexpected deletions.
    source, backup = base / "live", base / "backup"
    source.mkdir()
    backup.mkdir()
    for index in range(12):
        (source / str(index)).write_bytes(b"keep")
    cmd = [args.bin.absolute(), source, backup, "--json", "--ffs-exit-codes", "--mode", "mirror",
           "--realtime", "1", "--apply", "--stop-on-difference", "true", "--deletion", "permanent"]
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, '"syncResult":"success"')
            for index in range(12):
                (source / str(index)).unlink()
            expect(child, "文件夹差异过大")
            assert child.wait(timeout=5) == 3
            for index in range(12):
                assert (backup / str(index)).read_bytes() == b"keep"
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: realtime large-difference protection stops before propagating mass deletion")

    # Two batch jobs can share a trigger independent of their sync roots.
    # New data in either source alone must not trigger a comparison.
    import xml.etree.ElementTree as ET
    trigger = base / "trigger"
    trigger.mkdir()
    sources = []
    targets = []
    for i in range(2):
        src, dst = base / f"src{i}", base / f"dst{i}"
        src.mkdir()
        dst.mkdir()
        sources.append(src)
        targets.append(dst)
        subprocess.run([args.bin.absolute(), src, dst, "--mode", "mirror",
                        "--deletion", "permanent", "--export-ffs", base / f"batch {i}.ffs_batch"],
                       env=env, capture_output=True, check=True)
    xml = ET.Element("FreeFileSync", XmlType="REAL")
    ET.SubElement(ET.SubElement(xml, "Directories"), "Item").text = "trigger"
    ET.SubElement(xml, "Delay").text = "1"
    ET.SubElement(xml, "Commandline").text = (
        'FreeFileSync "batch 0.ffs_batch" "batch 1.ffs_batch" GlobalSettings.xml'
    )
    (base / "GlobalSettings.xml").write_text(
        '<FreeFileSync XmlType="GLOBAL"><VerifyCopiedFiles Enabled="true"/></FreeFileSync>')
    cfg = base / "test.ffs_real"
    ET.ElementTree(xml).write(cfg, encoding="utf-8")
    for override in (False, True):
        if override:
            new_trigger = base / "new_trigger"
            new_trigger.mkdir()
        cmd = [args.bin.absolute(), cfg, "--json", "--ffs-exit-codes", "--apply", "--realtime"]
        if override:
            cmd += ["--watch-dir", new_trigger]
        with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
            try:
                expect(child, '"syncResult":"success"')
                name = "override" if override else "original"
                for i, src in enumerate(sources):
                    (src / name).write_text(f"group-{i}")
                if override:
                    (trigger / name).write_text("previous trigger")
                sleep(1.8)
                assert not any((dst / name).exists() for dst in targets)
                ((new_trigger if override else trigger) / name).write_text("go")
                expect(child, '"verifiedBytes":14')
                for i, dst in enumerate(targets):
                    assert (dst / name).read_text() == f"group-{i}"
                cancel(child)
            finally:
                if child.poll() is None:
                    child.kill()
    print("Passed: merged RealTimeSync batches, global preferences and custom trigger override")

    # The OS watcher must not recurse through arbitrary links. After the
    # preview, subscribe only to accepted targets (including replaced files).
    src, dst, external = (base / p for p in ("links", "copies", "library"))
    for folder in (src, dst, external, external / "photos"):
        folder.mkdir()
    (external / "original").write_text("first")
    (external / "photos/a").write_text("one")
    (src / "file").symlink_to(external / "original")
    (src / "album").symlink_to(external / "photos")
    cmd = [args.bin.absolute(), src, dst, "--json", "--ffs-exit-codes", "--links", "follow",
           "--allow-external-links", "--mode", "mirror", "--realtime", "1", "--apply"]

    def await_content(name, value):
        end = monotonic() + 8
        while not (dst / name).exists() or (dst / name).read_text() != value:
            assert child.poll() is None and monotonic() < end, (name, value)
            sleep(.1)

    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, '"syncResult":"success"')
            await_content("file", "first")
            await_content("album/a", "one")
            sleep(2.3)
            (external / "stage").write_text("after atomic rename")
            (external / "stage").replace(external / "original")
            await_content("file", "after atomic rename")
            sleep(1.8)
            (external / "photos/b").write_text("new photo")
            await_content("album/b", "new photo")
            (external / "photos").rename(external / "offline")
            (external / "photos").mkdir()
            expect(child, "等待原目录")
            sleep(1.3)
            assert (dst / "album/b").read_text() == "new photo"
            (external / "offline/a").write_text("online again")
            (external / "photos").rmdir()
            (external / "offline").rename(external / "photos")
            await_content("album/a", "online again")
            cancel(child)
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: followed file replacement, linked folder events, offline guard and reconnection")

with TemporaryDirectory(prefix="sfs-watch-conflict-") as directory:
    base = Path(directory)
    left, right = base / "left", base / "right"
    for folder in (left, right):
        folder.mkdir()
        (folder / "both").write_text(folder.name)
    env = {**os.environ, "HOME": directory, "SFS_DATA_DIR": str(base / "state")}
    cmd = [args.bin.absolute(), left, right, "--json", "--ffs-exit-codes",
           "--compare", "content", "--realtime", "1", "--apply", "--skip-conflicts", "true"]
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, '"syncResult":"warning"')
            (left / "next").write_text("after warning")
            end = monotonic() + 8
            while not (right / "next").exists():
                assert child.poll() is None and monotonic() < end
                sleep(.1)
            assert (right / "next").read_text() == "after warning"
            for folder in (left, right):
                assert (folder / "both").read_text() == folder.name
            cancel(child)
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: conflict stays untouched and monitoring continues after a warning")

with TemporaryDirectory(prefix="sfs-watch-command-") as directory:
    base = Path(directory)
    watched = base / "input"
    watched.mkdir()
    task = base / "command.ffs_real"
    out = base / "events"
    first, second = watched / "a", watched / "b"
    for path in (first, second):
        path.write_text("initial")
    env = {**os.environ, "HOME": directory, "SFS_DATA_DIR": str(base / "state"), "OUT": str(out)}
    env.update(FIRST=str(first), SECOND=str(second))
    task.write_text("""<FreeFileSync XmlType="REAL"><Directories><Item>input</Item></Directories>
<Delay>1</Delay><Commandline>printf '%s|%s\\n' "$change_action" "$change_path" &gt;&gt; "$OUT"
if [ "$change_path" = "$FIRST" ]; then
  echo changed &gt;&gt; "$SECOND"
  sleep .1
  echo echo &gt;&gt; "$FIRST"
  sleep .2
fi</Commandline></FreeFileSync>""")
    for flags in ([task, "--json"], ["--edit", "--run-realtime-command", task]):
        assert subprocess.run([args.bin.absolute(), *flags], env=env, timeout=5, capture_output=True).returncode
        assert not out.exists()
    with subprocess.Popen([args.bin.absolute(), "--run-realtime-command", task], env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        def wait_events(count):
            end = monotonic() + 6
            while not out.exists() or len(out.read_text().splitlines()) < count:
                assert child.poll() is None and monotonic() < end
                sleep(.05)
            return out.read_text().splitlines()
        try:
            expect(child, "正在监视文件变化")
            assert wait_events(1) == ["|"]
            item = watched / "含 空格 $HOME"
            item.write_text("one")
            item.write_text("two")
            assert wait_events(2)[1].endswith("|" + str(item))
            item.unlink()
            assert wait_events(3)[2] == "Delete|" + str(item)
            # An echo of the trigger must not overwrite the other change.
            first.write_text("trigger")
            events = wait_events(5)
            assert [line.split("|", 1)[1] for line in events[3:]] == [str(first), str(second)], events
            child.send_signal(signal.SIGINT)
            assert child.wait(timeout=5) == 1
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: explicit RealTimeSync command, debounce, deletion and concurrent paths")

with TemporaryDirectory(prefix="sfs-watch-command-recovery-") as directory:
    base = Path(directory)
    watched = base / "input"
    watched.mkdir()
    task, out = base / "failure.ffs_real", base / "events"
    env = {**os.environ, "HOME": directory, "SFS_DATA_DIR": str(base / "state"), "OUT": str(out)}
    task.write_text("""<FreeFileSync XmlType="REAL" XmlFormat="2"><Directories><Item>input</Item></Directories>
<Delay>0</Delay><Commandline>if [ ! -f "$OUT" ]; then echo first &gt; "$OUT"; exit 7; fi
printf '%s\\n' "%change_path%" &gt;&gt; "$OUT"</Commandline></FreeFileSync>""")
    with subprocess.Popen([args.bin.absolute(), "--run-realtime-command", task], env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, "15 秒后继续监视")
            sleep(15.8)
            assert child.poll() is None and out.read_text() == "first\n"
            item = watched / "a $HOME & b"
            item.write_text("next")
            end = monotonic() + 5
            while len(out.read_text().splitlines()) < 2:
                assert monotonic() < end and child.poll() is None
                sleep(.05)
            assert out.read_text().splitlines()[1] == str(item)
            child.send_signal(signal.SIGINT)
            assert child.wait(timeout=5) == 1
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: failed command is not replayed, monitoring resumes and RTS path stays literal")

# Changes queued before a post-command exits must survive. The monitor's
# own writes must not run the same post-command again on an empty plan.
with TemporaryDirectory(prefix="sfs-watch-post-") as directory:
    base = Path(directory)
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "first").write_text("first")
    hook = base / "hook.sh"
    hook.write_text('echo pass >> "$HOME/passes"\n'
                    'test -f "$HOME/left/next" || echo next > "$HOME/left/next"\n')
    env = {**os.environ, "HOME": directory, "SFS_DATA_DIR": str(base / "state")}
    cmd = [args.bin.absolute(), left, right, "--json", "--ffs-exit-codes", "--mode", "mirror",
           "--realtime", "1", "--apply", "--post-command", f'/bin/sh "{hook}"']
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, '"syncResult":"success"')
            expect(child, '"syncResult":"success"')
            assert (right / "next").read_text() == "next\n"
            sleep(1.8)
            assert (base / "passes").read_text().splitlines() == ["pass", "pass"]
            cancel(child)
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: concurrent change preserved and post-command runs only for real writes after sync")

# A clean recheck can still contain a new history baseline. Establish a
# matching pair while the first post-command is running, then delete one side.
with TemporaryDirectory(prefix="sfs-watch-baseline-") as directory:
    base = Path(directory)
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "seed").write_text("seed")
    hook = base / "hook.sh"
    hook.write_text('if ! test -f "$HOME/ran"; then\n'
                    '  touch "$HOME/ran"\n'
                    '  echo paired > "$HOME/left/paired"\n'
                    '  cp -p "$HOME/left/paired" "$HOME/right/paired"\n'
                    'fi\n')
    env = {**os.environ, "HOME": directory, "SFS_DATA_DIR": str(base / "state")}
    cmd = [args.bin.absolute(), left, right, "--json", "--ffs-exit-codes", "--apply",
           "--realtime", "1", "--post-command", f'/bin/sh "{hook}"']
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
        try:
            expect(child, '"syncResult":"success"')
            end = monotonic() + 8
            while not any('"paired"' in f.read_text() for f in (base / "state/state").glob("*.json")):
                assert child.poll() is None and monotonic() < end
                sleep(.05)
            (left / "paired").unlink()
            expect(child, '"syncResult":"success"')
            assert not (left / "paired").exists() and not (right / "paired").exists()
            cancel(child)
        finally:
            if child.poll() is None:
                child.kill()
    print("Passed: clean two-way recheck records a new pair and propagates subsequent deletion")
