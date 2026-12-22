"""Run against a disposable loopback SFTP server. Requires asyncssh."""
import argparse
from check_native_volumes import foreign_marker
import asyncio
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory

import asyncssh


class Server(asyncssh.SSHServer):
    def public_key_auth_supported(self):
        return True

    def validate_public_key(self, username, key):
        return username == "fixture" and key == self.expected_key

    def password_auth_supported(self):
        return True

    def validate_password(self, username, password):
        return username == "fixture" and password == "test-only"


async def test(binary, home, restore):
    host = "127.0.0.1"
    key = asyncssh.generate_private_key("ssh-ed25519")
    client = asyncssh.generate_private_key("ssh-ed25519")
    Server.expected_key = client.convert_to_public()
    key_file = home / "test key"
    client.write_private_key(key_file)
    root = home / "server"
    remote = root / "data"
    local = home / "local"
    remote.mkdir(parents=True)
    local.mkdir()
    channels = {}

    denied = set()
    interrupt_stat = set()
    link_faults = {}
    interrupt_move = set()
    interrupt_remove = {}
    ffs_read = asyncio.Event()

    class FixtureSFTP(asyncssh.SFTPServer):
        def lstat(self, path):
            if path in interrupt_stat and os.path.isdir(self.map_path(path)):
                interrupt_stat.remove(path)
                if path == b"/changed/leaf":
                    (root / "changed").rename(root / "moved")
                    (root / "changed").symlink_to("moved", target_is_directory=True)
                raise asyncssh.SFTPConnectionLost("Test interruption after successful mkdir")
            return super().lstat(path)

        def readlink(self, path):
            if path.startswith(b"/probe-replaced/") and path.endswith(b".sfs_tmp"):
                probe = Path(os.fsdecode(self.map_path(path)))
                probe.unlink()
                probe.write_bytes(b"other writer")
                raise asyncssh.SFTPPermissionDenied("Probe was replaced")
            if path in link_faults:
                mode = link_faults.pop(path)
                if mode == "retry":
                    raise asyncssh.SFTPConnectionLost("Interrupted READLINK")
                raise asyncssh.SFTPPermissionDenied("Cannot read test link")
            return super().readlink(path)

        def open(self, path, pflags, attrs):
            if path.startswith(b"/stage-collision/") and path.endswith(b".sfs_tmp"):
                # A second writer won the race before EXCL. A failed create
                # must not authorize unlinking that writer's file.
                Path(os.fsdecode(self.map_path(path))).write_bytes(b"other writer")
            if path == b"/ffs-wait/sync.ffs_lock":
                ffs_read.set()
            if path in denied:
                raise asyncssh.SFTPPermissionDenied("Test file unavailable")
            if path.startswith(b"/lock-swap/") and path.endswith(b".sfs_tmp"):
                lock = root / "lock-swap/.shadowfilesync-lock.sfs_tmp"
                if not lock.is_symlink():
                    lock.rename(root / "saved-lock")
                    lock.symlink_to("../saved-lock", target_is_directory=True)
            return super().open(path, pflags, attrs)

        def remove(self, path):
            if path in interrupt_remove:
                failure = interrupt_remove.pop(path)
                if failure == "ack":
                    super().remove(path)
                elif failure == "swap":
                    (root / "del-swap/sub").rename(root / "original-sub")
                    (root / "del-swap/sub").symlink_to("../empty-sub", target_is_directory=True)
                elif failure == "denied":
                    raise asyncssh.SFTPPermissionDenied("Denied test deletion")
                raise asyncssh.SFTPConnectionLost("Interrupted remove")
            return super().remove(path)

        def rmdir(self, path):
            if path in interrupt_remove:
                assert interrupt_remove.pop(path) == "ack"
                super().rmdir(path)
                raise asyncssh.SFTPConnectionLost("Interrupted rmdir")
            return super().rmdir(path)

        def rename(self, oldpath, newpath):
            if newpath in interrupt_move:
                interrupt_move.remove(newpath)
                if newpath == b"/swap/destination":
                    (root / "swap/sub").rename(root / "saved")
                    (root / "swap/sub").symlink_to("../saved", target_is_directory=True)
                if newpath in (b"/ack/destination", b"/spelling-ack/ item"):
                    super().rename(oldpath, newpath)
                raise asyncssh.SFTPConnectionLost("Interrupted rename")
            result = super().rename(oldpath, newpath)
            if oldpath.endswith(b".sfs_tmp") and newpath == b"/copy/item":
                # A chroot server may re-create a symlink on rename. Force
                # a different mtime even on a fast, subsecond transfer.
                dest = self.map_path(newpath)
                assert os.path.islink(dest)
                os.utime(dest, (1680000000,) * 2, follow_symlinks=False)
            return result

    def subsystem(chan):
        conn = chan.get_connection()
        channels[conn] = channels.get(conn, 0) + 1
        return FixtureSFTP(chan, chroot=str(root))

    async with asyncssh.listen(host, 0, server_factory=Server, server_host_keys=[key],
                               sftp_factory=subsystem) as listener:
        port = listener.get_port()
        account = f"sftp://fixture@{host}:{port}"
        env = dict(os.environ, HOME=str(home), XDG_DATA_HOME=str(home / "prefs"),
                   SFS_DATA_DIR=str(home / "client"),
                   SFS_FTP_ACCOUNT=account, SFS_FTP_PASSWORD="test-only")

        async def sync(*opts, ok=True, options="", folder="/data", source=local, dest=None):
            proc = await asyncio.create_subprocess_exec(
                binary, source, dest or account + folder + options, "--json", "--details", *opts,
                env=env, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            out, err = await asyncio.wait_for(proc.communicate(), timeout=30)
            assert b"test-only" not in out + err
            assert (proc.returncode == 0) == ok, (out.decode(), err.decode())
            return json.loads(out) if ok else None

        known = home / ".ssh/known_hosts"
        known.parent.mkdir()
        prefix = f"[{host}]:{port} ".encode()
        known.write_bytes(prefix + asyncssh.generate_private_key("ssh-ed25519").export_public_key())
        await sync(ok=False)
        known.write_bytes(prefix + key.export_public_key())
        key_option = f"|keyfile={key_file}"
        await sync(options=key_option, ok=False)
        env.pop("SFS_FTP_PASSWORD")
        env["SFS_FTP_ACCOUNT"] = account + key_option
        await sync(options="|zlib|chan=2" + key_option)
        env.update(SFS_FTP_ACCOUNT=account, SFS_FTP_PASSWORD="test-only")
        branches = [remote / str(i) for i in range(12)]
        for branch in branches:
            branch.mkdir()
        channels.clear()
        await sync("--workers", "4", options="|chan=2")
        assert 1 <= len(channels) <= 2 and max(channels.values()) == 1, channels
        for branch in branches:
            branch.rmdir()
        print("Passed SFTP traversal channel reuse and per-connection limit")
        mixed = root / "mixed"
        mixed.mkdir()
        source = home / "assets"
        source.mkdir()
        for i in range(16):
            (mixed / f"part-{i}").write_bytes(os.urandom(8192))
            (source / f"part-{i}").write_bytes(os.urandom(8192))
        (source / "asset").write_bytes(os.urandom((5 << 20) + 17))
        preview = await sync("--mode", "mirror", "--compare", "content", folder="/mixed", source=source)
        assert len(preview["recycleWarnings"]) == 1 and "16" in preview["recycleWarnings"][0], preview
        uploaded = await sync("--mode", "mirror", "--compare", "content", "--apply",
                              "--verify", "--deletion", "versions", folder="/mixed", source=source)
        assert not uploaded["recycleWarnings"]
        assert len(list((mixed / ".shadowfilesync/versions").rglob("part-*"))) == 16
        assert all((mixed / f.name).read_bytes() == f.read_bytes() for f in source.iterdir())
        (source / "asset").unlink()
        await sync("--mode", "reverse", "--verify", "--apply", folder="/mixed", source=source)
        assert (source / "asset").read_bytes() == (mixed / "asset").read_bytes()
        print("Passed SFTP mixed content comparison, versioned uploads and verified download")
        stage_dir = root / "stage-collision"
        stage_dir.mkdir()
        (local / "incoming").write_bytes(b"new file")
        await sync("--apply", folder="/stage-collision", ok=False)
        occupied, = stage_dir.glob("*.sfs_tmp")
        assert occupied.read_bytes() == b"other writer"
        assert not (stage_dir / "incoming").exists()
        occupied.unlink()
        (local / "incoming").unlink()
        print("Passed SFTP exclusive staging collision preserves the other writer's file")
        tagged = remote / "generated"
        tagged.mkdir()
        marker = tagged / "CACHEDIR.TAG"
        marker.write_bytes(b"Signature: 8a477f597d28d172789f06886806bc55\n# cache\n")
        (tagged / "keep").write_text("remote only")
        preview = await sync("--mode", "mirror", "--exclude-cache-tag", "--show-excluded")
        assert preview["totalItems"] == 0 and preview["excluded"][0]["path"] == "generated", preview
        await sync("--mode", "mirror", "--exclude-cache-tag", "--apply")
        assert (tagged / "keep").read_text() == "remote only"
        marker.unlink()
        (tagged / "keep").unlink()
        tagged.rmdir()
        print("Passed remote SFTP CACHEDIR.TAG mirror protection")
        file = Path("照片/photo 01.jpg")
        (local / file.parent).mkdir()
        (local / file).write_bytes(os.urandom(650000))
        (local / "empty").touch()
        folder = "/new/nested"
        assert (await sync(folder=folder))["foldersToCreate"] == [account + folder]
        assert not (root / "new").exists()
        await sync("--apply", folder=folder)
        assert (root / "new/nested" / file).read_bytes() == (local / file).read_bytes()
        assert not list(root.rglob("*.sfs_tmp"))
        print("Passed SFTP nested root creation")
        interrupt_stat.update([b"/retry", b"/retry/leaf"])
        done = await sync("--apply", "--retry", "2", "--retry-delay", "0", folder="/retry/leaf")
        assert not interrupt_stat and done["retryCount"] == 2, done
        assert (root / "retry/leaf" / file).read_bytes() == (local / file).read_bytes()
        assert not list(root.rglob("*.sfs_tmp"))
        interrupt_stat.add(b"/changed/leaf")
        await sync("--apply", "--retry", "1", "--retry-delay", "0", folder="/changed/leaf", ok=False)
        assert not interrupt_stat and (root / "changed").is_symlink()
        assert not list((root / "moved/leaf").iterdir()) and not list(root.rglob("*.sfs_tmp"))
        print("Passed SFTP interrupted directory checks and rejection of a replaced ancestor")
        assert (await sync())["totalItems"] == 3 and not list(remote.iterdir())
        await sync("--apply", "--verify")
        assert (remote / file).read_bytes() == (local / file).read_bytes()
        assert (remote / "empty").stat().st_size == 0
        assert (await sync())["totalItems"] == 0
        (remote / file).write_text("remote update")
        await sync("--apply", "--verify")
        assert (local / file).read_text() == "remote update"
        (local / file).write_text("local update 2")
        await sync("--apply", "--verify")
        assert (remote / file).read_text() == "local update 2"
        (local / file).unlink()
        vault = root / "vault"
        preview = await sync("--mode", "mirror", "--versions-dir", account + "/vault")
        assert preview["foldersToCreate"] == [account + "/vault"] and not vault.exists()
        await sync("--mode", "mirror", "--apply", "--versions-dir", account + "/vault")
        print("Passed SFTP custom vault preview and creation")
        assert [p.read_text() for p in vault.rglob(file.name)] == ["local update 2"]
        assert not list(vault.rglob("*.sfs_tmp"))
        assert not (remote / file).exists()
        assert not list(remote.rglob("*.sfs_tmp"))
        portable = ("--portable-history", "true")
        await sync(*portable, "--apply", folder="/shared/new")
        (root / "shared/new/empty").unlink()
        env["SFS_DATA_DIR"] = str(home / "device2")
        assert (await sync(*portable, folder="/shared/new"))["plannedDeletes"] == 1
        await sync(*portable, "--apply", folder="/shared/new")
        assert not (local / "empty").exists()
        assert not list(root.rglob("*.sfs_tmp"))
        ffs_dir = root / "ffs-wait"
        ffs_dir.mkdir()
        (ffs_dir / "after").write_text("visible")
        marker = ffs_dir / "sync.ffs_lock"
        marker.write_bytes(foreign_marker())
        ffs_target = home / "ffs-peer"
        ffs_target.mkdir()
        pending = asyncio.create_task(sync("--apply", "--mode", "mirror",
                                          source=account + "/ffs-wait", dest=ffs_target))
        await asyncio.wait_for(ffs_read.wait(), timeout=10)
        await asyncio.sleep(.2)
        assert not pending.done() and not (ffs_target / "after").exists()
        assert not (ffs_target / "sync.ffs_lock").exists()
        marker.unlink()
        await pending
        assert (ffs_target / "after").read_text() == "visible"
        print("Passed SFTP v3 marker on source blocks writes until release")
        source = home / "lock-swap"
        source.mkdir()
        (source / "payload").write_text("pending")
        await sync("--apply", source=source, folder="/lock-swap", ok=False)
        assert not (root / "lock-swap/payload").exists()
        marker, = (root / "saved-lock").iterdir()
        assert marker.is_dir() and marker.name.startswith("sfs-heartbeat-v1-")
        (root / "lock-swap/.shadowfilesync-lock.sfs_tmp").unlink()
        print("Passed SFTP lock directory substitution preserves the original heartbeat")
        for mode in ("retry", "ack", "swap"):
            src = home / mode
            (src / "sub").mkdir(parents=True)
            (src / "sub/source").write_text("move")
            pair = dict(source=src, folder="/" + mode)
            await sync("--apply", **pair)
            dest = root / mode
            inode = (dest / "sub/source").stat().st_ino
            (src / "sub/source").rename(src / "destination")
            interrupt_move.add(f"/{mode}/destination".encode())
            result = await sync("--apply", "--retry", "1", "--retry-delay", "0", **pair, ok=mode != "swap")
            assert not interrupt_move
            if mode == "swap":
                assert (root / "saved/source").read_text() == "move" and not (dest / "destination").exists()
            else:
                assert result["retryCount"] == int(mode == "retry"), result
                assert (dest / "destination").stat().st_ino == inode and not (dest / "sub/source").exists()
        print("Passed SFTP move retry, interrupted acknowledgement and parent link substitution")
        for mode in ("ack", "retry"):
            label = "spelling-" + mode
            src, dest = home / label, root / label
            src.mkdir()
            dest.mkdir()
            (src / " item").symlink_to("/absent")
            (dest / "item").symlink_to(root / "absent")
            os.utime(dest / "item", (1600000000,) * 2, follow_symlinks=False)
            interrupt_move.add(f"/{label}/ item".encode())
            result = await sync("--apply", "--mode", "mirror", "--links", "direct",
                                "--retry", "1", "--retry-delay", "0", source=src, folder="/" + label)
            assert not interrupt_move and result["retryCount"] == int(mode == "retry"), result
            assert result["plannedMoves"] == 1 and not (dest / "item").is_symlink(), result
            assert os.readlink(dest / " item") == str(root / "absent")
        print("Passed SFTP direct link spelling after a lost reply and a verified retry")
        replaced = root / "probe-replaced"
        replaced.mkdir()
        (local / "probe-link").symlink_to("/missing")
        await sync("--apply", "--links", "direct", folder="/probe-replaced", ok=False)
        occupied, = replaced.glob("*.sfs_tmp")
        assert occupied.read_bytes() == b"other writer"
        occupied.unlink()
        (local / "probe-link").unlink()
        print("Passed SFTP failed link probe preserves a replacement file")
        src = home / "unix-links"
        src.mkdir()
        (src / "item").symlink_to("/broken-one")
        dest = root / "unix-links"
        pair = dict(source=src, folder="/unix-links")
        link_opts = ("--apply", "--links", "direct", "--deletion", "versions", *portable)
        await sync(*link_opts, **pair)
        assert os.readlink(dest / "item") == str(root / "broken-one")
        old_second = int((dest / "item").lstat().st_mtime)
        (dest / "item").unlink()
        (dest / "item").symlink_to(root / "broken-two")
        os.utime(dest / "item", (old_second,) * 2, follow_symlinks=False)
        env["SFS_DATA_DIR"] = str(home / "unix-device-2")
        result = await sync(*link_opts, **pair)
        assert result["processedItems"] == 1 and os.readlink(src / "item") == "/broken-two", result
        archived, = (src / ".shadowfilesync/versions").rglob("item")
        assert os.readlink(archived) == "/broken-one"
        old_second = int((src / "item").lstat().st_mtime)
        (src / "item").unlink()
        (src / "item").symlink_to("/broken-three")
        os.utime(src / "item", (old_second,) * 2, follow_symlinks=False)
        env["SFS_DATA_DIR"] = str(home / "unix-device-3")
        result = await sync(*link_opts, **pair)
        assert result["processedItems"] == 1 and os.readlink(dest / "item") == str(root / "broken-three")
        archived, = (dest / ".shadowfilesync/versions").rglob("item")
        assert os.readlink(archived) == str(root / "broken-two")
        assert (await sync(*link_opts, **pair))["totalItems"] == 0
        print("Passed Unix/SFTP same-second direct dangling link sync and archives after two device changes")
        src, dest = root / "link-error", home / "link-error"
        src.mkdir()
        dest.mkdir()
        (src / "Broken").symlink_to(root / "not-found")
        (src / "independent").write_text("copy")
        (dest / "broken").symlink_to("/old-target")
        (dest / "pending").write_text("keep")
        pair = dict(source=account + "/link-error", dest=dest)
        opts = ("--links", "direct", "--mode", "mirror")
        blocked = b"/link-error/Broken"
        link_faults[blocked] = "denied"
        await sync(*opts, "--exclude", "Broken", **pair)
        assert blocked in link_faults
        await sync(*opts, "--apply", "--continue-on-error", "true", **pair, ok=False)
        assert not link_faults and os.readlink(dest / "broken") == "/old-target"
        assert (dest / "independent").read_text() == "copy" and (dest / "pending").read_text() == "keep"
        link_faults[blocked] = "retry"
        result = await sync(*opts, "--apply", "--retry", "1", "--retry-delay", "0", **pair)
        assert not link_faults and result["retryCount"] == 1, result
        assert os.readlink(dest / "Broken") == "/not-found" and not (dest / "pending").exists()
        print("Passed SFTP filter before READLINK, skipped link protects peer and retry reads fresh target")
        (root / "empty-sub").mkdir()
        for mode in ("retry", "ack", "denied", "swap", "rmdir"):
            label = "del-" + mode
            src = home / label
            src.mkdir()
            dest = root / label
            (dest / "sub").mkdir(parents=True)
            if mode == "rmdir":
                interrupt_remove[f"/{label}/sub".encode()] = "ack"
            else:
                (dest / "sub/file").write_bytes(b"original")
                interrupt_remove[f"/{label}/sub/file".encode()] = mode
            result = await sync("--apply", "--mode", "mirror", "--deletion", "permanent",
                                "--retry", "1", "--retry-delay", "0", source=src, folder="/" + label,
                                ok=mode not in ("denied", "swap"))
            assert not interrupt_remove
            if mode == "swap":
                assert (root / "original-sub/file").read_bytes() == b"original"
                assert (dest / "sub").is_symlink()
            elif mode == "denied":
                assert (dest / "sub/file").read_bytes() == b"original"
            else:
                assert result["retryCount"] == int(mode == "retry"), result
                assert not (dest / "sub").exists()
        print("Passed SFTP unlink and rmdir lost replies, retry, refusal and parent substitution")
        # SFTP v3 supplies no file IDs. Mix two distinct same-size files
        # and two indistinguishable ones in the same one-second bucket.
        moves = home / "moves"
        moves.mkdir()
        peer = root / "moves"
        pair = dict(source=moves, folder="/moves")
        for name, data in [("a","111"),("b","222"),("c","333"),("d","333")]:
            (moves / name).write_text(data)
            os.utime(moves / name, (1700000000,)*2)
        await sync(*portable, "--apply", **pair)
        ids = [(moves / name).stat().st_ino for name in ("a","b")]
        (peer / "nested").mkdir()
        for old, new in zip("abcd", "zxyw"):
            (peer / old).rename(peer / "nested" / new)
        env["SFS_DATA_DIR"] = str(home / "move-device")
        preview = await sync(*portable, **pair)
        assert preview["plannedMoves"] == 2, preview
        assert (await sync(*portable, "--no-moves", **pair))["plannedMoves"] == 0
        applied = await sync(*portable, "--apply", **pair)
        assert applied["plannedMoves"] == 2 and applied["processedBytes"] == 6, applied
        assert [(moves / "nested" / n).stat().st_ino for n in ("z","x")] == ids
        assert (await sync(*portable, **pair))["totalItems"] == 0
        print("Passed SFTP same-size, same-time moves after device switch, ambiguous copies kept separate")

        # Both the create and delete directions require review. A proven
        # rename must use only the update direction, including a reversal.
        job = home / "changes.json"
        old_paths = ["nested/z", "nested/x"]
        new_paths = ["first", "second"]
        for old, new in zip(old_paths, new_paths):
            (peer / old).rename(peer / new)
        for direction in ["Review", "Skip", "Right", "Left"]:
            job.write_text(json.dumps({
                "mode": "changes", "pairs": [{"left": str(moves), "right": account + "/moves"}],
                "changes": [["Review"] * 3, ["Review", direction, "Review"]],
            }))
            command = [binary, job, "--json", "--details", *portable]
            if direction in ["Right", "Left"]:
                command.append("--apply")
            proc = await asyncio.create_subprocess_exec(*command, env=env,
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            out, err = await asyncio.wait_for(proc.communicate(), timeout=30)
            assert proc.returncode == 0, (out, err)
            report = json.loads(out)
            assert report["conflicts"] == (2 if direction == "Review" else 0), report
            assert report["plannedMoves"] == (2 if direction in ["Right", "Left"] else 0), report
            assert report["processedBytes"] == 0, report
            if direction == "Right":
                for old, new in zip(old_paths, new_paths):
                    assert (peer / old).exists() and not (peer / new).exists()
                    (peer / old).rename(peer / new)
        assert [(moves / name).stat().st_ino for name in new_paths] == ids
        assert (await sync(*portable, **pair))["totalItems"] == 0
        print("Passed SFTP move update rules including skip, review and reverse with create/delete disabled")

        # Matching by content permits different timestamps on the two sides.
        # The remote rename must match the remote baseline, not the local time.
        skew = home / "skew"
        skew.mkdir()
        (root / "skew").mkdir()
        pair = dict(source=skew, folder="/skew")
        for i, base in enumerate([skew, root / "skew"]):
            (base / "file").write_text("skew")
            os.utime(base / "file", (1700000000 + 120*i,)*2)
        content = (*portable, "--compare", "content")
        await sync(*content, "--apply", **pair)
        (root / "skew/file").rename(root / "skew/renamed")
        env["SFS_DATA_DIR"] = str(home / "skew-device")
        moved = await sync(*content, "--apply", **pair)
        assert moved["plannedMoves"] == 1 and moved["processedBytes"] == 0, moved
        assert (skew / "renamed").stat().st_mtime == 1700000000
        assert (await sync(*content, **pair))["totalItems"] == 0
        env["SFS_DATA_DIR"] = str(home / "device2")
        # Neither SFTP v3 endpoint supplies an inode. Reopen on a fresh
        # client, in reverse order, after a same-second, same-size edit.
        one, two = root / "one", root / "two"
        for i, side in enumerate([one, two]):
            (side / "sub").mkdir(parents=True)
            for name, data in [("edit", b"aaaa"), ("sub/base", b"same")]:
                (side / name).write_bytes(data)
                os.utime(side / name, (1700000000 + 120*i,)*2)
        both = dict(source=account + "/one", folder="/two")
        await sync(*content, "--apply", **both)
        (one / "edit").write_bytes(b"bbbb")
        os.utime(one / "edit", (1700000000,)*2)
        env["SFS_DATA_DIR"] = str(home / "reverse-client")
        rev = dict(source=account + "/two", folder="/one")
        await sync(*content, "--apply", **rev)
        assert (two / "edit").read_bytes() == b"bbbb"
        (one / "sub/base").rename(one / "sub/first")
        (two / "sub/base").rename(two / "sub/second")
        env["SFS_DATA_DIR"] = str(home / "third-client")
        preview = await sync(*content, **both)
        assert preview["conflicts"] == 1, preview
        (two / "extra").write_bytes(b"same")
        assert (await sync(*content, **both))["conflicts"] == 0
        (two / "extra").unlink()
        denied.add(b"/two/sub/second")
        (one / "independent").write_bytes(b"separate")
        await sync(*content, "--apply", "--continue-on-error", "true", ok=False, **both)
        denied.clear()
        assert not (two / "sub/first").exists()
        assert (two / "independent").read_bytes() == b"separate"
        env["SFS_DATA_DIR"] = str(home / "fourth-client")
        assert (await sync(*content, **both))["conflicts"] == 1
        inode = (two / "sub/second").stat().st_ino
        job.write_text(json.dumps({
            "mode": "changes", "compare": "content",
            "pairs": [{"left": account + "/one", "right": account + "/two"}],
            "changes": [["Review", "Right", "Review"]] * 2,
        }))
        proc = await asyncio.create_subprocess_exec(binary, job, "--json", *portable, "--apply", env=env,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        out, err = await asyncio.wait_for(proc.communicate(), timeout=30)
        assert proc.returncode == 0, (out, err)
        moved = json.loads(out)
        assert moved["plannedMoves"] == 1 and moved["processedBytes"] == 0, moved
        assert (two / "sub/first").stat().st_ino == inode
        assert (await sync(*content, **rev))["totalItems"] == 0
        env["SFS_DATA_DIR"] = str(home / "device2")
        print("Passed SFTP shared content history and simultaneous remote renames")
        print("Passed SFTP rename with independent local and remote history timestamps")
        # The paired v11 history has a local file ID and no SFTP ID.
        # Use the correct side's own timestamp even after a device switch.
        local_dual, remote_dual = home / "dual", root / "dual"
        for i, side in enumerate([local_dual, remote_dual]):
            side.mkdir()
            (side / "base").write_bytes(b"original")
            os.utime(side / "base", (1700000000 + i * 120,) * 2)
        dual = dict(source=local_dual, folder="/dual")
        await sync(*content, "--apply", **dual)
        env["SFS_DATA_DIR"] = str(home / "dual-second")
        (local_dual / "base").rename(local_dual / "left")
        (remote_dual / "base").rename(remote_dual / "right")
        original_id = (remote_dual / "right").stat().st_ino
        preview = await sync(*content, **dual)
        assert preview["conflicts"] == 1 and preview["totalItems"] == 0, preview
        assert (await sync(*content, "--no-moves", **dual))["conflicts"] == 0
        for path in ["second", "base"]:
            (remote_dual / path).write_bytes(b"original")
            os.utime(remote_dual / path, (1700000120,)*2)
            assert (await sync(*content, **dual))["conflicts"] == 0
            (remote_dual / path).unlink()
        (remote_dual / "right").write_bytes(b"modified")
        os.utime(remote_dual / "right", (1700000120,)*2)
        assert (await sync(*content, **dual))["conflicts"] == 0
        (remote_dual / "right").write_bytes(b"original")
        os.utime(remote_dual / "right", (1700000120,)*2)
        # This denial occurs during the content scan, before move checks.
        denied.add(b"/dual/right")
        (local_dual / "independent").write_bytes(b"unrelated")
        await sync(*content, "--apply", "--continue-on-error", "true", ok=False, **dual)
        denied.clear()
        assert not (remote_dual / "left").exists()
        assert (remote_dual / "independent").read_bytes() == b"unrelated"
        env["SFS_DATA_DIR"] = str(home / "dual-retry")
        assert (await sync(*content, **dual))["conflicts"] == 1
        job.write_text(json.dumps({
            "mode": "changes", "compare": "content",
            "pairs": [{"left": str(local_dual), "right": account + "/dual"}],
            "changes": [["Review", "Right", "Review"]] * 2,
        }))
        proc = await asyncio.create_subprocess_exec(binary, job, "--json", *portable, "--apply", env=env,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        out, err = await asyncio.wait_for(proc.communicate(), timeout=30)
        assert proc.returncode == 0, (out, err)
        result = json.loads(out)
        assert result["plannedMoves"] == 1 and result["processedBytes"] == 0, result
        assert (remote_dual / "left").stat().st_ino == original_id
        assert not (local_dual / "right").exists() and not (remote_dual / "right").exists()
        assert (await sync(*content, **dual))["totalItems"] == 0
        env["SFS_DATA_DIR"] = str(home / "device2")
        print("Passed SFTP simultaneous renames with one stable ID, ambiguity, replacement and update rules")
        # Both original names disappeared. A stable local identity anchors
        # each pair, but two SFTP files have precisely the same metadata.
        host_dir, server_dir = home / "collisions", root / "collisions"
        for base in (host_dir, server_dir):
            base.mkdir()
            for name, data in [("a", b"AAAA"), ("b", b"BBBB")]:
                (base / name).write_bytes(data)
                os.utime(base / name, (1700000000,) * 2)
        mixed = dict(source=host_dir, folder="/collisions")
        await sync(*content, "--apply", **mixed)
        for name in ["a", "b"]:
            (host_dir / name).rename(host_dir / ("local-" + name))
            (server_dir / name).rename(server_dir / ("remote-" + name))
        mixed_rev = dict(source=account + "/collisions", dest=host_dir)
        env["SFS_DATA_DIR"] = str(home / "collisions-second")
        for pair in [mixed, mixed_rev]:
            report = await sync(*content, **pair)
            assert report["conflicts"] == 2 and report["totalItems"] == 0, report
        (server_dir / "duplicate").write_bytes(b"AAAA")
        os.utime(server_dir / "duplicate", (1700000000,) * 2)
        assert (await sync(*content, **mixed))["conflicts"] == 1
        (server_dir / "duplicate").unlink()
        denied.add(b"/collisions/remote-a")
        (host_dir / "independent").write_bytes(b"separate")
        await sync(*content, "--apply", "--continue-on-error", "true", ok=False, **mixed)
        denied.clear()
        assert (server_dir / "independent").read_bytes() == b"separate"
        assert not list(host_dir.glob("remote-*")) and not list(server_dir.glob("local-*"))
        env["SFS_DATA_DIR"] = str(home / "collisions-third")
        assert (await sync(*content, **mixed))["conflicts"] == 2
        env["SFS_DATA_DIR"] = str(home / "device2")
        print("Passed SFTP same-size simultaneous renames with stable local IDs and identical remote timestamps")


        for count, comparison in [(1, "time"), (2, "time"), (2, "content")]:
            # Exercise an I/O failure both during exact comparison and
            # while separating several candidates with identical timestamps.
            name = f"denied-{count}-{comparison}"
            opts = ("--compare", comparison)
            safe = home / name
            safe.mkdir()
            pair = dict(source=safe, folder="/" + name)
            for i in range(count):
                (safe / str(i)).write_text(str(i))
                os.utime(safe / str(i), (1700000000,)*2)
            await sync(*opts, "--apply", **pair)
            folder = root / name
            for i in range(count):
                (folder / str(i)).rename(folder / f"new-{i}")
            (folder / "independent").write_text("new copy")
            previous_ids = [(safe / str(i)).stat().st_ino for i in range(count)]
            denied.add(f"/{name}/new-0".encode())
            await sync(*opts, "--apply", "--continue-on-error", "true", **pair, ok=False)
            assert (safe / "independent").read_text() == "new copy"
            assert not any((safe / f"new-{i}").exists() for i in range(count))
            assert all((safe / str(i)).read_text() == str(i) for i in range(count))
            denied.clear()
            retry = await sync(*opts, "--apply", **pair)
            assert retry["plannedMoves"] == count and retry["processedBytes"] == 0, retry
            assert [(safe / f"new-{i}").stat().st_ino for i in range(count)] == previous_ids
            assert (safe / "new-0").read_text() == "0"
            assert (await sync(*opts, **pair))["totalItems"] == 0
        print("Passed SFTP move read failures protect old paths and allow independent copies")
        aliases = root / "links"
        aliases.mkdir()
        (aliases / "item").symlink_to(root / "missing")
        opts = ("--apply", "--mode", "mirror", "--links", "direct", "--deletion", "versions")
        pair = dict(source=account + "/links", folder="/copy")
        await sync(*opts, **pair)
        assert os.readlink(root / "copy/item") == str(root / "missing")
        assert (root / "copy/item").lstat().st_mtime == 1680000000
        assert (await sync(*opts, **pair))["totalItems"] == 0
        (aliases / "item").unlink()
        (aliases / "item").symlink_to(root / "new-target")
        await sync(*opts, **pair)
        assert os.readlink(root / "copy/item") == str(root / "new-target")
        archived, = (root / "copy/.shadowfilesync/versions").rglob("item")
        assert os.readlink(archived) == str(root / "missing")
        assert not list(root.rglob("*.sfs_tmp"))
        opts = ("--apply", "--links", "direct", *portable, "--versions-dir", account + "/vault", "--keep-max", "1")
        await sync(*opts, **pair)
        for n in range(2):
            (aliases / "item").unlink()
            (aliases / "item").symlink_to(root / f"target-{n}")
            # FFS v11 stores only whole-second link times across devices.
            os.utime(aliases / "item", (1700000000 + 10*n,) * 2, follow_symlinks=False)
            env["SFS_DATA_DIR"] = str(home / f"device-sftp-{n}")
            if n:
                interrupt_remove[("/" + first_link.relative_to(root).as_posix()).encode()] = "retry"
                result = await sync(*opts, "--retry", "1", "--retry-delay", "0", **pair)
                assert not interrupt_remove and result["retryCount"] == 1, result
                print("Passed SFTP direct link retention retry on another device")
            else:
                await sync(*opts[:-2], **pair)
                first_link, = vault.rglob("item")
                first_dir = first_link.parent
            assert os.readlink(root / "copy/item") == str(root / f"target-{n}")
        assert not first_dir.exists()
        kept, = vault.rglob("item")
        assert os.readlink(kept) == str(root / "target-0")
        assert not list(root.rglob("*.sfs_tmp"))
        if os.name == "posix":
            local_vault = home / "local-vault"
            for n in range(2):
                (aliases / "item").unlink()
                (aliases / "item").symlink_to(root / f"local-{n}")
                os.utime(aliases / "item", (1700000100 + 10*n,) * 2, follow_symlinks=False)
                env["SFS_DATA_DIR"] = str(home / f"local-vault-client-{n}")
                await sync("--apply", "--links", "direct", *portable, "--versions-dir", local_vault,
                           "--keep-max", "1", **pair)
            saved, = local_vault.rglob("item")
            assert os.readlink(saved) == "/local-0"
            local_src, local_dst = home / "links-left", home / "links-right"
            local_src.mkdir()
            local_dst.mkdir()
            (local_dst / "old").symlink_to("/dangling")
            await sync("--apply", "--mode", "mirror", "--links", "direct", "--versions-dir",
                       account + "/vault", source=local_src, dest=local_dst)
            uploaded, = vault.rglob("old")
            assert os.readlink(uploaded) == str(root / "dangling")
            assert not (local_dst / "old").is_symlink()
            if restore:
                multi = root / "multi"
                for part in ("first", "second"):
                    (multi / part).mkdir(parents=True)
                    (multi / part / "same name.txt").write_text(part)
                old_dirs = root / "empty-source"
                (old_dirs / "2025-09-12 120000/remote/empty").mkdir(parents=True)
                (old_dirs / "2025-09-12 120000/hidden").mkdir()
                (old_dirs / "2025-09-12 120000/hidden/sync.ffs_db").write_bytes(b"hidden")
                (old_dirs / "plain").mkdir()
                empty_dest = root / "empty-dest"
                empty_dest.mkdir()
                fixture_env = dict(env, SFS_FIXTURE_PORT=str(port), SFS_FIXTURE_HOME=str(home))
                fixture_env.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
                fixture_env.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
                proc = await asyncio.create_subprocess_exec(
                    "cargo", "test", "--locked", "loopback_sftp_link_restore", "--", "--ignored",
                    env=fixture_env)
                assert await proc.wait() == 0
                assert (empty_dest / "remote/empty").is_dir()
                assert not (empty_dest / "changed").exists()
                assert (empty_dest / "tree/empty").is_dir()
                alternate, = (empty_dest / "tree").glob("empty (*)")
                assert alternate.is_dir() and not list(alternate.iterdir())
                assert (old_dirs / "2025-09-12 120000/remote/empty").is_dir()
                print("Passed: SFTP legacy empty folder restore in both directions and remote to remote")
                for part, final in (("first", "partial"), ("second", "concurrent")):
                    assert (multi / part / "same name.txt").read_text().strip() == final
                    versions = [v.read_text().strip() for v in (multi / ".shadowfilesync").rglob("same name.txt")
                                if v.parent.name == part]
                    assert sorted(versions) == sorted([part, "single", "batch"]), (part, versions)
                assert not list(multi.rglob("*.sfs_tmp"))
                print("Passed SFTP batch editor, versioned write-back and partial conflict recovery")
                assert os.readlink(local_dst / "old") == "/dangling"
                recovered, = (root / "copy").glob("item (*)")
                assert os.readlink(recovered) == str(root / "local-0")
                assert os.readlink(root / "copy/item") == str(root / "local-1")
                assert os.readlink(root / "link-export/local") == str(root / "local-link")
                print("Passed SFTP and Unix direct link Copy To in both directions and overwrite refusal")
                print("Passed SFTP and Unix link restore without a local index")
            print("Passed Unix/SFTP direct link vaults in both directions and shared retention")
        print("Passed cross-end SFTP link archive and retention after switching devices")
        print("Passed SFTP direct broken symlinks, replacement and archiving")
        print("Passed SFTP paired history on newly created root and device switch")
        print("Passed SFTP host verification, preview, transfers, updates, deletion and lock cleanup")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
    parser.add_argument("--restore", action="store_true")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="sfs-sftp-") as directory:
        asyncio.run(test(args.bin.absolute(), Path(directory).resolve(), args.restore))
