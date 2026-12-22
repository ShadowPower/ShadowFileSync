"""Loopback FTP integration. Requires pyftpdlib. No external servers or credentials."""
import argparse
from check_native_volumes import foreign_marker
import json
import logging
import os
import shutil
import signal
from pathlib import Path
import subprocess
import tempfile
import threading
from time import sleep

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler, TLS_FTPHandler
from pyftpdlib.servers import FTPServer

parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
parser.add_argument("--portable", action="store_true", help="Run cross-platform CLI checks without POSIX signals or TLS tools")
parser.add_argument("--edits", action="store_true")
parser.add_argument("--edits-only", action="store_true", help="Run only the portable Rust integration test")
parser.add_argument("--wine-test", type=Path, help="Windows unit test binary to run with Wine")
parser.add_argument("--desktop", action="store_true", help="Exercise F5 and browse via xdotool on X11")
args = parser.parse_args()
if os.name == "nt" and not args.bin.suffix:
    args.bin = args.bin.with_suffix(".exe")
logging.disable(logging.INFO)

with tempfile.TemporaryDirectory(prefix="sfs-ftp-") as tmp:
    home = Path(tmp)
    local = home / "work"
    remote = home / "server" / "data"
    local.mkdir()
    remote.mkdir(parents=True)
    auth = DummyAuthorizer()
    auth.add_user("fixture", "test-only", str(remote.parent), perm="elradfmwMT")

    staged = threading.Event()
    waiting = threading.Event()
    renewed = threading.Event()
    resume = threading.Event()

    class Handler(FTPHandler):
        authorizer = auth
        fault = None
        drop_heartbeat = False
        retry_heartbeat = False
        gates = {}

        def wait_for_peer(self, command, path, operation):
            # The server uses a single event loop. Defer the first reply until
            # another pair reaches the same stage on an independent connection.
            item = Path(path)
            if (item.name != "gate" or item.parent.name not in ("parallel-a", "parallel-b")
                    or command not in Handler.gates):
                return False
            first = Handler.gates[command]
            if first is None:
                Handler.gates[command] = (item.parent, operation, path)
            else:
                parent, pending, original = Handler.gates.pop(command)
                assert parent != item.parent
                pending(original)
                operation(path)
            return True

        def ftp_RETR(self, path):
            if self.fault == "deny-dual" and Path(path).name == "ftp-name":
                self.respond("550 File unavailable.")
                return
            if self.fault == "late-lock" and Path(path).name == "download":
                Handler.fault = None
                Path(path).with_name("sync.ffs_lock").write_bytes(b"another writer")
            return super().ftp_RETR(path)

        def ftp_MLST(self, path):
            if self.fault == "hidden-target" and Path(path).name == "collision" and Path(path).exists():
                self.respond("550 Access denied.")
                return
            if self.wait_for_peer("MLST", path, super().ftp_MLST):
                return
            # Simulate a case-insensitive volume even on a Linux host.
            item = Path(path)
            if item.parent.name.startswith("spelling-") and item.name.lower() == "draft.txt":
                for child in item.parent.iterdir():
                    if child.name.lower() == "draft.txt":
                        return super().ftp_MLST(str(child))
            if self.fault == "parent-retry" and Path(path).name == "parent-retry" and Path(path).is_dir():
                Handler.fault = None
                Path(path).with_name("sync.ffs_lock").write_bytes(b"busy")
                self.close()
                return
            if self.fault == "read-created" and Path(path).name == "after-mkdir" and Path(path).is_dir():
                Handler.fault = None
                self.close()
                return
            return super().ftp_MLST(path)

        def ftp_MKD(self, path):
            if self.wait_for_peer("MKD", path, super().ftp_MKD):
                return
            if self.fault == "wait-cancel" and Path(path).name == ".shadowfilesync-lock.sfs_tmp":
                waiting.set()
            if (self.fault == "parent-handoff" and Path(path).name == ".shadowfilesync-lock.sfs_tmp"
                    and Path(path).parent.name == "parent-handoff"):
                Handler.fault = None
                Path(path).parent.with_name("sync.ffs_lock").write_bytes(b"busy")
            if self.fault == "drop-first-beat" and Path(path).name.startswith("sfs-heartbeat-v1-"):
                Handler.fault = None
                self.fs.mkdir(path)
                self.close()
                return
            if self.fault == "unconfirmed" and Path(path).name == "unconfirmed":
                Handler.fault = None
                self.fs.mkdir(path)
                self.close()
                return
            if self.fault == "occupied" and Path(path).name == ".shadowfilesync-lock.sfs_tmp" and Path(path).parent.name == "occupied":
                Handler.fault = None
                Path(path).with_name("foreign").write_bytes(b"keep")

            if self.fault == "lock-released" and Path(path).name == ".shadowfilesync-lock.sfs_tmp":
                Handler.fault = None
                Path(path).rmdir()
                self.respond("550 Lock was busy.")
                return
            if self.fault in ("mkdir", "mkdir-once") and Path(path).name == "blocked":
                if self.fault == "mkdir-once":
                    Handler.fault = None
                    self.respond("451 Temporary directory failure.")
                else:
                    self.respond("550 Directory unavailable.")
                return
            return super().ftp_MKD(path)

        def ftp_RMD(self, path):
            if self.fault == "renew-at-takeover" and Path(path).name.startswith("sfs-heartbeat-v1-"):
                Handler.fault = None
                successor = Path(path).rename(Path(path).with_name("sfs-heartbeat-v1-" + "c" * 32))

                def finish_owner():
                    successor.rmdir()
                    successor.parent.rmdir()
                    renewed.set()

                threading.Timer(1.5, finish_owner).start()
                self.respond("550 Heartbeat has already changed.")
                return
            if self.fault == "drop-rmd" and Path(path).name == "empty":
                self.fs.rmdir(path)
                Handler.fault = None
                self.close()
                return
            return super().ftp_RMD(path)

        delete_attempts = {}

        def ftp_DELE(self, path):
            if Path(path).parent.name == "delete-tests":
                name = Path(path).name
                self.delete_attempts[name] = self.delete_attempts.get(name, 0) + 1
                if self.delete_attempts[name] == 1:
                    if name == "drop":
                        self.fs.remove(path)
                        self.close()
                        return
                    if name == "change":
                        at = Path(path).stat().st_mtime_ns
                        Path(path).write_bytes(b"changed")
                        os.utime(path, ns=(at, at))
                    self.respond("451 Temporary delete failure.")
                    return
            if Path(path).name == "victim" and self.fault in (
                    "drop-dele", "deny-dele", "retry-dele", "replace-dele"):
                fault, Handler.fault = self.fault, None
                if fault == "drop-dele":
                    self.fs.remove(path)
                    self.close()
                elif fault == "deny-dele":
                    self.respond("550 Deletion denied.")
                else:
                    if fault == "replace-dele":
                        old = os.stat(path)
                        Path(path).write_bytes(b"X" * old.st_size)
                        os.utime(path, ns=(old.st_atime_ns, old.st_mtime_ns))
                    self.respond("451 Temporary delete failure.")
                return
            if self.fault == "cleanup" and Path(path).name.endswith(".sfs_tmp"):
                Handler.fault = None
                self.respond("550 Backup cleanup denied.")
                return
            return super().ftp_DELE(path)

        manual_attempts = {}

        def ftp_RNTO(self, path):
            if Path(path).parent.name == "rename-tests":
                name = Path(path).name
                self.manual_attempts[name] = self.manual_attempts.get(name, 0) + 1
                if self.manual_attempts[name] == 1:
                    source, self._rnfr = Path(self._rnfr), None
                    if name == "drop-new":
                        self.fs.rename(str(source), path)
                        self.close()
                        return
                    if name == "change-new":
                        at = source.stat().st_mtime_ns
                        source.write_bytes(b"changed")
                        os.utime(source, ns=(at, at))
                    self.respond("451 Temporary rename failure.")
                    return
            if self.fault == "noop-move" and Path(path).name == "Draft.txt":
                Handler.fault = self._rnfr = None
                self.respond("250 Rename acknowledged without change.")
                return
            if self.fault in ("drop-move", "retry-move", "deny-move", "changed-move") and Path(path).name in ("move-to", "Draft.txt", "Child"):
                fault, Handler.fault = self.fault, None
                source, self._rnfr = Path(self._rnfr), None
                if fault == "drop-move":
                    self.fs.rename(str(source), path)
                    self.close()
                    return
                if fault == "changed-move":
                    at = source.stat().st_mtime_ns
                    source.write_bytes(b"X" * source.stat().st_size)
                    os.utime(source, ns=(at, at))
                self.respond("550 Move denied." if fault == "deny-move" else "451 Temporary move failure.")
                return
            if self.retry_heartbeat and Path(path).name.startswith("sfs-heartbeat-v1-"):
                self._rnfr = None
                Handler.retry_heartbeat = False
                self.respond("451 Temporary renewal failure.")
                return
            if self.drop_heartbeat and Path(path).name.startswith("sfs-heartbeat-v1-"):
                self.fs.rename(self._rnfr, path)
                Handler.drop_heartbeat = False
                self.close()
                return
            if ((self.fault == "drop-archive" and Path(self._rnfr).name == "ack")
                    or (self.fault == "drop-backup" and self._rnfr.endswith("ffs_db"))
                    or (self.fault == "drop-index" and self._rnfr.endswith("retention-v1.json"))):
                self.fs.rename(self._rnfr, path)
                Handler.fault = None
                self.close()
                return
            if (self.fault in ("drop-publish", "drop-history", "drop-receipts", "drop-corrupt")
                    and self._rnfr.endswith(".sfs_tmp")
                    and ((self.fault == "drop-history" and path.endswith("ffs_db"))
                         or (self.fault == "drop-receipts" and path.endswith("retention-v1.json"))
                         or (self.fault in ("drop-publish", "drop-corrupt") and Path(path).name == "ack"))):
                # Complete RNTO, but disconnect before the 250 reply. On
                # one pass substitute a file with identical size and time.
                self.fs.rename(self._rnfr, path)
                if self.fault == "drop-corrupt":
                    at = Path(path).stat().st_mtime_ns
                    Path(path).write_bytes(b"X" * Path(path).stat().st_size)
                    os.utime(path, ns=(at, at))
                Handler.fault = None
                self.close()
                return
            if self.fault == "deny-catalog" and path.endswith("retention-v1.json"):
                Handler.fault = None
                self._rnfr = None
                self.respond("550 Catalog publish denied.")
                return
            if self.fault == "history" and Path(path).name.endswith("ffs_db"):
                Handler.fault = None
                self.respond("550 History publish failed.")
                return
            if self.fault == "commit" and Path(path).name == "change" and self._rnfr.endswith(".sfs_tmp"):
                Handler.fault = None
                self._rnfr = None
                self.respond("550 Test commit failure.")
                return
            return super().ftp_RNTO(path)

        def ftp_MFMT(self, path, timeval):
            if self.fault == "hidden-target":
                Path(path).with_name("collision").write_bytes(b"concurrent")
            if self.fault == "cancel":
                staged.set()
                resume.wait(10)
            if self.fault == "temporary":
                Handler.fault = None
                self.respond("451 Test transient failure.")
                return
            if self.fault == "timestamp":
                self.respond("550 Test timestamp failure.")
                return
            if self.fault == "lost-lock":
                shutil.rmtree(remote / ".shadowfilesync-lock.sfs_tmp")
            return super().ftp_MFMT(path, timeval)

    server = FTPServer(("127.0.0.1", 0), Handler)
    port = server.socket.getsockname()[1]
    thread = threading.Thread(target=server.serve_forever, kwargs={"timeout": .05}, daemon=True)
    thread.start()
    account = f"fixture@127.0.0.1:{port}"
    uri = f"ftp://{account}/data"
    env = {**os.environ, "HOME": tmp, "XDG_DATA_HOME": str(home / "prefs"),
           "SFS_FTP_ACCOUNT": account + "|false", "SFS_FTP_PASSWORD": "test-only"}

    def sync(*options, paths=None, ok=True, timeout=30):
        if not args.desktop:
            env.setdefault("SFS_DATA_DIR", str(home / "default-client"))
        command = [args.bin.absolute(), *(paths or [local, uri]), "--json", "--details", *options]
        proc = subprocess.run(command, env=env, timeout=timeout, capture_output=True)
        assert (proc.returncode == 0) == ok, (proc.returncode, proc.stdout.decode(), proc.stderr.decode())
        assert b"test-only" not in proc.stdout + proc.stderr
        return json.loads(proc.stdout) if ok or proc.stdout else None

    try:
        if args.desktop:
            ui_env = {**env, "XDG_SESSION_TYPE": "x11", "WINIT_X11_SCALE_FACTOR": "1",
                      "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "desktop")}
            for key in ("SFS_FTP_ACCOUNT", "SFS_FTP_PASSWORD", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
                ui_env.pop(key, None)
            prefs = home / "desktop" / "shadowfilesync" / "tasks.json"
            prefs.parent.mkdir(parents=True)
            prefs.write_text(json.dumps({"jobs": [{"name": "FTP", "pairs": [
                {"left": str(local), "right": f"ftp://{account}/|pwprompt"}]}]}))

            def xdo(*commands):
                return subprocess.check_output(["xdotool", *map(str, commands)], env=ui_env, timeout=10)

            with subprocess.Popen([args.bin.absolute()], env=ui_env) as child:
                try:
                    win = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                              "--name", "ShadowFileSync").splitlines()[-1].decode()
                    sleep(.6)
                    xdo("windowfocus", win, "key", "F5")
                    sleep(.6)
                    xdo("type", "test-only")
                    for x, y in [(1160, 393), (992, 469), (1152, 743)]:
                        sleep(.6)
                        xdo("mousemove", "--window", win, x, y, "click", 1)
                    sleep(1.4)
                    saved = prefs.read_text()
                    assert "test-only" not in saved
                    state = json.loads(saved)
                    assert state["jobs"][0]["pairs"][0]["right"] == uri + "|pwprompt"
                    assert "比较完成" in state["records"][0]["message"]
                    print("Passed: F5 prompt, browse, resume and save without password")
                    xdo("key", "F8")
                    win = xdo("search", "--sync", "--onlyvisible", "--all", "--pid", child.pid,
                              "--name", ".+ShadowFileSync").splitlines()[-1].decode()
                    xdo("windowfocus", win)
                    for x, y in [(74, 271), (745, 207), (482, 155), (819, 665), (837, 677)]:
                        sleep(.55)
                        xdo("mousemove", "--window", win, x, y, "click", 1)
                        if y == 155:
                            xdo("type", "localhost")
                    sleep(1.2)
                    job = json.loads(prefs.read_text())["jobs"][0]
                    assert job["protection"]["folder"] == "ftp://anonymous@localhost:21/|ssl"
                    assert job["pairs"][0]["right"] == uri + "|pwprompt"
                    assert "test-only" not in prefs.read_text()
                    print("Passed: F8 vault browser leaves synchronization endpoints unchanged")
                finally:
                    child.terminate()
            # Load only preferences, with no task references in the XML.
            # The active job and its right side must remain unchanged.
            source = home / "copy-source"
            (source / "nested").mkdir(parents=True)
            (source / "nested" / "one.txt").write_text("user selection")
            output = remote.parent / "gui" / "out"
            (output / "nested").mkdir(parents=True)
            (output / "nested" / "one.txt").write_text("old")
            prefs.write_text(json.dumps({"jobs": [{"name": "Export", "pairs": [
                {"left": str(source), "right": ""}]}]}))
            global_xml = home / "GlobalSettings.xml"
            global_xml.write_text(
                '<FreeFileSync XmlType="GLOBAL"><MainDialog>'
                '<ManualCopyTo KeepRelativePaths="true" OverwriteIfExists="true">'
                f'<FolderHistory TargetFolder="ftp://{account}/gui/out|pass64=test-only" LastSelected="/last"/>'
                '</ManualCopyTo></MainDialog></FreeFileSync>')
            ui_env.update(SFS_FTP_ACCOUNT=account + "|false", SFS_FTP_PASSWORD="test-only")
            with subprocess.Popen([args.bin.absolute(), global_xml], env=ui_env) as child:
                try:
                    win = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                              "--name", "ShadowFileSync").splitlines()[-1].decode()

                    def click(x, y):
                        xdo("mousemove", "--window", win, x, y, "click", 1)
                        sleep(.5)

                    sleep(.7)
                    xdo("windowfocus", win)
                    click(769, 115)
                    click(1158, 744)
                    sleep(.7)
                    saved = json.loads(prefs.read_text())
                    assert len(saved["jobs"]) == 1 and saved["jobs"][0]["name"] == "Export"
                    assert saved["copy_to"] == {"relative": True, "overwrite": True,
                                               "destination": f"ftp://{account}/gui/out|pwprompt",
                                               "last_selected": "/last"}
                    xdo("key", "F5")
                    sleep(1)
                    click(350, 352)
                    xdo("key", "ctrl+t")
                    sleep(.6)
                    click(820, 573)
                    sleep(1.3)
                    assert (output / "nested" / "one.txt").read_text() == "user selection"
                    assert "test-only" not in prefs.read_text()
                    assert "复制完成" in json.loads(prefs.read_text())["records"][0]["message"]
                    print("Passed: standalone ManualCopyTo preferences and Ctrl+T remote overwrite")
                finally:
                    child.terminate()
            multi_ui = remote.parent / "editor-ui"
            multi_ui.mkdir()
            for name in ("one.txt", "two.txt"):
                (multi_ui / name).write_text("old")
            helper = home / "remote-editor-test.py"
            helper.write_text("import sys, pathlib, time\n"
                              "assert len(sys.argv) == 3\n"
                              "for path in sys.argv[1:]: pathlib.Path(path).write_text('saved')\n"
                              "pathlib.Path(__file__).with_suffix('.ready').touch()\n"
                              "for _ in range(100):\n"
                              "    if pathlib.Path(__file__).with_suffix('.done').exists(): break\n"
                              "    time.sleep(.1)\n"
                              "else: sys.exit(1)\n")
            prefs.write_text(json.dumps({"external_apps": [["Batch", f'python3 "{helper}" %local_paths%']],
                                         "jobs": [{"name": "Remote", "pairs": [
                                             {"left": f"ftp://{account}/editor-ui", "right": ""}]}]}))
            with subprocess.Popen([args.bin.absolute()], env=ui_env) as child:
                try:
                    win = xdo("search", "--sync", "--onlyvisible", "--pid", child.pid,
                              "--name", "ShadowFileSync").splitlines()[-1].decode()
                    sleep(.8)
                    xdo("windowfocus", win, "key", "F5")
                    sleep(1)
                    click(362, 326)
                    xdo("key", "ctrl+a", "key", "ctrl+e")
                    sleep(.6)
                    click(745, 364)
                    click(567, 462)
                    click(392, 514)
                    assert not helper.with_suffix(".ready").exists()
                    click(392, 594)
                    click(816, 637)
                    for _ in range(50):
                        if helper.with_suffix(".ready").exists():
                            break
                        sleep(.1)
                    assert helper.with_suffix(".ready").exists()
                    if b"windowquit" in subprocess.run(["xdotool", "help"], capture_output=True).stdout:
                        xdo("windowquit", win)
                        sleep(.45)
                        assert child.poll() is None
                    files = [multi_ui / name for name in ("one.txt", "two.txt")]
                    assert all(p.read_text() == "old" for p in files)
                    helper.with_suffix(".done").touch()
                    for _ in range(60):
                        if all(p.exists() and p.read_text() == "saved" for p in files):
                            break
                        sleep(.1)
                    assert all(p.read_text() == "saved" for p in files)
                    for p in files:
                        assert [v.read_text() for v in (multi_ui / ".shadowfilesync").rglob(p.name)] == ["old"]
                    print("Passed: Ctrl+E multi-file confirmation, foreground editor wait and versioned write-back")
                finally:
                    child.terminate()
        (remote.parent / "vault").mkdir()
        if args.edits or args.edits_only or args.wine_test:
            old_dirs = remote.parent / "empty-source"
            (old_dirs / "2025-09-12 120000/remote/empty").mkdir(parents=True)
            (old_dirs / "2025-09-12 120000/hidden").mkdir()
            (old_dirs / "2025-09-12 120000/hidden/sync.ffs_db").write_bytes(b"hidden")
            (old_dirs / "plain").mkdir()
            empty_dest = remote.parent / "empty-dest"
            empty_dest.mkdir()
            legacy = remote.parent / "vault" / "2025-09-12 120000" / "old.txt"
            legacy.parent.mkdir()
            legacy.write_text("legacy")
            renames = remote.parent / "rename-tests"
            deletes = remote.parent / "delete-tests"
            deletes.mkdir()
            renames.mkdir()
            for name in ("drop", "retry", "change"):
                (renames / name).write_bytes(b"initial")
                (deletes / name).write_bytes(b"initial")
            folder = remote.parent / "edits" / "sub"
            folder.mkdir(parents=True)
            (folder / "a").write_text("example")
            (folder / "b").write_text("existing")
            editor = remote.parent / "editor"
            editor.mkdir()
            (editor / "edit.txt").write_text("initial")
            multi = remote.parent / "multi"
            for part in ("first", "second"):
                (multi / part).mkdir(parents=True)
                (multi / part / "same name.txt").write_text(part)
            rollback = remote.parent / "rollback"
            rollback.mkdir()
            (rollback / "change").write_text("original")
            Handler.fault = "commit"
            Handler.retry_heartbeat = Handler.drop_heartbeat = True
            command = (["wine", args.wine_test, "loopback_ftp_edits", "--ignored"] if args.wine_test else
                       ["cargo", "test", "--locked", "loopback_ftp_edits", "--", "--ignored"])
            subprocess.run(command,
                           env={**os.environ, "SFS_FIXTURE_PORT": str(port),
                                "SFS_FTP_ACCOUNT": account + "|false", "SFS_FTP_PASSWORD": "test-only"},
                           check=True)
            assert Handler.delete_attempts == {"drop": 1, "retry": 2, "change": 1}
            assert {v.name: v.read_bytes() for v in deletes.iterdir()} == {"change": b"changed"}
            print("Passed: manual FTP deletion after lost reply, 451 retry and same-time replacement")
            assert Handler.manual_attempts == {"drop-new": 1, "retry-new": 2, "change-new": 1}
            assert {v.name: v.read_bytes() for v in renames.iterdir()} == {
                "drop-new": b"initial", "retry-new": b"initial", "change": b"changed"}
            print("Passed: manual FTP rename after lost reply, 451 retry and same-time replacement")
            assert not Handler.retry_heartbeat and not Handler.drop_heartbeat
            print("Passed: FTP lease retained after transient renewal failure and lost retry response")
            assert (editor / "edit.txt").read_text().strip() == ("edited" if os.name == "posix" and not args.wine_test else "changed")
            assert "initial" in [file.read_text() for file in (editor / ".shadowfilesync").rglob("edit.txt")]
            print("Passed: remote editor write-back, retained original and rejected stale copy")
            for part, final in (("first", "partial"), ("second", "concurrent")):
                assert (multi / part / "same name.txt").read_text().strip() == final
                versions = [v.read_text().strip() for v in (multi / ".shadowfilesync").rglob("same name.txt")
                            if v.parent.name == part]
                assert sorted(versions) == sorted([part, "single", "batch"]), (part, versions)
            assert not list(multi.rglob("*.sfs_tmp"))
            print("Passed: per-item and batch remote editor, equal names, failed exit and stale session recovery")
            assert not folder.exists()
            assert Handler.fault is None and (rollback / "change").read_text() == "original"
            export = remote.parent / "export"
            for base in (export / "new/sub", export / "flat", remote.parent / "edits/collection/new"):
                tree = base if base.name == "flat" else base / "local"
                assert (tree / "one.txt").read_text() == "local copy"
                assert (tree / "empty").is_dir()
                assert (base / "old.txt").read_text() == "legacy"
                assert (base / "远端.txt").read_text() == "third value"
            assert not list(remote.parent.rglob("*.sfs_tmp"))
            assert (remote.parent / "copy-missing/peer/sub/one.txt").read_text() == "local copy"
            print("Passed: mixed FTP export, new nested destination, flat folders and rollback")
            print("Passed: mixed export into disjoint FTP subtree and creation of missing peer")
            assert legacy.read_text() == "legacy"
            assert (empty_dest / "remote/empty").is_dir()
            assert not (empty_dest / "changed").exists()
            assert (empty_dest / "tree/empty").is_dir()
            alternate, = (empty_dest / "tree").glob("empty (*)")
            assert alternate.is_dir() and not list(alternate.iterdir())
            assert (old_dirs / "2025-09-12 120000/remote/empty").is_dir()
            print("Passed: FTP legacy empty folder restore in both directions and remote to remote")
            assert (remote.parent / "edits" / "from-local.txt").read_text() == "legacy local"
            print("Passed: manual FTP operations, native and FreeFileSync archive restore")
            if args.edits_only or args.wine_test:
                raise SystemExit(0)
        # An FFS writer on a mounted share uses a v3 file instead of MKD.
        # Wait for the application itself to report waiting before release.
        hidden = remote.parent / "hidden"
        hidden.mkdir()
        hidden_source = home / "hidden-source"
        hidden_source.mkdir()
        (hidden_source / "collision").write_bytes(b"initial")
        Handler.fault = "hidden-target"
        sync("--apply", "--mode", "mirror", paths=[hidden_source, f"ftp://{account}/hidden"], ok=False)
        Handler.fault = None
        assert (hidden / "collision").read_bytes() == b"concurrent"
        assert not list(hidden.rglob("*.sfs_tmp"))
        print("Passed: FTP MLST 550 cannot overwrite a concurrent visible target")

        ffs_dir = remote.parent / "ffs-wait"
        ffs_dir.mkdir()
        ffs_peer = home / "ffs-peer"
        ffs_peer.mkdir()
        (ffs_peer / "after").write_bytes(b"after release")
        ffs_pair = [ffs_peer, f"ftp://{account}/ffs-wait"]
        marker = ffs_dir / ".SYNC.FFS_LOCK"
        data = foreign_marker()
        marker.write_bytes(data)
        assert sync("--mode", "mirror", paths=ffs_pair)["totalItems"] == 1
        from time import monotonic
        command = [args.bin.absolute(), *ffs_pair, "--apply", "--mode", "mirror", "--json", "--ffs-exit-codes"]
        scenarios = ["peer-locked", "released"]
        if not args.portable:
            scenarios.insert(0, "cancel")
        peer_lock = ffs_peer / "sync.ffs_lock"
        for scenario in scenarios:
            log = home / "ffs-wait.log"
            with log.open("wb") as err, subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=err) as proc:
                try:
                    start = monotonic()
                    while "正在等待远程 FreeFileSync".encode() not in log.read_bytes():
                        assert proc.poll() is None and monotonic() - start < 10, log.read_bytes()
                        sleep(.05)
                    assert marker.read_bytes() == data and not (ffs_dir / "after").exists()
                    assert not list(ffs_dir.glob("*.sfs_tmp"))
                    if scenario == "cancel":
                        proc.send_signal(signal.SIGINT)
                    else:
                        if scenario == "peer-locked":
                            peer_lock.write_bytes(data)
                        marker.unlink()
                    out, _ = proc.communicate(timeout=10)
                    expected = {"cancel": 3, "released": 0, "peer-locked": 2}
                    assert proc.returncode == expected[scenario], (out, log.read_bytes())
                    if scenario == "cancel":
                        assert marker.read_bytes() == data and not (ffs_dir / "after").exists()
                    elif scenario == "peer-locked":
                        assert peer_lock.read_bytes() == data and not (ffs_dir / "after").exists()
                        peer_lock.unlink()
                        marker.write_bytes(data)
                        print("Passed: peer locked during FTP v3 wait blocks the pending upload")
                finally:
                    if proc.poll() is None:
                        proc.kill()
        assert (ffs_dir / "after").read_bytes() == b"after release"
        print("Passed: FTP hidden v3 lock on target, preview without waiting and release")
        if not args.portable:
            print("Passed: cancellation during FTP v3 wait preserves the other writer")
            marker.write_bytes(data)
            start = monotonic()
            sync("--mode", "mirror", "--apply", paths=ffs_pair, ok=False)
            assert monotonic() - start >= 12 and marker.read_bytes() == data
            marker.unlink()
            print("Passed: unrenewed remote v3 marker preserved without kernel lock access")

        late = remote.parent / "late"
        late.mkdir()
        (late / "download").write_text("new")
        mirror = home / "mirror"
        mirror.mkdir()
        (mirror / "keep").write_text("old content")
        Handler.fault = "late-lock"
        sync("--mode", "mirror", "--apply", paths=[f"ftp://{account}/late", mirror], ok=False)
        assert Handler.fault is None and (mirror / "download").read_text() == "new"
        assert (mirror / "keep").read_text() == "old content"
        assert (late / "sync.ffs_lock").read_bytes() == b"another writer"
        assert not (mirror / "sync.ffs_lock").exists()
        print("Passed: late FreeFileSync lock on FTP source blocks pending mirror deletion")

        fresh = home / "new-source"
        fresh.mkdir()
        new_uri = f"ftp://{account}/new/blocked"
        new_root = remote.parent / "new/blocked"
        pair = [fresh, new_uri]
        assert sync("--mode", "mirror", paths=pair)["foldersToCreate"] == [new_uri]
        assert not new_root.parent.exists()
        sync("--mode", "mirror", "--apply", paths=pair[::-1], ok=False)
        assert not new_root.parent.exists()
        Handler.fault = "mkdir-once"
        sync("--mode", "mirror", "--apply", "--retry", "1", "--retry-delay", "0", paths=pair)
        assert new_root.is_dir() and Handler.fault is None
        (fresh / "file").write_text("new")
        new_root.rmdir()
        new_root.touch()
        sync("--apply", paths=pair, ok=False)
        new_root.unlink()
        sync("--mode", "mirror", "--apply", paths=pair)
        assert (new_root / "file").read_text() == "new"
        assert not list(remote.parent.rglob("*.sfs_tmp"))
        print("Passed: FTP nested root preview, missing source, collision and retry")
        for suffix in ["after-mkdir", "one/after-mkdir/two"]:
            Handler.fault = "read-created"
            result = sync("--apply", "--mode", "mirror", "--retry", "1", "--retry-delay", "0",
                          paths=[fresh, f"ftp://{account}/resume/{suffix}"])
            assert Handler.fault is None and result["retryCount"] == 1, result
            assert (remote.parent / "resume" / suffix / "file").read_text() == "new"
        for fault in ("unconfirmed", "occupied"):
            Handler.fault = fault
            sync("--apply", "--mode", "mirror", "--retry", "1", "--retry-delay", "0",
                 paths=[fresh, f"ftp://{account}/resume/{fault}"], ok=False)
            candidate = remote.parent / "resume" / fault
            assert Handler.fault is None and not (candidate / "file").exists()
            if fault == "occupied":
                assert (candidate / "foreign").read_bytes() == b"keep"
        for fault in ("parent-retry", "parent-handoff"):
            Handler.fault = fault
            suffix = fault + ("/child" if fault == "parent-retry" else "")
            sync("--apply", "--mode", "mirror", "--retry", "1", "--retry-delay", "0",
                 paths=[fresh, f"ftp://{account}/resume/{suffix}"], ok=False)
            parent = remote.parent / "resume"
            assert Handler.fault is None and not list((parent / fault).iterdir())
            assert (parent / "sync.ffs_lock").read_bytes() == b"busy"
            (parent / "sync.ffs_lock").unlink()
        print("Passed: late FreeFileSync parent lock blocks retry and leaf lock handoff")
        Handler.fault = "drop-first-beat"
        sync("--mode", "mirror", "--apply", paths=[fresh, f"ftp://{account}/resume/beat"])
        assert Handler.fault is None and (remote.parent / "resume/beat/file").read_text() == "new"
        assert not list(remote.parent.rglob("*.sfs_tmp"))
        print("Passed: acknowledged directory retry, refused unconfirmed or occupied roots and lost initial heartbeat reply")
        seed = remote.parent / "seed"
        empty = remote.parent / "empty-mirror-source"
        old = remote.parent / "old-destination"
        for directory in (seed, empty, old):
            directory.mkdir()
        (seed / "photo").write_text("new")
        (old / "before").write_text("backup")
        common = remote.parent / "common"
        multi_cfg = home / "siblings.json"
        pairs = []
        for suffix in ("a", "b"):
            src = "parallel-src-" + suffix
            dst = "parallel-" + suffix
            (remote.parent / src / "gate").mkdir(parents=True)
            (remote.parent / dst).mkdir()
            pairs.append({"left": f"ftp://{account}/{src}", "right": f"ftp://{account}/{dst}",
                          "local": {"io": {"workers": 2}}})
        multi_cfg.write_text(json.dumps({"mode": "mirror", "pairs": pairs}))
        Handler.gates = {"MLST": None, "MKD": None}
        sync("--apply", paths=[multi_cfg])
        assert not Handler.gates, Handler.gates
        assert all((remote.parent / f"parallel-{suffix}" / "gate").is_dir() for suffix in ("a", "b"))
        print("Passed: FTP pairs overlap during preflight and directory creation")
        multi_cfg.write_text(json.dumps({"mode": "mirror", "pairs": [
            {"left": f"ftp://{account}/seed", "right": f"ftp://{account}/common/live"},
            {"left": f"ftp://{account}/empty-mirror-source", "right": f"ftp://{account}/old-destination"}],
            "protection": {"deletion": "versions", "folder": f"ftp://{account}/common/after-mkdir"}}))
        preview = sync(paths=[multi_cfg])
        assert not common.exists() and len(preview["foldersToCreate"]) == 2, preview
        Handler.fault = "read-created"
        done = sync("--apply", "--retry", "1", "--retry-delay", "0", paths=[multi_cfg])
        assert Handler.fault is None and done["retryCount"] == 1, done
        assert (common / "live/photo").read_text() == "new"
        assert [f.read_text() for f in (common / "after-mkdir").rglob("before")] == ["backup"]
        assert not (old / "before").exists() and not list(remote.parent.rglob("*.sfs_tmp"))
        print("Passed: FTP sync root and version folder share a newly created parent across pairs")
        # A failed leaf does not invalidate a sibling or permit pending
        # mirror deletions. Only the confirmed common ancestor can be reused.
        (old / "preserve").write_text("original")
        split = remote.parent / "split"
        multi_cfg.write_text(json.dumps({"mode": "mirror", "pairs": [
            {"left": f"ftp://{account}/seed", "right": f"ftp://{account}/split/blocked"},
            {"left": f"ftp://{account}/seed", "right": f"ftp://{account}/split/sibling"},
            {"left": f"ftp://{account}/empty-mirror-source", "right": f"ftp://{account}/old-destination"}]}))
        Handler.fault = "mkdir"
        failed = sync("--apply", "--continue-on-error", "true", paths=[multi_cfg], ok=False)
        Handler.fault = None
        assert len(failed["fileErrors"]) == 1 and failed["processedItems"] == 1, failed
        assert not (split / "blocked").exists()
        assert (split / "sibling/photo").read_text() == "new"
        assert (old / "preserve").read_text() == "original"
        assert not list(remote.parent.rglob("*.sfs_tmp"))
        print("Passed: failed FTP root keeps siblings writable and blocks unrelated mirror deletion")
        sync("--apply",paths=pair)
        (fresh / "sub").mkdir()
        ident = (new_root / "file").stat().st_ino
        (fresh / "file").rename(fresh / "sub/changed")
        assert sync("--no-moves",paths=pair)["plannedMoves"] == 0
        move = sync("--apply",paths=pair)
        assert move["plannedMoves"] == 1 and move["processedBytes"] == 0, move
        assert (new_root / "sub/changed").stat().st_ino == ident
        ident = (fresh / "sub/changed").stat().st_ino
        (new_root / "sub/changed").rename(new_root / "returned")
        move = sync("--apply",paths=pair)
        assert move["plannedMoves"] == 1 and move["processedBytes"] == 0, move
        assert (fresh / "returned").stat().st_ino == ident
        assert sync(paths=pair)["totalItems"] == 0
        print("Passed: FTP two-way cross-directory moves without re-upload")
        for fault in ("drop-move", "retry-move", "deny-move", "changed-move"):
            src = home / fault
            src.mkdir()
            dst = remote.parent / fault
            endpoints = [src, f"ftp://{account}/{fault}"]
            (src / "move-from").write_bytes(b"original")
            (src / "preserve").write_text("keep")
            sync("--apply", paths=endpoints)
            old_id = (dst / "move-from").stat().st_ino
            (src / "move-from").rename(src / "move-to")
            (src / "preserve").unlink()
            (src / "independent").write_text("copy")
            Handler.fault = fault
            success = fault in ("drop-move", "retry-move")
            result = sync("--apply", "--retry", "1", "--retry-delay", "0",
                          "--continue-on-error", "true", paths=endpoints, ok=success)
            assert Handler.fault is None and result["plannedMoves"] == 1, result
            if success:
                assert result["retryCount"] == int(fault == "retry-move"), result
                assert (dst / "move-to").stat().st_ino == old_id
                assert not (dst / "move-from").exists() and not (dst / "preserve").exists()
            else:
                assert not (dst / "move-to").exists() and (dst / "preserve").read_text() == "keep"
                if fault == "deny-move":
                    assert (dst / "move-from").read_bytes() == b"original"
                    assert (dst / "independent").read_text() == "copy"
                    assert len(result["fileErrors"]) == 1, result
                    assert sync("--apply", paths=endpoints)["plannedMoves"] == 1
                else:
                    assert (dst / "move-from").read_bytes() == b"XXXXXXXX"
                    assert not result["fileErrors"], result
        print("Passed: FTP lost move acknowledgement, verified retry, skipped denial and changed original")
        for fault in ("drop-move", "retry-move", "deny-move", "changed-move", "noop-move"):
            label = "spelling-" + fault
            src, dst = home / label, remote.parent / label
            src.mkdir()
            dst.mkdir()
            endpoints = [src, f"ftp://{account}/{label}"]
            (src / "Draft.txt").write_bytes(b"original")
            (src / "independent").write_text("copy")
            shutil.copy2(src / "Draft.txt", dst / "draft.txt")
            old_id = (dst / "draft.txt").stat().st_ino
            (dst / "preserve").write_text("keep")
            Handler.fault = fault
            success = fault in ("drop-move", "retry-move")
            result = sync("--apply", "--mode", "mirror", "--retry", "1", "--retry-delay", "0",
                          "--continue-on-error", "true", paths=endpoints, ok=success)
            assert Handler.fault is None and result["plannedMoves"] == 1, result
            names = {p.name for p in dst.iterdir()}
            if success:
                assert result["retryCount"] == int(fault == "retry-move"), result
                assert (dst / "Draft.txt").stat().st_ino == old_id
                assert "Draft.txt" in names and "draft.txt" not in names and "preserve" not in names
                assert sync("--mode", "mirror", paths=endpoints)["totalItems"] == 0
            else:
                assert "Draft.txt" not in names and "draft.txt" in names
                assert (dst / "preserve").read_text() == "keep"
                if fault in ("deny-move", "noop-move"):
                    assert (dst / "draft.txt").read_bytes() == b"original"
                    assert (dst / "independent").read_text() == "copy"
                    assert len(result["fileErrors"]) == 1, result
                else:
                    assert (dst / "draft.txt").read_bytes() == b"XXXXXXXX"
                    assert not result["fileErrors"], result
        print("Passed: FTP spelling-only rename after lost reply, retry, skip and same-stamp replacement")
        src, dst = home / "case-dirs", remote.parent / "case-dirs"
        (src / "Parent/Child").mkdir(parents=True)
        (dst / "parent/child").mkdir(parents=True)
        (src / "Sibling").mkdir()
        (dst / "sibling").mkdir()
        endpoints = [src, f"ftp://{account}/case-dirs"]
        Handler.fault = "deny-move"
        result = sync("--apply", "--mode", "mirror", "--continue-on-error", "true",
                      paths=endpoints, ok=False)
        assert Handler.fault is None and len(result["fileErrors"]) == 1, result
        assert (dst / "parent/child").is_dir() and (dst / "Sibling").is_dir()
        assert {p.name for p in dst.iterdir()} >= {"parent", "Sibling"}
        assert "child" in {p.name for p in (dst / "parent").iterdir()}
        assert sync("--apply", "--mode", "mirror", paths=endpoints)["plannedMoves"] == 2
        assert "Parent" in {p.name for p in dst.iterdir()}
        assert "Child" in {p.name for p in (dst / "Parent").iterdir()}
        print("Passed: failed FTP child spelling keeps parent unchanged and permits sibling rename")
        # Change the server inode as well as the name. A fresh connection
        # need not report the same unique fact. Require actual matching bytes.
        shutil.copy2(new_root / "returned", new_root / "different-id")
        (new_root / "returned").unlink()
        move = sync("--apply", paths=pair)
        assert move["plannedMoves"] == 1 and move["processedBytes"] == 0, move
        assert (fresh / "different-id").stat().st_ino == ident
        shutil.copy2(new_root / "different-id", new_root / "other")
        (new_root / "other").write_bytes(b"BAD")
        shutil.copystat(new_root / "different-id", new_root / "other")
        (new_root / "different-id").unlink()
        assert sync(paths=pair)["plannedMoves"] == 0
        print("Passed: changed FTP unique fact requires a unique byte-identical candidate")
        portable = ("--portable-history", "true")
        # pyftpdlib only advertises MLSD unique on POSIX.
        if os.name == "posix":
            twin_src = home / "twins"
            twin_src.mkdir()
            twin_peer = remote.parent / "twins"
            twins = [twin_src, f"ftp://{account}/twins"]
            for name in ["a", "b"]:
                (twin_src / name).write_text("identical")
                os.utime(twin_src / name, (1700000000, 1700000000))
            sync(*portable, "--apply", paths=twins)
            original = [(twin_src / name).stat().st_ino for name in ("a","b")]
            (twin_peer / "a").rename(twin_peer / "y")
            (twin_peer / "b").rename(twin_peer / "x")
            env["SFS_DATA_DIR"] = str(home / "ftp-move-device")
            moved = sync(*portable, "--apply", paths=twins)
            del env["SFS_DATA_DIR"]
            assert moved["plannedMoves"] == 2 and moved["processedBytes"] == 0, moved
            assert [(twin_src / name).stat().st_ino for name in ("y","x")] == original
            print("Passed: FTP unique facts match identical same-time files after switching devices")
            (twin_peer / "x").rename(twin_peer / "ftp-name")
            (twin_src / "x").rename(twin_src / "local-name")
            (twin_src / "new").write_text("independent")
            env["SFS_DATA_DIR"] = str(home / "ftp-dual-device")
            Handler.fault = "deny-dual"
            failed = sync(*portable, "--continue-on-error", "true", "--apply", paths=twins[::-1], ok=False)
            Handler.fault = None
            assert len(failed["fileErrors"]) == 1 and failed["processedItems"] == 1, failed
            assert not (twin_peer / "local-name").exists() and not (twin_src / "ftp-name").exists()
            assert (twin_peer / "new").read_text() == "independent"
            (twin_src / "more").write_text("another copy")
            dual = sync(*portable, "--skip-conflicts", "true", "--apply", paths=twins[::-1])
            del env["SFS_DATA_DIR"]
            assert dual["conflicts"] == 1 and dual["processedItems"] == 1, dual
            assert (twin_peer / "new").read_text() == "independent"
            assert not (twin_peer / "local-name").exists() and not (twin_src / "ftp-name").exists()
            print("Passed: concurrent FTP and local rename conflict after switching device and direction")
        # A server may assign a fresh unique fact after a reconnect even
        # when both users renamed the same file. Reverse the roots too.
        anchored = home / "anchored"
        anchored.mkdir()
        endpoint = remote.parent / "anchored"
        endpoints = [anchored, f"ftp://{account}/anchored"]
        (anchored / "base").write_bytes(b"shared")
        os.utime(anchored / "base", (1700000000,)*2)
        sync(*portable, "--apply", paths=endpoints)
        pin = home / "pin-inodes"
        pin.mkdir(exist_ok=True)
        (anchored / "base").rename(anchored / "local-name")
        os.link(endpoint / "base", pin / "anchored-base")
        shutil.copy2(endpoint / "base", endpoint / "remote-name")
        (endpoint / "base").unlink()
        env["SFS_DATA_DIR"] = str(home / "ftp-anchored-second")
        for order in [endpoints, endpoints[::-1]]:
            conflict = sync(*portable, paths=order)
            assert conflict["conflicts"] == 1 and conflict["totalItems"] == 0, conflict
        shutil.copy2(endpoint / "remote-name", endpoint / "duplicate")
        assert sync(*portable, paths=endpoints)["conflicts"] == 0
        (endpoint / "duplicate").unlink()
        (endpoint / "remote-name").write_bytes(b"edited")
        shutil.copystat(anchored / "local-name", endpoint / "remote-name")
        assert sync(*portable, paths=endpoints[::-1])["conflicts"] == 0
        del env["SFS_DATA_DIR"]
        print("Passed: concurrent FTP rename with changed ID, reversed roots and byte verification")
        # Simulate an FTP reconnect with new unique facts for every
        # file. Preserve both old inodes until both new files exist.
        reconnect = home / "reconnect"
        reconnect.mkdir()
        pair = [reconnect, f"ftp://{account}/reconnect"]
        for name in ("one", "two"):
            (reconnect / name).write_text(name)
            os.utime(reconnect / name, (1700000000,)*2)
        sync(*portable, "--apply", paths=pair)
        server_folder = remote.parent / "reconnect"
        original = [(reconnect / n).stat().st_ino for n in ("one","two")]
        for name, renamed in [("one","b"),("two","a")]:
            shutil.copy2(server_folder / name, server_folder / renamed)
        for name in ("one","two"):
            (server_folder / name).unlink()
        env["SFS_DATA_DIR"] = str(home / "ftp-reconnect-device")
        moved = sync(*portable, "--apply", paths=pair[::-1])
        assert moved["plannedMoves"] == 2 and moved["processedBytes"] == 0, moved
        assert [(reconnect / n).stat().st_ino for n in ("b","a")] == original
        assert (reconnect / "b").read_text() == "one" and (reconnect / "a").read_text() == "two"
        assert sync(*portable, paths=pair)["totalItems"] == 0
        del env["SFS_DATA_DIR"]
        print("Passed: FTP reconnect, changed unique facts, reversed roots and same-stamp moves")
        # Retire both FTP IDs again, this time with both names also
        # changed locally. Size and time alone cannot tell the pairs apart.
        content = (*portable, "--compare", "content")
        sync(*content, "--apply", paths=pair)
        for name in ("a", "b"):
            (reconnect / name).rename(reconnect / ("local-" + name))
            os.link(server_folder / name, pin / ("reconnect-" + name))
            shutil.copy2(server_folder / name, server_folder / ("ftp-" + name))
        for name in ("a", "b"):
            (server_folder / name).unlink()
        env["SFS_DATA_DIR"] = str(home / "ftp-mixed-client")
        for order in (pair, pair[::-1]):
            preview = sync(*content, paths=order)
            assert preview["conflicts"] == 2 and preview["totalItems"] == 0, preview
        shutil.copy2(server_folder / "ftp-a", server_folder / "duplicate")
        assert sync(*content, paths=pair)["conflicts"] == 1
        (server_folder / "duplicate").unlink()
        # An ID on the local side is authoritative even with a matching hash.
        shutil.copy2(reconnect / "local-b", reconnect / "replacement")
        (reconnect / "local-b").unlink()
        assert sync(*content, paths=pair)["conflicts"] == 1
        del env["SFS_DATA_DIR"]
        print("Passed: FTP same-time concurrent renames, changed remote IDs and local replacement")
        # A copied replacement on each server forces two fresh unique
        # facts. No stable ID or local cache remains on the next client.
        roots = [remote.parent / name for name in ("hash-a", "hash-b")]
        paths = [f"ftp://{account}/{path.name}" for path in roots]
        for i, path in enumerate(roots):
            path.mkdir()
            (path / "base").write_bytes(b"common")
            os.utime(path / "base", (1700000000 + i * 120,)*2)
        content = (*portable, "--compare", "content")
        sync(*content, "--apply", paths=paths)
        for path in roots:
            shutil.copy2(path / "base", path / path.name)
        for path in roots:
            (path / "base").unlink()
        env["SFS_DATA_DIR"] = str(home / "ftp-digest-client")
        for order in (paths, paths[::-1]):
            preview = sync(*content, paths=order)
            assert preview["conflicts"] == 1 and preview["totalItems"] == 0, preview
        for path in roots:
            (path / path.name).write_bytes(b"edited")
            os.utime(path / path.name, (1700000000 + roots.index(path) * 120,)*2)
        assert sync(*content, paths=paths)["conflicts"] == 0
        del env["SFS_DATA_DIR"]
        print("Passed: two independent FTP ID changes, portable hashes and same-size edits")
        shared = home / "shared"
        shared.mkdir()
        (shared / "photo").write_text("paired")
        endpoints = [shared, f"ftp://{account}/shared"]
        peer = remote.parent / "shared"
        sync(*portable, paths=endpoints)
        assert not peer.exists() and not list(shared.glob("*ffs_db"))
        sync(*portable, "--apply", paths=endpoints)
        db = [next(base.glob("*ffs_db")) for base in (shared,peer)]
        assert db[0].read_bytes().startswith(b"FreeFileSync")
        env["SFS_DATA_DIR"] = str(home / "device2")
        (peer / "photo").unlink()
        assert sync(*portable, paths=endpoints)["plannedDeletes"] == 1
        sync(*portable, "--apply", paths=endpoints)
        assert not (shared / "photo").exists()
        del env["SFS_DATA_DIR"]
        before = [file.read_bytes() for file in db]
        (shared / "second").write_text("rollback")
        Handler.fault = "history"
        sync(*portable, "--apply", paths=endpoints, ok=False)
        assert Handler.fault is None and [file.read_bytes() for file in db] == before
        assert not list(peer.glob("*.sfs_tmp"))
        Handler.fault = "cleanup"
        report = sync(*portable, "--apply", paths=endpoints)
        assert Handler.fault is None and report["warnings"] == 1 and report["cleanupWarnings"], report
        assert report["syncResult"] == "warning"
        assert sync(*portable, paths=endpoints)["totalItems"] == 0
        print("Passed: shared FTP paired history, independent device deletion and rollback")
        (shared / "second").write_text("first replacement")
        sync(*portable, "--apply", "--keep-max", "1", paths=endpoints)
        catalog = peer / ".shadowfilesync/retention-v1.json"
        assert len(json.loads(catalog.read_text())) == 1
        env["SFS_DATA_DIR"] = str(home / "device3")
        (shared / "second").write_text("next replacement value")
        sync(*portable, "--apply", "--keep-max", "1", paths=endpoints)
        del env["SFS_DATA_DIR"]
        saved = list((peer / ".shadowfilesync/versions").rglob("second"))
        assert len(saved) == 1 and saved[0].read_text() == "first replacement"
        print("Passed: shared remote retention with verified receipts across devices")
        for remote_store in (False, True):
            store = (remote.parent if remote_store else home) / "portable-vault"
            store.mkdir()
            location = f"ftp://{account}/portable-vault" if remote_store else store
            options = (*portable, "--apply", "--keep-max", "1", "--versions-dir", location)
            for idx in range(2):
                env["SFS_DATA_DIR"] = str(home / f"client-{remote_store}-{idx}")
                (shared / "second").write_text("shared" + "!" * (idx + 1))
                sync(*options, paths=endpoints)
            del env["SFS_DATA_DIR"]
            assert [p.read_text() for p in store.rglob("second")] == ["shared!"]
            assert not list(store.rglob("*.sfs_tmp"))
        print("Passed: shared retention in custom local and FTP vaults")
        # Start with unlimited retention, then configure the limit on a
        # separate installation with no pending transfers and no local index.
        for kind in ("internal", "ftp", "local"):
            label = "later-" + kind
            source = home / label
            (source / "sub").mkdir(parents=True)
            dest = remote.parent / label
            endpoints_later = [source, f"ftp://{account}/{label}"]
            vault = dest if kind == "internal" else (home if kind == "local" else remote.parent) / (label + "-vault")
            settings = [*portable, "--deletion", "versions"]
            if kind != "internal":
                settings += ["--versions-dir", vault if kind == "local" else f"ftp://{account}/{vault.name}"]
            for version in range(3):
                (source / "sub/item").write_text("value" + "!" * version)
                if version < 2:
                    sync(*settings, "--apply", paths=endpoints_later)
                    continue
                # A shared index failure after the overwrite must not lose
                # the new receipt. A clean preview must not publish it.
                ledger, = vault.rglob("retention-v1.json")
                previous = ledger.read_bytes()
                ledger.write_bytes(b"invalid")
                sync(*settings, "--apply", paths=endpoints_later, ok=False)
                assert (dest / "sub/item").read_text() == "value!!"
                assert ledger.read_bytes() == b"invalid"
                ledger.write_bytes(previous)
                if kind != "local":
                    Handler.fault = "deny-catalog"
                    sync(*settings, "--apply", paths=endpoints_later, ok=False)
                    assert Handler.fault is None and ledger.read_bytes() == previous
                    assert not list(vault.rglob("*.sfs_tmp"))
                assert sync(*settings, paths=endpoints_later)["totalItems"] == 0
                assert ledger.read_bytes() == previous
                result = sync(*settings, "--apply", paths=endpoints_later)
                assert result["processedItems"] == 0 and len(json.loads(ledger.read_bytes())) == 2, result
                print(f"Passed: {kind} receipt recovery on idle sync after shared index failure")
            # Include a deletion as well as overwrites in the shared catalog.
            (source / "sub/item").unlink()
            sync(*settings, "--apply", paths=endpoints_later)
            catalog, = vault.rglob("retention-v1.json")
            assert len(json.loads(catalog.read_text())) == 3
            stored = sorted((path.read_text(), path) for path in vault.rglob("item"))
            assert len(stored) == 3
            foreign = stored[0][1].with_name("unregistered")
            foreign.write_text("keep")
            env["SFS_DATA_DIR"] = str(home / (label + "-other-device"))
            settings += ["--keep-max", "1"]
            preview = sync(*settings, paths=endpoints_later)
            assert preview["totalItems"] == 0 and len(list(vault.rglob("item"))) == 3
            result = sync(*settings, "--apply", paths=endpoints_later)
            del env["SFS_DATA_DIR"]
            assert result["processedItems"] == 0 and not result["cleanupWarnings"], result
            assert len(json.loads(catalog.read_text())) == 1
            assert [v.read_text() for v in vault.rglob("item")] == ["value!!"]
            assert foreign.read_text() == "keep" and not stored[1][1].parent.parent.exists()
        print("Passed: later retention limits, device switch, empty branch cleanup and unregistered siblings")
        # Reopen registered versions on a clean device. Exercise the same
        # DELE failures for internal and custom FTP archives. The current
        # synchronized files must never become candidates for these retries.
        for kind in ("internal", "ftp"):
            for fault in ("drop-dele", "retry-dele", "deny-dele", "replace-dele"):
                label = f"retire-{kind}-{fault}"
                source, dest = home / label, remote.parent / label
                source.mkdir()
                paths = [source, f"ftp://{account}/{label}"]
                options = [*portable, "--deletion", "versions"]
                vault = dest / ".shadowfilesync"
                if kind == "ftp":
                    vault = remote.parent / (label + "-vault")
                    options += ["--versions-dir", f"ftp://{account}/{vault.name}"]
                for n in range(3):
                    for name in ("victim", "independent"):
                        (source / name).write_text(name + "!" * n)
                    sync(*options, "--apply", paths=paths)
                catalog, = vault.rglob("retention-v1.json")
                assert len(json.loads(catalog.read_text())) == 4
                options += ["--apply", "--keep-max", "1", "--retry", "1", "--retry-delay", "0",
                            "--continue-on-error", "true"]
                env["SFS_DATA_DIR"] = str(home / (label + "-second"))
                Handler.fault = fault
                success = fault in ("drop-dele", "retry-dele")
                result = sync(*options, paths=paths, ok=success)
                assert Handler.fault is None and result["processedItems"] == 0, result
                assert (dest / "victim").read_text() == "victim!!"
                assert (dest / "independent").read_text() == "independent!!"
                kept = sorted(p.read_text() for p in vault.rglob("victim"))
                if fault == "replace-dele":
                    assert kept == ["XXXXXX", "victim!"], kept
                else:
                    assert [p.read_text() for p in vault.rglob("independent")] == ["independent!"]
                    if fault == "deny-dele":
                        assert kept == ["victim", "victim!"] and len(result["fileErrors"]) == 1, result
                        assert len(json.loads(catalog.read_text())) == 3
                        env["SFS_DATA_DIR"] = str(home / (label + "-third"))
                        sync(*options, paths=paths)
                    else:
                        assert result["retryCount"] == int(fault == "retry-dele"), result
                    assert len(json.loads(catalog.read_text())) == 2
                    assert [p.read_text() for p in vault.rglob("victim")] == ["victim!"]
                del env["SFS_DATA_DIR"]
            print(f"Passed: {kind} retention across devices, lost reply, retry, denied removal and replacement")
        # Even without a portable database, a local index can authorize
        # a later retention-only pass on an otherwise idle remote root.
        src = home / "retention-only"
        src.mkdir()
        dest = remote.parent / "retention-only"
        clean_pair = [src, f"ftp://{account}/retention-only"]
        for version in range(3):
            (src / "file").write_text("version" + "!" * version)
            sync("--apply", "--keep-max", "4", paths=clean_pair)
        saved = dest / ".shadowfilesync/versions"
        assert len(list(saved.rglob("file"))) == 2
        result = sync("--apply", "--keep-max", "1", paths=clean_pair)
        assert result["totalItems"] == 0 and [p.read_text() for p in saved.rglob("file")] == ["version!"]
        assert not list(dest.rglob("*.sfs_tmp"))
        print("Passed: idle FTP retention using a local index without shared history")
        ack_source, ack_peer = home / "ack-local", remote.parent / "ack-remote"
        ack_source.mkdir()
        acknowledgements = [ack_source, f"ftp://{account}/ack-remote"]
        for n, fault in enumerate(("drop-publish", "drop-history", "drop-receipts", "drop-archive",
                                   "drop-backup", "drop-index", "drop-corrupt")):
            data = f"commit-{'!' * n}"
            (ack_source / "ack").write_text(data)
            Handler.fault = fault
            outcome = sync(*portable, "--apply", "--keep-max", "2", paths=acknowledgements,
                           ok=fault != "drop-corrupt")
            assert Handler.fault is None, fault
            if fault == "drop-corrupt":
                assert (ack_peer / "ack").read_bytes() == b"X" * len(data)
                assert "commit-" + "!" * (n - 1) in [f.read_text() for f in (ack_peer / ".shadowfilesync").rglob("ack")]
                assert outcome["processedItems"] == 0
            else:
                assert (ack_peer / "ack").read_text() == data and outcome["processedItems"] == 1
                assert sync(*portable, paths=acknowledgements)["totalItems"] == 0
            assert not list(ack_peer.rglob("*.sfs_tmp"))
        print("Passed: lost FTP publish, database and retention replies, rejection of same-stamp substitution")
        cleanup_src = home / "cleanup-src"
        cleanup_src.mkdir()
        cleanup_paths = [cleanup_src, f"ftp://{account}/cleanup-dst"]
        (cleanup_src / "original").write_text("before")
        sync(*portable, "--apply", paths=cleanup_paths)
        (cleanup_src / "original").write_text("new contents")
        Handler.fault = "cleanup"
        result = sync(*portable, "--apply", "--deletion", "permanent", paths=cleanup_paths)
        assert Handler.fault is None and result["processedItems"] == 1, result
        assert len(result["cleanupWarnings"]) == 1 and result["syncResult"] == "warning", result
        folder = remote.parent / "cleanup-dst"
        assert (folder / "original").read_text() == "new contents"
        assert [f.read_text() for f in folder.glob("*.sfs_tmp")] == ["before"]
        assert sync(*portable, paths=cleanup_paths)["totalItems"] == 0
        print("Passed: denied FTP backup cleanup preserves the committed baseline and reports a warning")
        for fault in ("drop-dele", "drop-rmd", "retry-dele", "replace-dele", "deny-dele"):
            src, dst = home / f"src-{fault}", remote.parent / fault
            src.mkdir()
            dst.mkdir()
            paths = [src, f"ftp://{account}/{fault}"]
            victim = dst / ("empty" if fault == "drop-rmd" else "victim")
            if fault == "drop-rmd":
                victim.mkdir()
            else:
                victim.write_text("original")
            vault = home / f"vault-{fault}"
            vault.mkdir()
            options = ("--versions-dir", vault) if fault == "retry-dele" else ("--deletion", "permanent")
            Handler.fault = fault
            success = fault not in ("replace-dele", "deny-dele")
            result = sync("--mode", "mirror", "--apply", *options, "--retry", "1", "--retry-delay", "0",
                          "--continue-on-error", "true", paths=paths, ok=success)
            assert Handler.fault is None and result["processedItems"] == int(success), result
            if success:
                assert not victim.exists()
            elif fault == "replace-dele":
                assert victim.read_text() == "XXXXXXXX"
            else:
                assert victim.read_text() == "original" and len(result["fileErrors"]) == 1, result
            if fault == "retry-dele":
                assert [f.read_text() for f in vault.rglob("victim")] == ["original"]
        print("Passed: lost DELE/RMD replies, one vault copy on retry, same-stamp replacement and denied deletion")
        # As in versioning.cpp, the first actual backup creates the vault.
        vs, vd = home / "vault-source", home / "vault-target"
        vs.mkdir()
        vd.mkdir()
        paths = [vs, vd]
        nested = remote.parent / "store/blocked/versions"
        address = f"ftp://{account}/store/blocked/versions"
        opts = ["--mode", "mirror", "--versions-dir", address, "--keep-max", "1"]
        (vd / "obsolete").write_text("saved")
        result = sync(*opts, paths=paths)
        assert result["foldersToCreate"] == result["versionFoldersToCreate"] == [address], result
        assert not nested.parent.parent.exists()
        Handler.fault = "mkdir-once"
        sync(*opts, "--apply", "--retry", "1", "--retry-delay", "0", paths=paths)
        assert Handler.fault is None and not (vd / "obsolete").exists()
        assert [x.read_text() for x in nested.rglob("obsolete")] == ["saved"]
        assert not list(nested.parent.parent.rglob("*.sfs_tmp"))
        (vd / "preserve").write_text("kept")
        Handler.fault = "mkdir"
        sync("--mode", "mirror", "--apply", "--versions-dir", f"ftp://{account}/bad/blocked",
             paths=paths, ok=False)
        (vd / "replace1").write_text("old")
        (vd / "replace2").write_text("old")
        for name in ("independent", "replace1", "replace2"):
            (vs / name).write_text("fresh contents")
        outcome = sync("--mode", "mirror", "--apply", "--continue-on-error", "true",
                       "--versions-dir", f"ftp://{account}/bad/blocked", paths=paths, ok=False)
        assert len(outcome["fileErrors"]) == 3 and outcome["processedItems"] == 1, outcome
        assert (vd / "independent").read_text() == "fresh contents"
        assert all((vd / name).read_text() == "old" for name in ("replace1", "replace2"))
        Handler.fault = None
        assert (vd / "preserve").read_text() == "kept"
        assert not list((remote.parent / "bad").rglob("*.sfs_tmp"))
        print("Passed: nested FTP vault preview, partial MKD retry and archive failure before deletion")
        if args.portable:
            raise SystemExit(0)
        # Exercise actual MKD failures after successful preflight and lock acquisition.
        folder_src, folder_dst = home / "folder-src", remote.parent / "folder-dst"
        (folder_src / "blocked/sub").mkdir(parents=True)
        (folder_src / "blocked/sub/item").write_text("dependent")
        (folder_src / "independent").write_text("safe")
        folder_dst.mkdir()
        (folder_dst / "old").write_text("preserve")
        endpoints = [folder_src, f"ftp://{account}/folder-dst"]
        Handler.fault = "mkdir"
        result = sync("--apply", "--mode", "mirror", "--continue-on-error", "true",
                      paths=endpoints, ok=False)
        assert len(result["fileErrors"]) == 1, result
        assert not (folder_dst / "blocked").exists()
        assert (folder_dst / "independent").read_text() == "safe"
        assert (folder_dst / "old").read_text() == "preserve"
        Handler.fault = "mkdir-once"
        sync("--apply", "--mode", "mirror", "--retry", "1", "--retry-delay", "0", paths=endpoints)
        assert Handler.fault is None
        assert (folder_dst / "blocked/sub/item").read_text() == "dependent"
        assert not (folder_dst / "old").exists()
        print("Passed: FTP directory skip, subtree protection and MKD retry")
        for upload in (True, False):
            label = "filtered-upload" if upload else "filtered-download"
            left, right = home / label, remote.parent / label
            left.mkdir()
            right.mkdir()
            src_dir, dst_dir = (left, right) if upload else (right, left)
            (src_dir / "sub").mkdir()
            (src_dir / "sub/test.txt").write_text("filtered")
            paths = [left, f"ftp://{account}/{label}"]
            sync("--mode", "two-way", "--apply", "--include", "*.txt", paths=paths)
            shutil.rmtree(dst_dir / "sub")
            sync("--mode", "two-way", "--apply", paths=paths)
            assert not (left / "sub").exists() and not (right / "sub").exists()
        print("Passed: FTP filtered parent deletion on upload and download")
        for bridge in (False, True):
            label = "replace-bridge" if bridge else "replace-remote"
            source, target = home / (label + "-src"), remote.parent / label
            source.mkdir()
            target.mkdir()
            opts = ["--apply", "--mode", "mirror", "--version-style", "replace"]
            if bridge:
                opts += ["--versions-dir", str(home / "replace-vault")]
            paths = [source, f"ftp://{account}/{label}"]
            (target / "a").write_text("original")
            sync(*opts, paths=paths)
            for value in ("first", "second"):
                (target / "a").mkdir()
                (target / "a/b").write_text(value)
                sync(*opts, paths=paths)
                assert not (target / "a").exists()
            store = home / "replace-vault" if bridge else target
            assert [p.read_text() for p in store.rglob("latest/a")] == ["original"]
            assert [p.read_text() for p in store.rglob("latest-2/a/b")] == ["second"]
        print("Passed: FTP replacement archives retain a former file and its new descendants")
        vault = remote.parent / "custom"
        vault.mkdir()
        src, dest = home / "source", home / "dest"
        src.mkdir()
        dest.mkdir()
        old = dest / "change"
        old.write_text("first")
        (src / "change").write_text("second version")
        opts = ["--apply", "--mode", "mirror", "--compare", "content", "--versions-dir",
                f"ftp://{account}/custom", "--keep-max", "1"]
        Handler.fault = "timestamp"
        sync(*opts, paths=[src, dest], ok=False)
        Handler.fault = None
        assert old.read_text() == "first" and not list(vault.rglob("*.sfs_tmp"))
        sync(*opts, paths=[src, dest])
        assert old.read_text() == "second version"
        assert [p.read_text() for p in vault.rglob("change")] == ["first"]
        (src / "change").unlink()
        sync(*opts, paths=[src, dest])
        assert not old.exists()
        assert [p.read_text() for p in vault.rglob("change")] == ["second version"]
        for value in ("abc", "second replace"):
            old.write_text(value)
            sync(*opts, "--version-style", "replace", paths=[src, dest])
            assert [p.read_text() for p in vault.rglob("latest/change")] == [value]
        latest, = vault.rglob("latest/change")
        old.write_text("still here")
        Handler.fault = "commit"
        sync(*opts, "--version-style", "replace", paths=[src, dest], ok=False)
        assert Handler.fault is None and latest.read_text() == "second replace"
        assert old.read_text() == "still here"
        stamp = latest.stat().st_mtime_ns
        latest.write_text("X" * latest.stat().st_size)
        os.utime(latest, ns=(stamp, stamp))
        sync(*opts, "--version-style", "replace", paths=[src, dest], ok=False)
        assert old.read_text() == "still here" and latest.read_text().startswith("X")
        (remote / "change").write_text("keep")
        sync("--apply", "--mode", "mirror", "--versions-dir", uri, paths=[src, uri], ok=False)
        assert (remote / "change").read_text() == "keep"
        (remote / "change").unlink()
        assert not list(vault.rglob("*.sfs_tmp"))
        print("Passed: custom FTP vault, overwrite, deletion, retention, replacement, failure and overlap")
        (local / "资料").mkdir()
        file = Path("资料/记录 01.txt")
        (local / file).write_bytes(b"hello" * 10000)
        (local / "empty").write_bytes(b"")
        (local / ".cache").mkdir()
        (local / ".cache/temp").write_text("cache")
        initial = sync("--exclude-caches")
        assert initial["totalItems"] == 3 and not list(remote.iterdir()), initial
        sync("--apply", "--verify", "--exclude-caches")
        assert (remote / file).read_bytes() == (local / file).read_bytes()
        assert (remote / "empty").read_bytes() == b""
        assert not (remote / ".cache").exists()
        assert sync("--exclude-caches")["totalItems"] == 0
        print("Passed: FTP preview, upload, UTF-8, nested folders, empty files, timestamps")
        (remote / file).write_text("new remote version")
        sync("--apply", "--verify", "--exclude-caches")
        assert (local / file).read_text() == "new remote version"
        (local / file).write_text("local update")
        sync("--apply", "--verify", "--exclude-caches", "--deletion", "versions")
        assert (remote / file).read_text() == "local update"
        assert any(p.read_text() == "new remote version" for p in (remote / ".shadowfilesync").rglob("*.txt"))
        assert sync("--compare", "content", "--exclude-caches", "--exact-content", "true")["totalItems"] == 0
        print("Passed: two-way download, replacement, remote version, exact compare")
        (remote / "trash").write_text("old")
        (remote / ".gitignore").write_text("protected\n")
        (remote / "protected").write_text("keep")
        tagged = remote / "generated"
        tagged.mkdir()
        marker = b"Signature: 8a477f597d28d172789f06886806bc55\n# generated\n"
        (tagged / "CACHEDIR.TAG").write_bytes(marker)
        (tagged / "protected").write_text("remote only")
        sync("--apply", "--mode", "mirror", "--exclude-caches", "--exclude-cache-tag", "--ignore-file", ".gitignore")
        assert (remote / "protected").read_text() == "keep"
        assert (tagged / "CACHEDIR.TAG").read_bytes() == marker
        assert (tagged / "protected").read_text() == "remote only"
        assert not (remote / "trash").exists()
        assert not list(remote.rglob("*.sfs_tmp"))
        (tagged / "CACHEDIR.TAG").write_bytes(marker + bytes(128 * 1024))
        preview = sync("--mode", "mirror", "--exclude-cache-tag", "--show-excluded")
        assert any(item["path"] == "generated" and "CACHEDIR.TAG" in item["reason"]
                   for item in preview["excluded"]), preview
        shutil.rmtree(tagged)
        (remote / ".dockerignore").write_text(" /output/ \n!output/public\n")
        (remote / "output").mkdir()
        (remote / "output/private").write_text("keep")
        (remote / "output/public").write_text("delete")
        (remote / ".npmignore").write_text("*.{JS,ts}\n")
        (remote / "secret.js").write_text("keep")
        sync("--apply", "--mode", "mirror", "--exclude-caches", "--ignore-file", ".dockerignore",
             "--ignore-file", ".npmignore", "--ignore-file", ".gitignore")
        assert (remote / "output/private").read_text() == "keep"
        assert not (remote / "output/public").exists()
        assert (remote / "secret.js").read_text() == "keep"
        shutil.rmtree(remote / "output")
        (remote / "secret.js").unlink()
        print("Passed: remote CACHEDIR.TAG, ignore rules, remote mirror deletion and clean-up")
        peer = remote.parent / "peer"
        peer.mkdir()
        sync("--mode", "mirror", "--apply", "--verify", paths=[uri, f"ftp://{account}/peer"])
        assert (peer / file).read_bytes() == (remote / file).read_bytes()
        print("Passed: FTP to FTP")
        # Start every run with ten workers, including when the FTP service
        # permits a single control socket shared between both roots.
        limited = home / "limited-source"
        limited.mkdir()
        for i in range(16):
            (limited / f"item-{i}").write_bytes(os.urandom(8192))
        (limited / "asset").write_bytes(os.urandom(3 << 20))
        try:
            for cap in (1, 2):
                server.max_cons_per_ip = cap
                dest = remote.parent / f"limited-{cap}"
                dest.mkdir()
                target = f"ftp://{account}/{dest.name}"
                created = sync("--mode", "mirror", "--apply", "--verify", paths=[limited, target])
                assert not created["recycleWarnings"]
                (dest / "item-0").write_text("old")
                (dest / "extra").write_text("remove")
                updated = sync("--mode", "mirror", "--apply", "--verify", paths=[limited, target])
                assert len(updated["recycleWarnings"]) == 1 and "2" in updated["recycleWarnings"][0]
                assert updated["syncResult"] == "warning"
                assert not (dest / "extra").exists() and not (dest / ".shadowfilesync/versions").exists()
                for path in limited.iterdir():
                    assert (dest / path.name).read_bytes() == path.read_bytes()
                if cap == 1:
                    second = remote.parent / "single-slot-copy"
                    second.mkdir()
                    uri2 = f"ftp://{account}/{second.name}"
                    sync("--mode", "mirror", "--apply", paths=[target, uri2])
                    assert sync("--compare", "content", "--exact-content", "true",
                                paths=[target, uri2])["totalItems"] == 0
        finally:
            server.max_cons_per_ip = 0
        print("Passed: multi-worker FTP copies with one or two control slots")
        (local / "change").write_text("new content")
        (remote / "change").write_text("old")
        latest = remote / ".shadowfilesync" / "versions" / "latest" / "change"
        latest.parent.mkdir(parents=True)
        latest.write_text("previous archive")
        for fault in ["commit", "timestamp", "lost-lock"]:
            Handler.fault = fault
            sync("--mode", "mirror", "--apply", "--exclude-caches", "--version-style", "replace", ok=False)
            assert latest.read_text() == "previous archive"
            if fault == "commit":
                assert Handler.fault is None
            assert (remote / "change").read_text() == "old", fault
            assert not list(remote.rglob("*.sfs_tmp")), fault
        Handler.fault = None
        lock = remote / ".shadowfilesync-lock.sfs_tmp"
        lock.mkdir()
        sync("--mode", "mirror", "--apply", ok=False)
        assert lock.is_dir() and (remote / "change").read_text() == "old"
        lock.rmdir()
        print("Passed: commit rollback, timestamp refusal, lost and busy locks")
        (local / "zz-independent").write_text("continued")
        (remote / "protected-old").write_text("no purge")
        Handler.fault = "commit"
        failed = sync("--mode", "mirror", "--apply", "--exclude-caches", "--version-style", "replace",
                      "--continue-on-error", "true", "--workers", "1", ok=False)
        assert len(failed["fileErrors"]) == 1 and Handler.fault is None, failed
        assert (remote / "change").read_text() == "old" and latest.read_text() == "previous archive"
        assert (remote / "zz-independent").read_text() == "continued"
        assert (remote / "protected-old").read_text() == "no purge"
        print("Passed: independent copy after confirmed commit rollback and skipped purge")
        Handler.fault = "temporary"
        sync("--mode", "mirror", "--apply", "--retry", "1", "--retry-delay", "0", "--exclude-caches")
        assert Handler.fault is None
        assert (remote / "change").read_text() == "new content"
        assert not list(remote.rglob("*.sfs_tmp"))
        print("Passed: transient FTP upload retry and temporary file cleanup")
        Handler.fault = "cancel"
        (local / "change").write_text("cancel before publication")
        command = [args.bin.absolute(), local, uri, "--apply", "--mode", "mirror", "--exclude-caches",
                   "--json", "--ffs-exit-codes"]
        with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                assert staged.wait(10)
                proc.send_signal(signal.SIGINT)
                threading.Event().wait(.1)
                resume.set()
                out, err = proc.communicate(timeout=10)
                assert proc.returncode == 3 and json.loads(out)["processedItems"] == 0, (out, err)
                assert (remote / "change").read_text() == "new content"
                assert not list(remote.rglob("*.sfs_tmp"))
            finally:
                resume.set()
                if proc.poll() is None:
                    proc.kill()
        (local / "change").write_text("new content")
        print("Passed: cancelled FTP upload before commit, protected original and released lock")
        Handler.fault = None
        from time import monotonic
        token = lock / ("sfs-heartbeat-v1-" + "a" * 32)
        lock.mkdir()
        Handler.fault = "lock-released"
        sync("--mode", "mirror", "--apply", "--exclude-caches")
        assert Handler.fault is None and not lock.exists()
        lock.mkdir()
        (local / "lock-check").write_text("delayed first heartbeat")

        def release():
            token.rmdir()
            lock.rmdir()

        def delayed_heartbeat():
            token.mkdir()
            threading.Timer(1.1, release).start()
        threading.Timer(0.6, delayed_heartbeat).start()
        sync("--mode", "mirror", "--apply", "--exclude-caches")
        assert not lock.exists() and (remote / "lock-check").read_text() == "delayed first heartbeat"
        print("Passed: concurrent lock release during MKD and delayed first heartbeat")
        Handler.fault = "wait-cancel"
        token.mkdir(parents=True)
        (local / "lock-check").write_text("cancelled lock wait")
        with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                assert waiting.wait(10)
                proc.send_signal(signal.SIGINT)
                out, err = proc.communicate(timeout=5)
                assert proc.returncode == 3 and json.loads(out)["processedItems"] == 0, (out, err)
                assert token.is_dir() and (remote / "lock-check").read_text() == "delayed first heartbeat"
            finally:
                if proc.poll() is None:
                    proc.kill()
        release()
        Handler.fault = None
        print("Passed: cancelled FTP lock wait leaves the active writer untouched")
        # A first lease cannot participate in a cycle. Keep a healthy
        # writer visible for longer than the nested-acquisition deadline.
        token.mkdir(parents=True)
        (local / "lock-check").write_text("after a long wait")
        stop = threading.Event()

        def live_owner():
            current = token
            try:
                for n in range(5):
                    if stop.wait(5):
                        break
                    current = current.rename(lock / f"sfs-heartbeat-v1-{n:032x}")
            finally:
                current.rmdir()
                lock.rmdir()

        owner = threading.Thread(target=live_owner)
        start = monotonic()
        owner.start()
        try:
            sync("--mode", "mirror", "--apply", "--exclude-caches", timeout=45)
        finally:
            stop.set()
            owner.join()
        assert monotonic() - start >= 25 and not lock.exists()
        assert (remote / "lock-check").read_text() == "after a long wait"
        print("Passed: healthy first FTP writer released after the nested wait deadline")
        for stale in (False, True):
            token.mkdir(parents=True)
            (local / "lock-check").write_text(str(stale))
            if not stale:
                threading.Timer(1.3, release).start()
            start = monotonic()
            sync("--mode", "mirror", "--apply", "--exclude-caches")
            assert monotonic() - start >= (15 if stale else 1)
            assert not lock.exists() and (remote / "lock-check").read_text() == str(stale)
        Handler.fault = "renew-at-takeover"
        token.mkdir(parents=True)
        (local / "lock-check").write_text("late renewal")
        sync("--mode", "mirror", "--apply", "--exclude-caches")
        assert Handler.fault is None and renewed.is_set() and not lock.exists()
        assert (remote / "lock-check").read_text() == "late renewal"
        print("Passed: heartbeat won the FTP takeover race and the waiter resumed after release")
        print("Passed: remote lock wait, clean release and expired token takeover")
    finally:
        server.close_all()
        thread.join(2)

    cert, key = home / "server.crt", home / "server.key"
    # Avoid inheriting an OS default of CA:TRUE for a server certificate.
    subprocess.run(["openssl", "req", "-config", os.devnull, "-x509", "-newkey", "rsa:2048", "-nodes",
                    "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost",
                    "-addext", "basicConstraints=critical,CA:FALSE",
                    "-addext", "subjectAltName=IP:127.0.0.1"], check=True, stderr=subprocess.PIPE)

    class Secure(TLS_FTPHandler):
        authorizer = auth
        certfile = str(cert)
        keyfile = str(key)
        tls_control_required = True
        tls_data_required = True

    server = FTPServer(("127.0.0.1", 0), Secure)
    thread = threading.Thread(target=server.serve_forever, kwargs={"timeout": .05}, daemon=True)
    thread.start()
    try:
        account = f"fixture@127.0.0.1:{server.socket.getsockname()[1]}"
        uri = f"ftp://{account}/peer|ssl"
        env["SFS_FTP_ACCOUNT"] = account + "|true"
        sync(ok=False)
        env["SSL_CERT_FILE"] = str(cert)
        sync("--mode", "mirror", "--apply", "--verify", "--exclude-caches")
        assert (peer / "change").read_text() == "new content"
        print("Passed: explicit FTPS, certificate rejection and trusted TLS data transfer")
    finally:
        server.close_all()
        thread.join(2)
