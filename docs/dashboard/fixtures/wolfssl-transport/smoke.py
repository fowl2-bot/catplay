#!/usr/bin/env python3
"""Exercise a real loopback TLS transport with ephemeral test certificates.

Not a firmware deployment or a production certificate provisioning tool.
"""
import os
from pathlib import Path
import select
import socket
import ssl
import subprocess
import sys
import tempfile
import time

REQUEST = b"GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
RESPONSE = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK"


def openssl(*args, cwd):
    subprocess.run(["openssl", *args], cwd=cwd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def issue_test_chain(root):
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key",
            "-out", "ca.pem", "-days", "1", "-subj", "/CN=Ephemeral CatPlay test CA",
            "-addext", "basicConstraints=critical,CA:TRUE", cwd=root)
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "leaf.key",
            "-out", "leaf.csr", "-subj", "/CN=localhost", cwd=root)
    (root / "leaf.ext").write_text("basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\nkeyUsage=critical,digitalSignature,keyEncipherment\n")
    openssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-out", "leaf.pem", "-days", "1", "-extfile", "leaf.ext", cwd=root)


def read_line(proc, timeout=5):
    ready, _, _ = select.select([proc.stdout], [], [], timeout)
    assert ready, "fixture did not respond within deadline"
    line = proc.stdout.readline()
    assert line, f"fixture exited: {proc.poll()}"
    return line.decode().strip()


def connect(port, ctx, hostname="localhost"):
    raw = socket.create_connection(("127.0.0.1", port), timeout=4)
    try:
        return ctx.wrap_socket(raw, server_hostname=hostname)
    except BaseException:
        raw.close()
        raise


def transaction(port, ctx):
    start = time.monotonic()
    with connect(port, ctx) as conn:
        assert conn.version() == "TLSv1.3"
        handshake_ms = (time.monotonic() - start) * 1000
        # Deliberately separate application writes. TLS record boundaries must
        # not affect the caller's read loop.
        conn.sendall(REQUEST[:17])
        conn.sendall(REQUEST[17:])
        out = bytearray()
        while True:
            chunk = conn.recv(4096)
            if not chunk:
                break
            out.extend(chunk)
        assert bytes(out) == RESPONSE, out
        return conn.version(), handshake_ms


def main():
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="catplay-tls-test-") as tmp:
        root = Path(tmp)
        issue_test_chain(root)
        wrong = subprocess.run([str(binary), str(root / "leaf.pem"), str(root / "ca.key")],
                               cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=4)
        assert wrong.returncode != 0 and not wrong.stdout, "mismatched key accepted"
        proc = subprocess.Popen([str(binary), str(root / "leaf.pem"), str(root / "leaf.key")],
                                cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            port = int(read_line(proc).removeprefix("PORT="))
            baseline_fd = len(os.listdir(f"/proc/{proc.pid}/fd"))
            def sample_rss():
                status = Path(f"/proc/{proc.pid}/status").read_text()
                return {line.split(":")[0]: line.split(":")[1].strip()
                        for line in status.splitlines() if line.startswith(("VmRSS:", "VmHWM:"))}
            before = sample_rss()
            trusted = ssl.create_default_context(cafile=str(root / "ca.pem"))
            times = []
            for version in (ssl.TLSVersion.TLSv1_3,):
                trusted.minimum_version = trusted.maximum_version = version
                negotiated, elapsed = transaction(port, trusted)
                assert read_line(proc) == "OK"
                times.append((negotiated, round(elapsed, 2)))
            for ctx, hostname in ((ssl.create_default_context(), "localhost"),
                                  (trusted, "wrong.invalid")):
                try:
                    connect(port, ctx, hostname).close()
                except ssl.SSLCertVerificationError:
                    pass
                else:
                    raise AssertionError("untrusted certificate or wrong hostname accepted")
                assert read_line(proc).startswith("ERROR=")
            # Attempt legacy protocol. OpenSSL may reject locally before sending
            # ClientHello, so separately demonstrate server-side rejection using
            # an unencrypted request and no-input handshake.
            old = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            old.check_hostname = False
            old.verify_mode = ssl.CERT_NONE
            old.minimum_version = old.maximum_version = ssl.TLSVersion.TLSv1_2
            old.set_ciphers("DEFAULT:@SECLEVEL=0")
            try:
                connect(port, old).close()
            except (ssl.SSLError, ConnectionResetError):
                pass
            else:
                raise AssertionError("legacy protocol accepted")
            assert read_line(proc).startswith("ERROR=")
            with socket.create_connection(("127.0.0.1", port), timeout=4) as raw:
                raw.sendall(REQUEST)
                try:
                    data = raw.recv(4096)
                except ConnectionResetError:
                    data = b""
                assert b"HTTP/" not in data and b"OK" not in data
            assert read_line(proc).startswith("ERROR=")
            with socket.create_connection(("127.0.0.1", port), timeout=4):
                start = time.monotonic()
                assert read_line(proc, timeout=3) == "ERROR=Timeout"
                elapsed = time.monotonic() - start
                assert 1.1 < elapsed < 2.8, elapsed
            # A valid connection followed by silence must use the same absolute
            # budget, rather than resetting on each partial HTTP write.
            with connect(port, trusted) as conn:
                conn.sendall(REQUEST[:1])
                time.sleep(0.4)
                conn.sendall(REQUEST[1:2])
                assert read_line(proc, timeout=2.5) == "ERROR=Timeout"
            for _ in range(4):
                transaction(port, trusted)
                assert read_line(proc) == "OK"
            assert len(os.listdir(f"/proc/{proc.pid}/fd")) == baseline_fd, "descriptor leak"
            print("PASS: valid TLS 1.3, mismatched key, CA/hostname checks, old protocol, no HTTP fallback, handshake and request timeouts, fd reuse")
            print("Host handshake samples (ms):", times)
            print("Stalled handshake seconds:", round(elapsed, 3))
            print("Host process RSS before/after:", before, sample_rss())
            print("Stripped host fixture bytes:", binary.stat().st_size)
        finally:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    main()
