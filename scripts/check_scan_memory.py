"""Linux RSS regression test. Run against a release build on a dedicated display.
xvfb-run -a -s '-screen 0 1440x900x24' python3 scripts/check_scan_memory.py
"""
import argparse
import json
import os
from pathlib import Path
import select
import signal
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep


def sample(child, samples):
    assert child.poll() is None, child.returncode
    lines = Path(f"/proc/{child.pid}/status").read_text().splitlines()
    values = {line.split(":")[0]: int(line.split()[1]) / 1024
              for line in lines if line.startswith(("VmRSS:", "VmHWM:"))}
    samples.append(values["VmRSS"])
    if len(samples) == 1 or len(samples) % 10 == 0:
        print(f'{len(samples):3d}  RSS {samples[-1]:.1f} MiB  peak {values["VmHWM"]:.1f} MiB', flush=True)


def check(samples):
    # Compare windows to tolerate scheduling noise and thread/renderer warmup.
    early, late = median(samples[5:10]), median(samples[-5:])
    print(f"Median RSS {early:.1f} -> {late:.1f} MiB", flush=True)
    assert late <= early + max(16, early * .15), samples


def desktop(mode):
    print("F5", mode, flush=True)
    settings = profile / "tasks.json"
    settings.write_text(json.dumps({"jobs": [{"name": "Memory", "mode": mode,
        "portable_history": False, "pairs": [{"left": str(left), "right": str(right)}]}]}))
    samples = []

    def xdo(*args):
        return subprocess.check_output(["xdotool", *map(str, args)], env=env, timeout=15)

    with subprocess.Popen([exe], env=env) as child:
        try:
            win = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid, "--all",
                      "--name", "ShadowFileSync").splitlines()[-1].decode()
            sleep(.8)
            for n in range(rounds):
                xdo("windowfocus", win, "key", "F5")
                end = monotonic() + 30
                while True:
                    sleep(.05)
                    records = json.loads(settings.read_bytes()).get("records", [])
                    if len(records) > n:
                        break
                    assert child.poll() is None and monotonic() < end, records[:1]
                assert records[0]["result"] == "Success", records[0]
                assert str(files) in records[0]["message"], records[0]
                sample(child, samples)
        finally:
            child.terminate()
    check(samples)


def realtime():
    print("Real-time mirror preview", flush=True)
    samples = []
    with subprocess.Popen([exe, left, right, "--mode", "mirror", "--realtime", "0",
                           "--dry-run", "--json", "--quiet", "--ffs-exit-codes"], env=env,
                          stdout=subprocess.PIPE, bufsize=0) as child:
        try:
            for n in range(rounds):
                if n:
                    os.utime(left / "file-000000.txt", (1700000000 + n * 10,) * 2)
                assert select.select([child.stdout], [], [], 30)[0], n
                data = json.loads(child.stdout.readline())
                assert data["comparedItems"] == files, data
                sleep(.1)
                sample(child, samples)
            child.send_signal(signal.SIGINT)
            assert child.wait(timeout=10) == 3
        finally:
            if child.poll() is None:
                child.kill()
    check(samples)


parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--rounds", type=int, default=50)
parser.add_argument("--files", type=int, default=100000)
parser.add_argument("--only", choices=["mirror", "two-way", "realtime"])
args = parser.parse_args()
exe, rounds, files = args.bin.absolute(), args.rounds, args.files
if rounds < 15 or files < 1 or (rounds > 200 and args.only != "realtime"):
    parser.error("Use a positive file count and at least 15 rounds. Desktop history holds 200 rounds.")

with TemporaryDirectory(prefix="sfs-memory-") as directory:
    base = Path(directory)
    left, right, profile = base / "left", base / "right", base / "profile"
    profile.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("SFS_", "WAYLAND_"))}
    env.update(HOME=directory, SFS_DATA_DIR=str(profile), XDG_CONFIG_HOME=str(base / "config"),
               XDG_DATA_HOME=str(base / "data"), XDG_SESSION_TYPE="x11", WINIT_X11_SCALE_FACTOR="1")
    for root in (left, right):
        root.mkdir()
        for i in range(files):
            path = root / f"file-{i:06d}.txt"
            path.touch()
            os.utime(path, (1700000000,) * 2)
    if args.only in (None, "mirror"):
        desktop("mirror")
    if args.only in (None, "two-way"):
        subprocess.run([exe, left, right, "--mode", "two-way", "--portable-history", "false",
                        "--apply", "--quiet"], env=env, check=True)
        desktop("two-way")
    if args.only in (None, "realtime"):
        realtime()
