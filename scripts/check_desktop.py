"""Linux GUI regression on a dedicated 1440x900 Xvfb display at scale 1.

Run via xvfb-run -a -s '-screen 0 1440x900x24' python3 scripts/check_desktop.py
Requires xdotool and a Chinese system font. Uses only temporary test data.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--smoke", action="store_true", help="Run the comparison, rename, sync and report workflow only")
args = parser.parse_args()

with TemporaryDirectory(prefix="sfs-desktop-") as directory:
    base = Path(directory)
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "A-small.txt").write_bytes(b"small")
    (left / "private").write_bytes(b"ignored")
    (left / "B-shared.txt").write_bytes(b"x" * 2200)
    (right / "B-shared.txt").write_bytes(b"y" * 1500)
    data = base / "app"
    settings = data / "shadowfilesync" / "tasks.json"
    settings.parent.mkdir(parents=True)
    settings.write_text(json.dumps({"jobs": [{
        "name": "Regression",
        "log": {"enabled": True, "format": "html", "keep_days": 30},
        "pairs": [{"left": str(left), "right": str(right)}],
        "filters": {"min_kb": 1, "exclude": "private"},
    }]}))
    env = {**os.environ, "HOME": directory, "XDG_DATA_HOME": str(data),
           "XDG_CONFIG_HOME": str(base / "config"), "XDG_SESSION_TYPE": "x11",
           "WINIT_X11_SCALE_FACTOR": "1"}
    for var in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(var, None)

    def xdo(*args):
        return subprocess.check_output(["xdotool", *map(str, args)], env=env, timeout=12)

    def click(x, y):
        xdo("mousemove", "--window", window, x, y, "click", 1)
        sleep(.35)
        assert child.poll() is None, "Unexpected application exit"

    def open_settings(key):
        global window
        main = window
        xdo("key", key)
        window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                     "--all", "--name", ".+ShadowFileSync").splitlines()[-1].decode()
        assert window != main
        xdo("windowfocus", window)
        sleep(.45)
        return main

    def apply_settings(main):
        global window
        click(833, 677)
        window = main
        xdo("windowfocus", window)

    def drag_header(start, end):
        step = 12 if end > start else -12
        xdo("mousemove", "--window", window, start, 167, "sleep", .18, "mousedown", 1,
            "sleep", .18, "mousemove", "--window", window, start + step, 167,
            "sleep", .15, "mousemove", "--window", window, end, 167,
            "sleep", .2, "mouseup", 1)
        sleep(.3)

    def await_setting(name, expected):
        end = monotonic() + 5
        while monotonic() < end:
            job = json.loads(settings.read_bytes())["jobs"][0]
            if job.get(name) == expected:
                return job
            sleep(.1)
        raise AssertionError((name, job.get(name), expected))

    def await_record(text):
        end = monotonic() + 8
        while monotonic() < end:
            assert child.poll() is None, "Unexpected application exit"
            records = json.loads(settings.read_bytes()).get("records", [])
            if records and text in records[0]["message"]:
                return
            sleep(.1)
        raise AssertionError((text, records))

    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.6)
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            click(930, 775)
            click(750, 249)
            click(1150, 192)
            await_record("已纳入 1 项")
            # Newly included A sorts ahead of B. F2 must address the right B.
            click(855, 225)
            xdo("key", "F2")
            sleep(.4)
            xdo("key", "ctrl+a")
            xdo("type", "--delay", 25, "changed.txt")
            sleep(.35)
            click(1160, 746)
            await_record("重命名完成")
            assert (left / "B-shared.txt").read_bytes() == b"x" * 2200
            assert (right / "changed.txt").read_bytes() == b"y" * 1500
            assert not (right / "B-shared.txt").exists()
            assert not (right / "A-small.txt").exists()
            assert not (right / "private").exists()
            assert json.loads(settings.read_bytes())["jobs"][0]["info"]["last"] is None
            xdo("key", "F5")
            await_record("比较完成")
            # Saving trigger preferences must leave the open comparison valid.
            click(884, 20)
            click(787, 115)
            click(1062, 745)
            sleep(.4)
            xdo("key", "F9")
            sleep(.5)
            click(815, 560)
            await_record("同步完成")
            assert (right / "B-shared.txt").read_bytes() == b"x" * 2200
            assert (left / "changed.txt").read_bytes() == b"y" * 1500
            assert not (right / "A-small.txt").exists()
            assert not (right / "private").exists()
            saved = json.loads(settings.read_bytes())
            last = saved["jobs"][0]["info"]["last"]
            assert last["items"] == 2 and last["result"] == "Success", last
            assert saved["folders"] == [[str(left)], [str(right)], []]
            assert saved["jobs"][0]["monitor"]["directories"] == [str(left), str(right)]
            files = list((settings.parent / "Logs").glob("*.html"))
            assert len(files) == 1, files
            assert Path(saved["jobs"][0]["info"]["report"]) == files[0]
            report = files[0].read_text()
            assert "B-shared.txt" in report and "changed.txt" in report and "A-small.txt" not in report
            print("Passed: temporary inclusion, right-side rename, F5 reset, monitor settings, F9 sync, HTML log and task history")
            if args.smoke:
                raise SystemExit(0)
            # Switch both comparison and link strategy with the segmented
            # controls. Confirming the settings must not itself sync files.
            target = base / "external"
            target.write_bytes(b"image" * 300)
            (left / "linked").symlink_to(target)
            main = open_settings("F6")
            click(545, 105)
            click(750, 260)
            click(215, 319)
            apply_settings(main)
            current = await_setting("allow_external_links", True)
            assert current["links"] == "follow" and current["allow_external_links"], current
            assert current["compare"] == "content"
            main = open_settings("F8")
            click(765, 205)
            apply_settings(main)
            await_setting("portable_history", True)
            xdo("key", "F5")
            await_record("比较完成")
            assert not (right / "linked").exists()
            assert not (left / ".sync.ffs_db").exists()
            xdo("key", "F9")
            sleep(.5)
            click(809, 563)
            await_record("同步完成")
            assert (right / "linked").read_bytes() == target.read_bytes()
            assert not (right / "linked").is_symlink()
            assert (left / "linked").is_symlink()
            for root in (left, right):
                assert (root / ".sync.ffs_db").read_bytes().startswith(b"FreeFileSync\x00")
            print("Passed: desktop link options, external source copying and opt-in shared baseline")
        finally:
            if child.poll() is None:
                child.terminate()

    # Isolate the overview regression from earlier task history and filters.
    here, there = base / "new-source", base / "new-target"
    for name, length in [("a", 32), ("b", 96), ("c", 256)]:
        (here / name).mkdir(parents=True)
        (there / name).mkdir(parents=True)
        (here / name / "file").write_bytes(b"x" * length)
    (here / "root").write_text("direct")
    settings.write_text(json.dumps({"jobs": [{
        "name": "Tree", "pairs": [{"left": str(here), "right": str(there)}],
    }]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.7)
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            # Cancelling a batch export must leave the task and its preview intact.
            click(335, 20)  # Manage task
            click(385, 139)  # Export to FreeFileSync
            click(460, 478)  # Batch settings
            click(423, 472)  # Toggle minimized
            click(631, 585)  # Cancel
            xdo("key", "ctrl+s")
            sleep(.7)
            assert json.loads(settings.read_bytes())["jobs"][0]["batch"]["minimized"]
            drag_header(578, 513)  # widen left date to include seconds
            drag_header(1190, 909)  # move right date before name
            sleep(.6)
            view = json.loads(settings.read_bytes())["jobs"][0]["view"]
            lcols, rcols = view["columns"]
            assert lcols["order"] == ["Name", "Extension", "Size", "Date"]
            assert lcols["date_width"] == 166 and rcols["date_width"] == 101
            assert rcols["order"] == ["Date", "Name", "Extension", "Size"]
            assert view["sort"] == 0 and not view["desc"]
            xdo("mousemove", "--window", window, 513, 167, "click", "--repeat", 2, "--delay", 90, 1)
            sleep(.9)
            cols = json.loads(settings.read_bytes())["jobs"][0]["view"]["columns"]
            assert cols[0]["date_width"] == 101 and cols[1] == rcols
            print("Passed: independent header resize, column reordering, double-click reset and layout persistence")
            xdo("key", "ctrl+g")
            sleep(.5)
            click(681, 220)  # sort by name instead of size
            click(650, 172)  # hide percentage
            sleep(.6)
            tree = json.loads(settings.read_bytes())["jobs"][0]["view"]["tree"]
            assert tree == {"sort": "Name", "ascending": True, "hide_percent": True}, tree
            click(660, 324)  # folder a
            xdo("key", "--delay", 160, "Down", "space", "Return")  # also b
            sleep(.5)
            click(991, 169)  # only visible
            xdo("key", "Escape")
            sleep(.4)
            xdo("key", "F9")  # review the complete plan, then cancel
            sleep(.4)
            xdo("key", "Escape")
            sleep(.4)
            assert not list(there.rglob("file")) and not (there / "root").exists()
            click(991, 169)
            click(810, 560)
            await_record("同步完成")
            for name in ["a", "b"]:
                assert (there / name / "file").read_bytes() == (here / name / "file").read_bytes()
            assert not (there / "c/file").exists() and not (there / "root").exists()
            assert json.loads(settings.read_bytes())["jobs"][0]["info"]["last"]["items"] == 2
            # F5 rebuilds the preview. A saved tree order survives, but a
            # temporary folder scope must not be reapplied to the new plan.
            xdo("key", "F5")
            await_record("比较完成")
            xdo("key", "ctrl+g")
            sleep(.45)
            xdo("key", "--delay", 170, "End", "space", "Return")  # root files only
            sleep(.4)
            click(991, 169)
            click(810, 560)
            await_record("同步完成")
            assert (there / "root").read_text() == "direct"
            assert not (there / "c/file").exists()
            assert json.loads(settings.read_bytes())["jobs"][0]["info"]["last"]["items"] == 1
            print("Passed: tree sorting, multi-select, cancelled scopes, sync visible and direct files only")

            # The last update is still pending. Disconnect just this source
            # after preview, then restore it with the same identity and time.
            xdo("key", "F5")
            await_record("比较完成")
            (here / "c/file").rename(base / "unavailable")
            xdo("key", "F9")
            sleep(.45)
            click(810, 560)
            sleep(.55)
            assert not (there / "c/file").exists()
            assert (there / "sync.ffs_lock").is_file()
            (base / "unavailable").rename(here / "c/file")
            click(950, 526)
            await_record("同步完成")
            assert (there / "c/file").read_bytes() == (here / "c/file").read_bytes()
            assert not (there / "sync.ffs_lock").exists()
            saved = json.loads(settings.read_bytes())
            assert "重试 1 次" in saved["records"][0]["message"]
            print("Passed: desktop preflight question, source restored, interactive retry and lock release")
        finally:
            if child.poll() is None:
                child.terminate()

    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.7)
            xdo("windowfocus", window, "key", "F5")
            sleep(.8)
            xdo("key", "ctrl+g")
            sleep(.6)
            click(975, 745)
            sleep(.6)
            current = json.loads(settings.read_bytes())["jobs"][0]
            assert current["view"]["tree"]["docked"], current["view"]["tree"]
            assert any(t["docked"] for t in current["tree_layouts"].values())
            print("Passed: pinned overview saved for current display scale")
        finally:
            child.terminate()

    # Preserve the clicked side of each row through F2. Keep the preview.
    a, b = base / "rename-left", base / "rename-right"
    for root, data_text in [(a, "left"), (b, "right")]:
        root.mkdir()
        for name in ("one", "two"):
            file = root / name
            file.write_text(data_text)
    settings.write_text(json.dumps({"jobs": [{
        "name": "Mixed rename", "pairs": [{"left": str(a), "right": str(b)}],
    }]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.65)
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            click(350, 196)
            xdo("keydown", "ctrl", "mousemove", "--window", window, 860, 225,
                "click", 1, "keyup", "ctrl")
            sleep(.3)
            xdo("key", "F2")
            sleep(.4)
            xdo("key", "ctrl+a")
            xdo("type", "--delay", 15, "new-{name}")
            sleep(.4)
            click(728, 702)
            click(1160, 746)
            await_record("重命名完成")
            assert (a / "new-one").read_text() == "left" and (b / "one").read_text() == "right"
            assert (a / "two").read_text() == "left" and (b / "new-two").read_text() == "right"
            print("Passed: mixed F2 renames only the clicked side of each row")
        finally:
            child.terminate()

    # A mixed selection can export two different versions in one operation.
    # Change only execution settings after selecting rows. Keep the preview.
    a, b, dest = base / "A", base / "B", base / "out" / "new"
    for root, data_text in [(a, "left"), (b, "right")]:
        root.mkdir()
        for name in ("one", "two"):
            file = root / name
            file.write_text(data_text)
            os.setxattr(file, b"user.label", data_text.encode())
    captured = base / "opened.json"
    reader = base / "record paths.py"
    reader.write_text("import json, sys, pathlib\npathlib.Path(sys.argv[1]).write_text(json.dumps(sys.argv[2:]))")
    command = f'python3 "{reader}" "{captured}" %item_paths%'
    settings.write_text(json.dumps({"external_apps": [["Record", command]], "jobs": [{
        "name": "Mixed", "pairs": [{"left": str(a), "right": str(b)}],
    }]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.65)
            # Metadata changes require a fresh comparison.
            xdo("windowfocus", window)
            main = open_settings("F10")
            click(228, 239)
            click(228, 302)
            apply_settings(main)
            await_setting("metadata", {"permissions": True, "xattrs": True})
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            click(350, 196)
            xdo("keydown", "ctrl", "mousemove", "--window", window, 860, 225,
                "click", 1, "keyup", "ctrl")
            sleep(.3)
            main = open_settings("F10")
            click(228, 113)  # Verify after write, without discarding the comparison.
            apply_settings(main)
            saved = await_setting("verify", True)
            assert saved["metadata"] == {"permissions": True, "xattrs": True}
            xdo("key", "ctrl+e")
            sleep(.45)
            click(739, 396)
            click(567, 494)
            assert not captured.exists()
            click(796, 601)
            assert not captured.exists(), "Opened before confirmation"
            click(392, 558)
            click(796, 601)
            assert json.loads(captured.read_text()) == [str(a / "one"), str(b / "two")]
            sleep(.4)
            xdo("key", "ctrl+t")
            sleep(.45)
            click(531, 399)
            xdo("type", "--delay", 8, str(dest))
            sleep(.3)
            click(820, 573)
            await_record("复制完成")
            for name, expected in [("one", "left"), ("two", "right")]:
                file = dest / name
                assert file.read_text() == expected
                assert os.getxattr(file, b"user.label") == expected.encode()
            assert (b / "one").read_text() == "right" and (a / "two").read_text() == "left"
            print("Passed: F10, retained selection, confirmed Ctrl+E, mixed Ctrl+T, new destination, metadata and file contents")
            # Reuse the selection in a disjoint child of the left root.
            nested = a / "collection/new"
            xdo("key", "ctrl+t")
            sleep(.45)
            click(531, 399)
            xdo("key", "ctrl+a")
            xdo("type", "--delay", 8, str(nested))
            sleep(.3)
            click(820, 573)
            await_record("已重新比较")
            assert (nested / "one").read_text() == "left"
            assert (nested / "two").read_text() == "right"
            assert json.loads(settings.read_bytes())["copy_to"]["destination"] == str(nested)
            print("Passed: mixed Ctrl+T into a sibling subtree, refreshed preview and destination history")
        finally:
            if child.poll() is None:
                child.terminate()

    settings.write_text(json.dumps({"jobs": [{
        "name": "Browse", "pairs": [{"left": "", "right": str(b)}],
        "mode": "mirror", "portable_history": True,
    }]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.65)
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            xdo("key", "F9")
            sleep(.4)
            click(350, 196)  # right-only file in a full-width grid
            xdo("key", "ctrl+t")
            sleep(.45)
            click(531, 399)
            folder = base / "browsed"
            xdo("type", "--delay", 8, str(folder))
            sleep(.3)
            click(820, 573)
            await_record("复制完成")
            assert (folder / "one").read_text() == "right"
            assert sorted(os.listdir(b)) == ["one", "two"]
            print("Passed: single-folder preview, F9 unavailable, copy from right without touching source")
        finally:
            if child.poll() is None:
                child.terminate()

    # Enable a task-local completion action from F10. The action must
    # not run on save, comparison or when the confirmation opens.
    post_left, post_right = base / "source", base / "target"
    post_left.mkdir()
    post_right.mkdir()
    (post_left / "example").write_text("sync")
    marker = base / "finished"
    settings.write_text(json.dumps({"jobs": [{
        "name": "Post", "pairs": [{"left": str(post_left), "right": str(post_right)}],
        "metadata": {"permissions": True, "xattrs": True},
    }]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.65)
            xdo("windowfocus", window, "key", "F5")
            await_record("比较完成")
            main = open_settings("F10")
            click(216, 364)
            click(216, 512)  # Skip unresolved conflicts.
            click(216, 566)  # Stop on significant folder differences.
            click(78, 302)  # Logs and notifications.
            click(215, 165)  # Enable the task-local command.
            click(360, 237)
            xdo("type", "--delay", 12, "touch " + str(marker))
            sleep(.4)
            apply_settings(main)
            saved = await_setting("background_priority", True)
            assert saved["stop_on_difference"] and saved["skip_conflicts"] and not saved["continue_on_error"]
            assert saved["info"]["post"]["enabled"]
            xdo("key", "F9")
            sleep(.5)
            assert not marker.exists()
            click(812, 575)
            await_record("同步完成")
            assert marker.exists() and (post_right / "example").read_text() == "sync"
            print("Passed: background priority, independent conflict and folder difference options, explicit desktop post-sync command after F9")
        finally:
            if child.poll() is None:
                child.terminate()

    # A standalone RealTimeSync command starts in review mode, even via
    # the OS file association. No sync task or stored approval is needed.
    rts_env = dict(env, SFS_DATA_DIR=str(base / "command-data"))
    (base / "command-data").mkdir()
    (base / "command-data/tasks.json").write_text(json.dumps({"jobs": []}))
    watched = base / "rts"
    watched.mkdir()
    task, captured = base / "command.ffs_real", base / "events"
    task.write_text(f"""<FreeFileSync XmlType="REAL" XmlFormat="2">
<Directories><Item>{watched}</Item></Directories><Delay>1</Delay>
<Commandline>echo event &gt;&gt; "{captured}"</Commandline></FreeFileSync>""")
    with subprocess.Popen([args.bin.absolute(), "--edit", task], env=rts_env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.8)
            xdo("windowfocus", window)
            click(1158, 745)
            sleep(1.2)
            assert not captured.exists()
            click(710, 702)
            click(1158, 745)
            for count in [1, 2]:
                end = monotonic() + 6
                while not captured.exists() or len(captured.read_text().splitlines()) < count:
                    assert monotonic() < end and child.poll() is None
                    sleep(.1)
                if count == 1:
                    (watched / "change").write_text("event")
            click(1169, 34)
            sleep(.9)
            (watched / "change").write_text("after stop")
            sleep(1.5)
            assert captured.read_text().splitlines() == ["event", "event"]
            prefs = (base / "command-data/tasks.json").read_text()
            assert "已停止命令监视" in prefs and "echo event" not in prefs
            assert not json.loads(prefs)["jobs"]
            print("Passed: standalone RealTimeSync review, explicit start, change and stop without sync")
        finally:
            if child.poll() is None:
                child.terminate()

    # This exercises the connection settings only. No account or Drive
    # service is needed, and the authorization and browse buttons stay idle.
    drive_left = "gdrive:/user@example.org/资料"
    drive_right = "gdrive:/user@example.org:团队/备份|documents"
    settings.write_text(json.dumps({"jobs": [{"name": "Drive", "pairs": [
        {"left": drive_left, "right": drive_right}]}]}))
    with subprocess.Popen([args.bin.absolute()], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.8)
            xdo("windowfocus", window)
            click(260, 95)
            click(793, 225)
            click(793, 257)
            click(1186, 188)
            click(1156, 744)
            sleep(.8)
            pair = json.loads(settings.read_bytes())["jobs"][0]["pairs"][0]
            assert pair["left"] == drive_left + "|shortcuts|documents|timeout=16", pair
            assert pair["right"] == drive_right
            print("Passed: Drive shortcut, document and timeout controls preserve the shared drive")
        finally:
            if child.poll() is None:
                child.terminate()
