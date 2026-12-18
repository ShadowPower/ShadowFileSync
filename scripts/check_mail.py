"""Linux SMTP regression using a throwaway local TLS sink. No mail is relayed."""
import argparse
import json
import os
import socket
import ssl
import subprocess
import tempfile
import threading
from email import policy
from email.parser import BytesParser
from pathlib import Path


def receive(listener, context, messages):
    with listener.accept()[0] as sock, context.wrap_socket(sock, server_side=True) as secure:
        stream = secure.makefile("rwb", buffering=0)
        stream.write(b"220 localhost ESMTP\r\n")
        while line := stream.readline():
            if line.startswith(b"EHLO "):
                stream.write(b"250-localhost\r\n250 AUTH PLAIN\r\n")
            elif line.startswith(b"AUTH PLAIN "):
                stream.write(b"235 OK\r\n")
            elif line.startswith((b"MAIL FROM:", b"RCPT TO:")):
                stream.write(b"250 OK\r\n")
            elif line == b"DATA\r\n":
                stream.write(b"354 Ready\r\n")
                parts = []
                while (part := stream.readline()) != b".\r\n":
                    assert part
                    parts.append(part)
                messages.append(BytesParser(policy=policy.default).parsebytes(b"".join(parts)))
                stream.write(b"250 OK\r\n")
            elif line == b"QUIT\r\n":
                stream.write(b"221 Bye\r\n")
                return
            else:
                raise AssertionError("Unexpected SMTP command")


parser = argparse.ArgumentParser()
parser.add_argument("--bin", type=Path, default=Path("target/release/shadowfilesync"))
binary = parser.parse_args().bin.absolute()
with tempfile.TemporaryDirectory() as tmp, socket.socket() as listener:
    root = Path(tmp)
    left, right = root / "left", root / "right"
    left.mkdir()
    right.mkdir()
    (left / "sample").write_text("hello")
    key, cert = root / "key.pem", root / "cert.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                    "-days", "1", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
                    "-keyout", key, "-out", cert], check=True, stderr=subprocess.DEVNULL)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    listener.bind(("127.0.0.1", 0))
    listener.listen()
    listener.settimeout(15)
    env = dict(os.environ, HOME=tmp, XDG_DATA_HOME=tmp + "/state", SSL_CERT_FILE=str(cert),
               SFS_SMTP_HOST="localhost", SFS_SMTP_PORT=str(listener.getsockname()[1]),
               SFS_SMTP_USER="from@example.org", SFS_SMTP_FROM="from@example.org",
               SFS_SMTP_PASSWORD="test-only")
    command = [binary, left, right, "--json", "--apply", "--email", "to@example.org"]
    messages = []
    worker = threading.Thread(target=receive, args=(listener, context, messages), daemon=True)
    worker.start()
    report = json.loads(subprocess.check_output(command, env=env, timeout=15))
    worker.join(3)
    assert report["processedItems"] == 1 and len(messages) == 1
    assert messages[0]["To"] == "to@example.org"
    assert "成功" in str(messages[0]["Subject"])
    assert "已完成 1 项" in messages[0].get_content()
    assert "test-only" not in str(messages[0])
    (left / "sample").write_text("new-left")
    (right / "sample").write_text("new-right")
    (left / "normal").write_text("copy")
    worker = threading.Thread(target=receive, args=(listener, context, messages), daemon=True)
    worker.start()
    conflict = command + ["--skip-conflicts", "true", "--compare", "content"]
    report = json.loads(subprocess.check_output(conflict + ["--email-when", "error-warning"],
                                                env=env, timeout=15))
    worker.join(3)
    assert report["syncResult"] == "warning" and report["processedItems"] == 1
    assert len(messages) == 2 and "警告" in str(messages[1]["Subject"])
    assert "跳过冲突 1 项" in messages[1].get_content()
    listener.close()
    subprocess.check_output(conflict + ["--email-when", "error-only"], env=env, timeout=10)
    print("Passed: implicit TLS SMTP success, skipped-conflict warning and error-only suppression")
