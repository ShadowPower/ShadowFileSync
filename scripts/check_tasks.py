"""Check task management on an isolated Linux X11 desktop at scale 1.

xvfb-run -a -s '-screen 0 1440x900x24' python3 scripts/check_tasks.py
"""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
from subprocess import Popen, check_output
from tempfile import TemporaryDirectory
from time import monotonic, sleep

parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
app = parser.parse_args().bin.absolute()


with TemporaryDirectory(prefix="sfs-tasks-") as folder:
    root = Path(folder)
    left, right = root / "left", root / "right"
    left.mkdir()
    right.mkdir()
    original = left / "untouched.txt"
    original.write_text("preserve")
    data = root / "data"
    settings = data / "shadowfilesync" / "tasks.json"
    settings.parent.mkdir(parents=True)
    settings.write_text(json.dumps({"jobs": [{
        "name": "Source", "pairs": [{"left": str(left), "right": str(right)}]
    }]}))
    env = {**os.environ, "HOME": folder, "XDG_DATA_HOME": str(data),
           "XDG_CONFIG_HOME": str(root / "config"), "XDG_SESSION_TYPE": "x11",
           "WINIT_X11_SCALE_FACTOR": "1"}
    env["SFS_DATA_DIR"] = str(settings.parent)
    for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(key, None)

    def xdo(*args):
        return check_output(["xdotool", *map(str, args)], env=env, timeout=12)

    @contextmanager
    def launched(*args):
        with Popen([app, *args], env=env) as child:
            try:
                wid = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                          "--name", "ShadowFileSync").splitlines()[-1].decode()
                xdo("windowfocus", wid)
                sleep(.6)
                yield child, wid
            finally:
                if child.poll() is None:
                    child.terminate()

    def event(*args):
        xdo(*args)
        sleep(.34)
        assert process.poll() is None, ("unexpected exit", args)

    def click(x, y, button=1):
        event("mousemove", "--window", window, x, y, "click", button)

    def expect(names, selected=0):
        deadline = monotonic() + 4
        while monotonic() < deadline:
            state = json.loads(settings.read_bytes())
            actual = [job["name"] for job in state["jobs"]]
            if actual == names and state["selected"] == selected:
                return state
            sleep(.08)
        raise AssertionError((actual, state.get("selected"), names, selected))

    config = root / "GlobalSettings.xml"
    config.write_text('<FreeFileSync XmlType="GLOBAL"><DefaultFilter>'
                      '<Include><Item>*</Item></Include><Exclude><Item>*/._*</Item></Exclude>'
                      '</DefaultFilter></FreeFileSync>')
    with launched(config) as (process, window):
        click(769, 115)  # Import only the default filter
        click(1158, 744)
        sleep(.6)
        state = expect(["Source"])
        assert state["default_filter"]["exclude"] == "*/._*", state
        assert not state["jobs"][0].get("inherited_filter")

    with launched() as (process, window):
        click(150, 18)  # New
        event("type", "New")
        event("key", "Return")
        state = expect(["Source", "New"], 1)
        assert state["jobs"][1]["inherited_filter"] == state["default_filter"]
        click(162, 85)
        click(715, 462)  # Cancel
        expect(["Source", "New"], 1)
        click(162, 85)
        click(805, 462)
        expect(["Source"])
        click(766, 43)  # Undo
        expect(["Source", "New"])
        event("key", "F5")
        sleep(.8)
        click(65, 85, 3)  # Remove the inactive task via context menu.
        click(120, 168)
        click(805, 462)
        state = expect(["Source"])
        assert "比较完成" in state["records"][0]["message"]
        event("key", "F9")
        event("key", "Escape")
        click(162, 53)
        event("key", "Escape")
        expect(["Source"])
        click(162, 53)
        click(808, 491)  # This task has a folder pair shown in the confirmation.
        assert expect([])["records"] == state["records"]
        assert original.read_text() == "preserve" and not any(right.iterdir())

    with launched() as (process, window):
        event("key", "F5", "F6", "F7", "F8", "F9")
        expect([])
        event("key", "ctrl+n")
        event("type", "Restarted")
        event("key", "Return")
        expect(["Restarted"])
        click(381, 95)
        event("type", "--delay", 10, left)
        event("key", "Return")
        event("type", "--delay", 10, right)
        event("key", "Return")
        sleep(1)
        compared = expect(["Restarted"])
        assert compared["jobs"][0]["pairs"][0]["left"] == str(left)
        assert compared["jobs"][0]["pairs"][0]["right"] == str(right)
        assert len(compared["records"]) == len(state["records"]) + 1
        assert "比较完成" in compared["records"][0]["message"]
        assert original.read_text() == "preserve" and not any(right.iterdir())
    print("Passed: create, cancel, remove, undo, context menu, empty restart, keyboard paths and file retention")

    with launched() as (process, window):
        def focus_settings():
            child_id = xdo("search", "--sync", "--onlyvisible", "--all", "--pid", process.pid,
                           "--name", ".+ShadowFileSync").splitlines()[-1].decode()
            assert child_id != window
            def icon(wid):
                return check_output(["xprop", "-id", wid, "-f", "_NET_WM_ICON", "32x",
                                     "_NET_WM_ICON"], env=env, timeout=5)
            main_icon = icon(window)
            assert b"0x" in main_icon and icon(child_id) == main_icon, "popup icon differs"
            event("windowfocus", child_id)
            return child_id

        before = json.loads(settings.read_bytes())["jobs"][0]["compare"]
        event("key", "F6")
        popup = focus_settings()
        event("mousemove", "--window", popup, 545, 105, "click", 1)
        event("key", "Escape")
        event("mousemove", "--window", popup, 644, 393, "click", 1)  # Discard the changed draft.
        event("windowfocus", window)
        event("key", "ctrl+comma")
        popup = focus_settings()
        event("windowsize", popup, 750, 520)
        event("mousemove", "--window", popup, 625, 273, "click", 1)  # Dark preview below the language selector
        sleep(.8)
        state = json.loads(settings.read_bytes())
        assert state["dark"] and not state["follow_system"]
        assert state["jobs"][0]["compare"] == before
        event("key", "Escape")
        event("windowfocus", window)
        print("Passed: independent settings, cancel draft, compact preferences and theme autosave")
        event("key", "F7")
        popup = focus_settings()
        # The new task inherited GlobalSettings.xml. Reset the draft before
        # testing the position of the native filters, leaving defaults intact.
        event("windowsize", popup, 900, 710)
        event("mousemove", "--window", popup, 272, 676, "click", 1)
        event("mousemove", "--window", popup, 205, 128, "click", 1)
        event("mousemove", "--window", popup, 834, 676, "click", 1)
        sleep(.8)
        state = json.loads(settings.read_bytes())
        assert state["jobs"][0]["filters"].get("cache_tag"), state["jobs"][0]["filters"]
        assert state["jobs"][0]["filters"]["groups"] == [True, True, False, False, False, False, False]
        assert state["default_filter"]["exclude"] == "*/._*"
        event("windowfocus", window)
        print("Passed: F7 saves CACHEDIR.TAG filtering on the current task")
        event("windowsize", window, 960, 620)
        sleep(.8)
        layout = json.loads(settings.read_bytes())["window"]
        assert layout["sizes"]["100"] == [960, 620], layout
    with launched() as (process, window):
        geometry = xdo("getwindowgeometry", "--shell", window)
        assert b"WIDTH=960" in geometry and b"HEIGHT=620" in geometry
    print("Passed: compact window size retained across restart")

    with launched() as (process, window):
        # A matching batch publishes a summary without modifying the GUI file.
        saved = settings.read_bytes()
        job = json.loads(saved)["jobs"][0]
        job.pop("info", None)
        batch = root / "matching.json"
        batch.write_text(json.dumps(job))
        report = json.loads(check_output([app, "--job", batch, "--apply", "--json"],
                                         env=env, timeout=15))
        assert report["processedItems"] == 1, report
        assert settings.read_bytes() == saved
        sleep(6)
        event("windowsize", window, 1050, 680)
        sleep(1)
        info = json.loads(settings.read_bytes())["jobs"][0]["info"]
        assert info["last"]["items"] == 1 and info["last"]["result"] == "Success", info
    print("Passed: cross-process last-run summary and desktop settings retained")

    for pos, expected in [([80, 67], (80, 67)), ([-1800, 30], (240, 140)),
                          ([40, -90], (240, 140)), ([1050, 100], (240, 140))]:
        state = json.loads(settings.read_bytes())
        state["window"] = {"scale": 100, "positions": {"100": pos}, "sizes": {"100": [960, 620]}}
        settings.write_text(json.dumps(state))
        with launched() as (process, window):
            geometry = dict(line.split("=", 1) for line in
                            xdo("getwindowgeometry", "--shell", window).decode().splitlines())
            assert (int(geometry["X"]), int(geometry["Y"])) == expected, (pos, geometry)
    print("Passed: restore saved position or center after display removal and hidden title bar")
