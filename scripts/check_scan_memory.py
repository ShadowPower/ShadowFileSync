"""Linux RSS, thread and open file regression test. Use a release build.
xvfb-run -a -s '-screen 0 1440x900x24' python3 scripts/check_scan_memory.py
python3 scripts/check_scan_memory.py --only hooks --rounds 200
"""
import argparse
import json
import os
from pathlib import Path
import select
import signal
import socket
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep


def sample(child, samples):
    assert child.poll() is None, child.returncode
    lines = Path(f"/proc/{child.pid}/status").read_text().splitlines()
    values = {line.split(":")[0]: int(line.split()[1]) / 1024
              for line in lines if line.startswith(("VmRSS:", "VmHWM:"))}
    proc = Path(f"/proc/{child.pid}")
    threads = len(list((proc / "task").iterdir()))
    files = len(list((proc / "fd").iterdir()))
    samples.append((values["VmRSS"], threads, files))
    if len(samples) == 1 or len(samples) % 10 == 0:
        print(f'{len(samples):3d}  RSS {values["VmRSS"]:.1f} MiB  peak {values["VmHWM"]:.1f} MiB'
              f'  threads {threads}  fds {files}', flush=True)


def check(samples):
    # Compare windows to tolerate scheduling noise and thread/renderer warmup.
    for metric, series in zip(("RSS (MiB)", "threads", "fds"), zip(*samples)):
        early, late = median(series[5:10]), median(series[-5:])
        print(f"Median {metric} {early:.1f} -> {late:.1f}", flush=True)
        tolerance = max(16, early * .15) if metric.startswith("RSS") else 3
        assert late <= early + tolerance, (metric, series)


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


def hooks():
    # Hold a copy of each command's stderr open, as an inherited pipe in
    # a long-running grandchild would, without spawning orphan processes.
    print("Real-time mirror with inherited post-command stderr", flush=True)
    trigger = base / "trigger"
    trigger.mkdir()
    (trigger / "wake").touch()
    hook = base / "hook.py"
    hook.write_text("""import os, socket
with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:
    sock.connect(os.path.join(os.environ["HOME"], "pipes"))
    socket.send_fds(sock, [b'x'], [2])
""")
    cmd = [exe, left, right, "--mode", "mirror", "--realtime", "0", "--watch-dir", trigger,
           "--post-command", f'"{sys.executable}" "{hook}"', "--apply", "--json", "--quiet",
           "--ffs-exit-codes", "--deletion", "permanent"]
    held, samples = [], []
    item = left / "item"
    item.write_text("0")
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as server:
        server.bind(str(base / "pipes"))
        server.settimeout(10)
        with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, bufsize=0) as child:
            try:
                for n in range(rounds):
                    if n:
                        item.write_text(str(n))
                        os.utime(item, (1700000000 + n * 10,) * 2)
                        os.utime(trigger / "wake", (1700000000 + n * 10,) * 2)
                    assert select.select([child.stdout], [], [], 15)[0], n
                    data = json.loads(child.stdout.readline())
                    assert data["syncResult"] == "success", data
                    assert (right / "item").read_text() == str(n), (n, data)
                    _, fds, _, _ = socket.recv_fds(server, 1, 1)
                    assert len(fds) == 1
                    held.extend(fds)
                    sleep(.05)
                    sample(child, samples)
                child.send_signal(signal.SIGINT)
                assert child.wait(timeout=10) == 3
            finally:
                for fd in held:
                    os.close(fd)
                if child.poll() is None:
                    child.kill()
    check(samples)


parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--rounds", type=int, default=50)
parser.add_argument("--files", type=int, default=100000)
parser.add_argument("--only", choices=["mirror", "two-way", "realtime", "hooks"])
args = parser.parse_args()
exe, rounds, files = args.bin.absolute(), args.rounds, args.files
if rounds < 15 or files < 1 or (rounds > 200 and args.only not in ("realtime", "hooks")):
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
        if args.only == "hooks":
            continue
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
    if args.only == "hooks":
        hooks()
