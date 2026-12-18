"""Restore real FreeFileSync archives in the Linux desktop on a 1440x900 Xvfb display."""
import argparse
import json
import os
from pathlib import Path
from subprocess import Popen, check_output, run
from tempfile import TemporaryDirectory
from time import sleep

parser = argparse.ArgumentParser()
parser.add_argument("reference", type=Path)
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
args = parser.parse_args()

with TemporaryDirectory(prefix="sfs-archive-") as temp:
    home = Path(temp)
    left, right, archive = home / "source", home / "target", home / "存档"
    for directory in (left, right, archive):
        directory.mkdir()
    env = {**os.environ, "HOME": temp, "XDG_DATA_HOME": str(home / "data"),
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_SESSION_TYPE": "x11",
           "WINIT_X11_SCALE_FACTOR": "1"}
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(name, None)

    def snapshot():
        return {p.relative_to(archive): p.read_bytes() for p in archive.rglob("*") if p.is_file()}

    for style, name in [("file", "预算.xlsx"), ("folder", "合同.pdf")]:
        job = home / (style + ".ffs_batch")
        path = right / "资料" / name
        path.parent.mkdir(exist_ok=True)
        path.write_text(style)
        run([args.bin, left, right, "--mode", "mirror", "--versions-dir", archive,
             "--version-style", style, "--export-ffs", job], env=env, check=True)
        run([args.reference, job], env=env, timeout=90, check=True)
        assert not path.exists()
    before = snapshot()
    assert len(before) == 2
    prefs = home / "data" / "shadowfilesync" / "tasks.json"
    prefs.parent.mkdir(parents=True, exist_ok=True)
    prefs.write_text(json.dumps({"jobs": [{
        "pairs": [{"left": str(left), "right": str(right)}],
        "protection": {"folder": str(archive)}, "mode": "mirror",
    }]}))

    def xdo(*params):
        return check_output(["xdotool", *map(str, params)], env=env, timeout=10)

    def click(x, y):
        xdo("mousemove", "--window", window, x, y, "click", 1)
        sleep(.4)

    with Popen([args.bin], env=env) as child:
        try:
            window = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                         "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.7)
            xdo("windowfocus", window, "key", "F5")
            sleep(.8)
            for index in range(2):
                click(76, 630)
                click(1100, 112)
                click(1171, 219)
                click(1174, 364 + 65 * index)
                sleep(.8)
            assert (right / "资料/合同.pdf").read_text() == "folder"
            assert (right / "资料/预算.xlsx").read_text() == "file"
            assert snapshot() == before and not (left / "资料").exists()
            print("Passed: restored both timestamp formats, original archives unchanged")
        finally:
            child.terminate()
