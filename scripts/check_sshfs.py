"""Run native-volume checks on a disposable Linux SSHFS loopback mount."""
import argparse
import asyncio
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

import asyncssh

from check_sftp import Server


async def test(binary, home, mount):
    root = home / "remote"
    root.mkdir()
    host = asyncssh.generate_private_key("ssh-ed25519")
    client = asyncssh.generate_private_key("ssh-ed25519")
    Server.expected_key = client.convert_to_public()
    identity = home / "client"
    client.write_private_key(identity)
    identity.chmod(0o600)
    async with asyncssh.listen("127.0.0.1", 0, server_factory=Server, server_host_keys=[host],
                               sftp_factory=lambda c: asyncssh.SFTPServer(c, chroot=str(root))) as listener:
        port = listener.get_port()
        hosts = home / "hosts"
        hosts.write_bytes(f"[127.0.0.1]:{port} ".encode() + host.export_public_key())
        # No agent, user configuration or persistent known-hosts updates.
        options = (f"BatchMode=yes,IdentityAgent=none,IdentitiesOnly=yes,IdentityFile={identity},"
                   f"UserKnownHostsFile={hosts},StrictHostKeyChecking=yes,"
                   "dir_cache=no,attr_timeout=0,entry_timeout=0,negative_timeout=0")
        proc = await asyncio.create_subprocess_exec(
            "sshfs", "-f", "-F", "/dev/null", "-p", str(port), "-o", options,
            "fixture@127.0.0.1:/", str(mount))
        try:
            for _ in range(150):
                if proc.returncode is not None:
                    raise RuntimeError(f"SSHFS exited during mount ({proc.returncode})")
                if await asyncio.to_thread(mount.is_mount):
                    break
                await asyncio.sleep(.1)
            else:
                raise TimeoutError("SSHFS did not mount")
            await asyncio.to_thread(subprocess.run, [
                sys.executable, "-u", Path(__file__).with_name("check_native_volumes.py"),
                "--bin", binary, "--volume", mount, "--network",
            ], check=True, timeout=240)
        finally:
            try:
                if await asyncio.to_thread(mount.is_mount):
                    await asyncio.to_thread(subprocess.run, ["fusermount3", "-u", mount],
                                            check=True, timeout=15)
            finally:
                if proc.returncode is None:
                    proc.terminate()
                await proc.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
    args = parser.parse_args()
    # Keep the mount outside any directory subject to recursive cleanup.
    with TemporaryDirectory(prefix="sfs-sshfs-") as tmp:
        home = Path(tmp).resolve()
        mount = home.with_name(home.name + "-mount")
        mount.mkdir(mode=0o700)
        try:
            asyncio.run(test(args.bin.resolve(strict=True), home, mount))
        finally:
            mount.rmdir()
