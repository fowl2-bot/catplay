"""Reusable lifecycle helpers for the USB MFi bench transport.

The bench transport is intentionally narrow: private USB SSH over the pinned
interface, ephemeral key-only Dropbear access, a local loopback-only SSH
forward to the device-local MFi signer, and authenticated native client
validation. This module owns process/cleanup safety; it does not configure
radios, does not emit secrets, and does not touch live bench state unless its
callers explicitly invoke commands.
"""

from __future__ import annotations

import argparse
import dataclasses
import os
import pathlib
import re
import shlex
import signal
import subprocess
import tempfile
import time
from typing import Callable, Mapping, Sequence

DEFAULT_IFACE = "enx0256851e0001"
DEFAULT_IFACE_MAC = "02:56:85:1e:00:01"
DEFAULT_USB_NET = "10.42.0.0/24"
DEFAULT_HOST_ADDR = "10.42.0.1/24"
DEFAULT_DEVICE_ADDR = "10.42.0.2"
DEFAULT_SSH_PORT = 2222
DEFAULT_SIGNER_PORT = 19002
DEFAULT_STAGE = pathlib.Path("/home/fowl/catplay-arm-433")
DEFAULT_DEVICE_RUN = "/run/catplay-hu-433"
DEFAULT_CLIENT = pathlib.Path(
    "/home/fowl/catplay-jlap-433.8mPvHp/target/debug/catplay_mfi"
)
PUBLIC_KEY_RE = re.compile(r"ssh-ed25519 [A-Za-z0-9+/=]+(?: [^\r\n]+)?")
HOST_KEY_RE = re.compile(r"^ssh-ed25519 [A-Za-z0-9+/=]+", re.M)
SECRET_PATTERNS = (
    re.compile(r"PRIVATE KEY-----", re.I),
    re.compile(r"\bssh-ed25519\s+[A-Za-z0-9+/=]{20,}\s+[A-Za-z0-9+/=@._:-]+"),
    re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\b"),
)


class TransportError(RuntimeError):
    """Base error for bench transport failures."""


class SerialCommandError(TransportError):
    def __init__(self, returncode: int, stdout: str = "", stderr: str = ""):
        super().__init__(f"serial command failed: {returncode}")
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr


class RemoteProcessError(TransportError):
    pass


class LocalProcessError(TransportError):
    pass


@dataclasses.dataclass(frozen=True)
class TransportConfig:
    stage: pathlib.Path = DEFAULT_STAGE
    iface: str = DEFAULT_IFACE
    iface_mac: str = DEFAULT_IFACE_MAC
    usb_net: str = DEFAULT_USB_NET
    host_addr: str = DEFAULT_HOST_ADDR
    device_addr: str = DEFAULT_DEVICE_ADDR
    ssh_port: int = DEFAULT_SSH_PORT
    signer_port: int = DEFAULT_SIGNER_PORT
    device_run: str = DEFAULT_DEVICE_RUN
    client: pathlib.Path = DEFAULT_CLIENT
    hold_seconds: int = 0
    connect_timeout: int = 5
    serial_timeout: int = 20
    local_poll_seconds: float = 3.0
    remote_startup_sleep: float = 1.0
    shutdown_timeout: float = 4.0

    def validate(self) -> None:
        if not (0 <= self.hold_seconds <= 690):
            raise ValueError("hold_seconds must be between 0 and 690")
        if not self.iface or "/" in self.iface or not re.fullmatch(r"[A-Za-z0-9_.:-]+", self.iface):
            raise ValueError("invalid interface name")
        for name, value in (
            ("ssh_port", self.ssh_port),
            ("signer_port", self.signer_port),
        ):
            if not (1 <= value <= 65535):
                raise ValueError(f"invalid {name}")
        if self.device_addr in {"0.0.0.0", "::", ""}:
            raise ValueError("device_addr must be an explicit device address")
        if self.signer_port != DEFAULT_SIGNER_PORT:
            # The remote signer must stay loopback-only on the pinned MFi port.
            raise ValueError("signer_port must remain the pinned loopback MFi port")
        if not self.device_run.startswith("/run/"):
            raise ValueError("device_run must be under /run")


def sanitize_diagnostic(text: str) -> str:
    """Remove obvious secrets/tokens from diagnostics before printing."""
    if not text:
        return ""
    sanitized = text.replace("\r", "")
    for pattern in SECRET_PATTERNS:
        sanitized = pattern.sub("[REDACTED]", sanitized)
    sanitized = re.sub(r"(?:/tmp/|/home/|/run/)[^\s'\"]+", "[PATH]", sanitized)
    return sanitized.strip()


def summarize_process(proc: subprocess.CompletedProcess[str] | None) -> str:
    if proc is None:
        return ""
    parts = []
    if proc.stdout:
        parts.append(proc.stdout.strip())
    if proc.stderr:
        parts.append(proc.stderr.strip())
    return sanitize_diagnostic("\n".join(p for p in parts if p))


def _run(cmd: Sequence[str], **kwargs) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, check=False, text=True, **kwargs)


def run_serial(
    stage: pathlib.Path,
    command: str,
    timeout: int = 20,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = _run,
) -> str:
    proc = runner(
        ["python3", str(stage / "serial-sh.py"), command, "15"],
        capture_output=True,
        timeout=timeout,
    )
    if proc.returncode:
        raise SerialCommandError(proc.returncode, proc.stdout or "", proc.stderr or "")
    return proc.stdout or ""


def serial_failure_labels(stdout: str, stderr: str) -> list[str]:
    combined = f"{stdout}\n{stderr}".lower()
    labels = []
    for label, pattern in [
        ("PROCESS_MISSING", "no such process"),
        ("COMMAND_MISSING", "not found"),
        ("PERMISSION", "permission denied"),
        ("NO_TERMINAL_RESPONSE", "no terminal response"),
        ("ADDR_BUSY", "address already in use"),
    ]:
        if pattern in combined:
            labels.append(f"SERIAL_ERROR_{label}")
    return labels


def remote_pidfile_path(device_run: str, session: str, name: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9._-]+", session):
        raise ValueError("invalid session name")
    if name not in {"wrapper", "signer"}:
        raise ValueError("invalid pidfile name")
    return f"{device_run.rstrip('/')}/{session}/{name}"


def remote_session_dir(device_run: str, session: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9._-]+", session):
        raise ValueError("invalid session name")
    base = device_run.rstrip("/")
    if not base.startswith("/run/"):
        raise ValueError("device_run must be under /run")
    return f"{base}/{session}"


def build_remote_start_command(
    config: TransportConfig,
    session: str,
    name: str,
    command: str,
    *,
    pidfile: str | None = None,
) -> str:
    session_dir = remote_session_dir(config.device_run, session)
    pidfile = pidfile or remote_pidfile_path(config.device_run, session, name)
    log_path = f"{session_dir}/ssh.log" if name == "wrapper" else f"{session_dir}/signer.log"
    return (
        "set -e; "
        f"cd {shlex.quote(config.device_run)}; "
        f"test -d {shlex.quote(session_dir)}; "
        f"timeout {int(config.hold_seconds + (60 if name == 'wrapper' else 35))} "
        f"{command} >{shlex.quote(log_path)} 2>&1 </dev/null & "
        f"echo $! > {shlex.quote(pidfile)}; "
        "sleep 1; "
        f"kill -0 $(cat {shlex.quote(pidfile)}); "
        f"echo {shlex.quote(name.upper() + '_READY')}"
    )


def build_remote_cleanup_command(
    config: TransportConfig,
    session: str,
    *,
    expected_cmd_substrings: Mapping[str, Sequence[str]] | None = None,
) -> str:
    """Build a remote cleanup command that only kills owned, expected PIDs.

    The command verifies /proc/<pid>/cmdline contains expected markers before
    sending TERM/KILL. It never reads or emits key material.
    """
    session_dir = remote_session_dir(config.device_run, session)
    expected_cmd_substrings = dict(expected_cmd_substrings or {})
    checks = []
    for name in ("signer", "wrapper"):
        pidfile = remote_pidfile_path(config.device_run, session, name)
        patterns = list(expected_cmd_substrings.get(name, []))
        if not patterns:
            # Never kill an unverified PID.
            checks.append(
                "if test -f " + shlex.quote(pidfile)
                + "; then pid=$(cat " + shlex.quote(pidfile) + " 2>/dev/null || true); "
                + "case \"$pid\" in ''|*[!0-9]*) ;; *) "
                + "if kill -0 \"$pid\" 2>/dev/null; then echo SKIP_UNVERIFIED:" + name + "; fi ;; esac; fi; "
            )
            continue
        pattern_checks = ""
        for pat in patterns:
            qpat = shlex.quote(pat)
            pattern_checks += (
                "cmd=$(tr '\\0' ' ' < /proc/$pid/cmdline 2>/dev/null || true); "
                f"printf '%s' \"$cmd\" | grep -Fq -- {qpat} || ok=1; "
            )
        checks.append(
            "if test -f "
            + shlex.quote(pidfile)
            + "; then pid=$(cat "
            + shlex.quote(pidfile)
            + " 2>/dev/null || true); "
            + "case \"$pid\" in ''|*[!0-9]*) pid= ;; esac; "
            + "if test -n \"$pid\" && test -d /proc/$pid; then ok=0; "
            + pattern_checks
            + "if test \"$ok\" = 0; then kill -TERM \"$pid\" 2>/dev/null || true; "
            + "for _ in 1 2 3 4 5; do kill -0 \"$pid\" 2>/dev/null || break; sleep 1; done; "
            + "kill -KILL \"$pid\" 2>/dev/null || true; else echo SKIP_UNOWNED:" + name + "; fi; fi; fi; "
        )
    return (
        "if test -d "
        + shlex.quote(session_dir)
        + "; then "
        + "".join(checks)
        + "rm -f "
        + " ".join(
            shlex.quote(f"{session_dir}/{f}")
            for f in [
                "authorized_keys",
                "host",
                "pid",
                "wrapper",
                "signer",
                "ssh.log",
                "signer.log",
            ]
        )
        + "; rmdir "
        + shlex.quote(session_dir)
        + " 2>/dev/null || true; fi; true"
    )


def build_remote_probe_command(config: TransportConfig, session: str) -> str:
    session_dir = remote_session_dir(config.device_run, session)
    return (
        "for f in signer wrapper; do "
        f"p={shlex.quote(session_dir)}/$f; "
        "if test -f \"$p\"; then pid=$(cat \"$p\" 2>/dev/null || true); "
        "if test -n \"$pid\" && kill -0 \"$pid\" 2>/dev/null; then echo LIVE:$f:$pid; "
        "else echo DEAD:$f:$pid; fi; else echo ABSENT:$f; fi; done; "
        f"if test -d {shlex.quote(session_dir)}; then echo SESSION_DIR_PRESENT; else echo SESSION_DIR_ABSENT; fi"
    )


def local_process_cmdline(pid: int) -> list[str]:
    cmdline_path = pathlib.Path(f"/proc/{pid}/cmdline")
    try:
        data = cmdline_path.read_bytes()
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return []
    if not data:
        return []
    return [part.decode("utf-8", "replace") for part in data.split(b"\0") if part]


def local_process_uid(pid: int) -> int | None:
    status_path = pathlib.Path(f"/proc/{pid}/status")
    try:
        status = status_path.read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return None
    for line in status.splitlines():
        if line.startswith("Uid:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return int(parts[1])
    return None


def verify_local_pid_ownership(
    pid: int,
    *,
    expected_uid: int | None = None,
    expected_cmd_substrings: Sequence[str] = (),
) -> bool:
    if pid <= 0:
        return False
    if expected_uid is None:
        expected_uid = os.getuid()
    uid = local_process_uid(pid)
    if uid != expected_uid:
        return False
    cmdline = local_process_cmdline(pid)
    if not cmdline:
        return False
    joined = "\0".join(cmdline)
    return all(s in joined for s in expected_cmd_substrings)


def terminate_local_process(
    proc: subprocess.Popen[str] | None,
    *,
    timeout: float = 4.0,
    expected_cmd_substrings: Sequence[str] = (),
    expected_uid: int | None = None,
) -> None:
    if proc is None:
        return
    if proc.poll() is not None:
        return
    pid = proc.pid
    if not verify_local_pid_ownership(
        pid, expected_uid=expected_uid, expected_cmd_substrings=expected_cmd_substrings
    ):
        if proc.poll() is not None:
            return
        raise LocalProcessError(f"refusing to terminate unverified local pid {pid}")
    proc.terminate()
    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass
    if proc.poll() is not None:
        return
    if not verify_local_pid_ownership(
        pid, expected_uid=expected_uid, expected_cmd_substrings=expected_cmd_substrings
    ):
        if proc.poll() is not None:
            return
        raise LocalProcessError(f"refusing to kill unverified local pid {pid}")
    proc.kill()
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        pass


def _validated_session_name(device_run: str, session: str) -> str:
    remote_session_dir(device_run, session)
    return session


class UsbMfiTransport:
    """Owns the USB MFi bench transport lifecycle for one session."""

    def __init__(
        self,
        config: TransportConfig,
        *,
        runner: Callable[..., subprocess.CompletedProcess[str]] = _run,
        popen: Callable[..., subprocess.Popen[str]] = subprocess.Popen,
        serial_runner: Callable[..., str] | None = None,
        now: Callable[[], float] = time.monotonic,
        sleep: Callable[[float], None] = time.sleep,
    ):
        config.validate()
        self.config = config
        self._runner = runner
        self._popen = popen
        self._serial_runner = serial_runner
        self._now = now
        self._sleep = sleep
        self._tmp: tempfile.TemporaryDirectory[str] | None = None
        self._session: str | None = None
        self._iface_added = False
        self._tunnel: subprocess.Popen[str] | None = None
        self._cleaned = False

    @property
    def session(self) -> str | None:
        return self._session

    @property
    def tunnel(self) -> subprocess.Popen[str] | None:
        return self._tunnel

    def _serial(self, command: str) -> str:
        if self._serial_runner is not None:
            return self._serial_runner(command)
        return run_serial(self.config.stage, command, timeout=self.config.serial_timeout, runner=self._runner)

    def _session_dir(self) -> str:
        if self._session is None:
            raise TransportError("session not initialized")
        return remote_session_dir(self.config.device_run, self._session)

    def _remote_expected_cmds(self) -> dict[str, Sequence[str]]:
        d = self._session_dir()
        return {
            # Match actual cmdline tokens (processes launched as ./dropbearmulti).
            "wrapper": ["dropbearmulti", "dropbear", f"{self.config.device_addr}:{self.config.ssh_port}", d],
            "signer": ["catplay_mfi_selftestfix", "server", f"127.0.0.1:{self.config.signer_port}"],
        }

    def prepare_local(self) -> pathlib.Path:
        self._tmp = tempfile.TemporaryDirectory(prefix="catplay-ssh-test-")
        tmp = pathlib.Path(self._tmp.name)
        self._session = "ssh-test-" + tmp.name.split("-")[-1]
        _validated_session_name(self.config.device_run, self._session)
        key = tmp / "client"
        proc = self._runner(
            ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)],
            capture_output=True,
            timeout=30,
        )
        if proc.returncode:
            raise TransportError("ssh-keygen failed")
        public = key.with_suffix(".pub").read_text(encoding="utf-8").strip()
        if not PUBLIC_KEY_RE.fullmatch(public):
            raise TransportError("generated public key has unexpected format")
        self._public = public
        return key

    def preflight(self) -> None:
        iface_addr = pathlib.Path(f"/sys/class/net/{self.config.iface}/address")
        mac = iface_addr.read_text(encoding="utf-8").strip()
        if mac != self.config.iface_mac:
            raise TransportError("USB interface MAC mismatch")
        proc = self._runner(
            ["ip", "-4", "route", "show", self.config.usb_net],
            capture_output=True,
            timeout=10,
        )
        if proc.returncode:
            raise TransportError("failed to inspect routes")
        if (proc.stdout or "").strip():
            raise TransportError("USB test subnet route already present")

    def add_host_addr(self) -> None:
        proc = self._runner(
            ["ip", "addr", "add", self.config.host_addr, "dev", self.config.iface],
            capture_output=True,
            timeout=10,
        )
        if proc.returncode:
            raise TransportError("failed to add host address")
        self._iface_added = True

    def provision_remote(self) -> pathlib.Path:
        assert self._tmp is not None and self._session is not None
        tmp = pathlib.Path(self._tmp.name)
        key = tmp / "client"
        public = self._public
        pub_parts = public.split()
        publine = (
            'no-agent-forwarding,no-X11-forwarding,no-pty,permitopen="127.0.0.1:19002" '
            + pub_parts[0]
            + " "
            + pub_parts[1]
        )
        session_dir = self._session_dir()
        out = self._serial(
            "set -e; umask 077; mkdir " + shlex.quote(session_dir)
            + "; printf '%s\\n' " + shlex.quote(publine)
            + " > " + shlex.quote(session_dir + "/authorized_keys")
            + "; cd " + shlex.quote(self.config.device_run)
            + "; ./dropbearmulti dropbearkey -t ed25519 -f " + shlex.quote(session_dir + "/host")
            + " >/dev/null 2>&1; ./dropbearmulti dropbearkey -y -f " + shlex.quote(session_dir + "/host")
        )
        keys = HOST_KEY_RE.findall(out)
        if len(keys) != 1:
            raise TransportError("missing verified public host key")
        known = tmp / "known_hosts"
        known.write_text(
            f"[{self.config.device_addr}]:{self.config.ssh_port} {keys[0]}\n",
            encoding="utf-8",
        )
        return known

    def start_remote_dropbear(self) -> None:
        session_dir = self._session_dir()
        cmd = (
            "set -e; cd " + shlex.quote(self.config.device_run)
            + "; timeout " + str(self.config.hold_seconds + 60)
            + " ./dropbearmulti dropbear -F -E -r " + shlex.quote(session_dir + "/host")
            + " -D " + shlex.quote(session_dir)
            + " -k -c /bin/false -p " + shlex.quote(f"{self.config.device_addr}:{self.config.ssh_port}")
            + " -l usb0 -P " + shlex.quote(session_dir + "/pid")
            + " >" + shlex.quote(session_dir + "/ssh.log") + " 2>&1 </dev/null & echo $! > "
            + shlex.quote(session_dir + "/wrapper")
            + "; sleep " + str(int(self.config.remote_startup_sleep))
            + "; kill -0 $(cat " + shlex.quote(session_dir + "/wrapper") + "); echo SSH_READY"
        )
        try:
            out = self._serial(cmd)
        except SerialCommandError as e:
            self._report_remote_log(session_dir + "/ssh.log")
            for label in serial_failure_labels(e.stdout, e.stderr):
                print(label, flush=True)
            raise
        if "SSH_READY" not in out:
            raise RemoteProcessError("dropbear wrapper did not report ready")

    def _report_remote_log(self, path: str) -> None:
        patterns = [
            ("BIND", "bind"),
            ("ADDRESS_BUSY", "Address already in use"),
            ("INVALID_ADDRESS", "Cannot assign requested address"),
            ("PERMISSION", "Permission denied"),
            ("NO_MEMORY", "Cannot allocate memory"),
            ("FOREGROUND", "Not backgrounding"),
            ("EXIT", "exit"),
            ("FAILED", "fail"),
            ("SIGNAL", "signal"),
        ]
        for label, pattern in patterns:
            try:
                result = self._serial(
                    "if test -f " + shlex.quote(path)
                    + " && grep -qi " + shlex.quote(pattern) + " " + shlex.quote(path)
                    + "; then echo MATCH; fi; true"
                )
            except Exception:
                continue
            if "MATCH" in result:
                print(f"DROPBEAR_LOG_{label}", flush=True)

    def start_tunnel(self, known_hosts: pathlib.Path) -> None:
        assert self._tmp is not None
        key = pathlib.Path(self._tmp.name) / "client"
        cmd = [
            "ssh", "-N", "-T",
            "-o", "BatchMode=yes",
            "-o", f"ConnectTimeout={self.config.connect_timeout}",
            "-o", "ExitOnForwardFailure=yes",
            "-o", "StrictHostKeyChecking=yes",
            "-o", f"UserKnownHostsFile={known_hosts}",
            "-o", "IdentitiesOnly=yes",
            "-o", "PasswordAuthentication=no",
            "-o", "KbdInteractiveAuthentication=no",
            "-i", str(key),
            "-p", str(self.config.ssh_port),
            "-L", f"127.0.0.1:{self.config.signer_port}:127.0.0.1:{self.config.signer_port}",
            f"root@{self.config.device_addr}",
        ]
        self._tunnel = self._popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        self._sleep(self.config.local_poll_seconds)
        if self._tunnel.poll() is not None:
            err = ""
            if self._tunnel.stderr is not None:
                try:
                    err = self._tunnel.stderr.read() or ""
                except Exception:
                    err = ""
            for term in [
                "Permission denied", "Host key verification failed", "Connection refused",
                "Connection reset", "Connection closed", "no matching", "Address already in use",
            ]:
                if term in err:
                    print(f"SSH_FAILURE: {term}", flush=True)
            raise LocalProcessError("SSH setup failed")

    def start_remote_signer(self) -> None:
        session_dir = self._session_dir()
        cmd = (
            "set -e; cd " + shlex.quote(self.config.device_run)
            + "; timeout " + str(self.config.hold_seconds + 35)
            + " ./catplay_mfi_selftestfix server 127.0.0.1:19002"
            + " >/dev/null 2>&1 </dev/null & echo $! > " + shlex.quote(session_dir + "/signer")
            + "; sleep " + str(int(self.config.remote_startup_sleep))
            + "; kill -0 $(cat " + shlex.quote(session_dir + "/signer") + "); echo SIGNER_READY"
        )
        try:
            out = self._serial(cmd)
        except SerialCommandError as e:
            self._report_remote_log(session_dir + "/signer.log")
            for label in serial_failure_labels(e.stdout, e.stderr):
                print(label, flush=True)
            raise
        if "SIGNER_READY" not in out:
            raise RemoteProcessError("signer did not report ready")

    def validate_native_client(self) -> None:
        proc = self._runner(
            [str(self.config.client), "client", f"127.0.0.1:{self.config.signer_port}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=12,
        )
        if proc.returncode:
            raise TransportError("native client test failed")

    def hold(self) -> None:
        if not self.config.hold_seconds:
            return
        print(f"TRANSPORT_READY 127.0.0.1:{self.config.signer_port}", flush=True)
        deadline = self._now() + self.config.hold_seconds
        while self._now() < deadline:
            if self._tunnel is not None and self._tunnel.poll() is not None:
                raise LocalProcessError("SSH tunnel exited during test window")
            remaining = deadline - self._now()
            self._sleep(min(0.5, max(0.0, remaining)))
        print("TRANSPORT_WINDOW_COMPLETE", flush=True)

    def cleanup(self) -> None:
        if self._cleaned:
            return
        self._cleaned = True
        errors: list[str] = []
        # Local tunnel first: it depends on remote listener.
        try:
            if self._tunnel is not None:
                terminate_local_process(
                    self._tunnel,
                    timeout=self.config.shutdown_timeout,
                    expected_cmd_substrings=["ssh", f"{self.config.device_addr}"],
                )
        except Exception as e:
            errors.append(f"local tunnel cleanup: {sanitize_diagnostic(str(e))}")
        # Remote owned processes and session dir.
        try:
            if self._session is not None:
                cmd = build_remote_cleanup_command(
                    self.config,
                    self._session,
                    expected_cmd_substrings=self._remote_expected_cmds(),
                )
                self._serial(cmd)
        except Exception as e:
            errors.append(f"remote cleanup: {sanitize_diagnostic(str(e))}")
        # Host address last.
        try:
            if self._iface_added:
                proc = self._runner(
                    ["ip", "addr", "del", self.config.host_addr, "dev", self.config.iface],
                    capture_output=True,
                    timeout=10,
                )
                if proc.returncode:
                    errors.append("host addr cleanup failed")
                else:
                    self._iface_added = False
        except Exception as e:
            errors.append(f"host addr cleanup: {sanitize_diagnostic(str(e))}")
        try:
            if self._tmp is not None:
                self._tmp.cleanup()
        except Exception as e:
            errors.append(f"temp cleanup: {sanitize_diagnostic(str(e))}")
        if errors:
            raise TransportError("; ".join(errors))

    def run(self) -> int:
        try:
            self.preflight()
            self.prepare_local()
            self.add_host_addr()
            known = self.provision_remote()
            print("EPHEMERAL_PUBLIC_KEYS_PROVISIONED", flush=True)
            self.start_remote_dropbear()
            print("USB_SSH_LISTENER_READY", flush=True)
            self.start_tunnel(known)
            print("SSH_TUNNEL_ESTABLISHED", flush=True)
            self.start_remote_signer()
            self.validate_native_client()
            print("AUTHENTICATED_USB_RPC_OK", flush=True)
            self.hold()
            return 0
        finally:
            self.cleanup()


def build_stale_remote_cleanup_command(config: TransportConfig) -> str:
    """Kill stale owned bench transport processes on the device.

    Only kills processes whose cmdline contains expected bench markers. This
    addresses bind collisions from stale Dropbear/MFi signer processes while
    refusing to touch unrelated processes.
    """
    # Dropbear: owned bench dropbearmulti dropbear bound to USB device addr:port.
    dropbear_markers = [
        "dropbearmulti",
        "dropbear",
        f"{config.device_addr}:{config.ssh_port}",
    ]
    signer_markers = [
        "catplay_mfi_selftestfix",
        "server",
        f"127.0.0.1:{config.signer_port}",
    ]

    def marker_checks(markers: Sequence[str]) -> str:
        checks = "ok=0; "
        for pat in markers:
            qpat = shlex.quote(pat)
            checks += (
                "cmd=$(tr '\\0' ' ' < /proc/$pid/cmdline 2>/dev/null || true); "
                f"printf '%s' \"$cmd\" | grep -Fq -- {qpat} || ok=1; "
            )
        return checks

    return (
        "self=$$; "
        + "for pid in $(ls /proc 2>/dev/null | grep -E '^[0-9]+$'); do "
        + "test -d /proc/$pid || continue; "
        + "test \"$pid\" = \"$self\" && continue; "
        + marker_checks(dropbear_markers)
        + "if test \"$ok\" = 0; then kill -TERM \"$pid\" 2>/dev/null || true; "
        + "for _ in 1 2 3 4 5; do kill -0 \"$pid\" 2>/dev/null || break; sleep 1; done; "
        + "kill -KILL \"$pid\" 2>/dev/null || true; echo CLEANED_DROPBEAR:$pid; continue; fi; "
        + marker_checks(signer_markers)
        + "if test \"$ok\" = 0; then kill -TERM \"$pid\" 2>/dev/null || true; "
        + "for _ in 1 2 3 4 5; do kill -0 \"$pid\" 2>/dev/null || break; sleep 1; done; "
        + "kill -KILL \"$pid\" 2>/dev/null || true; echo CLEANED_SIGNER:$pid; continue; fi; "
        + "done; true"
    )


def find_stale_local_forward_pids(
    port: int,
    *,
    expected_uid: int | None = None,
) -> list[int]:
    """Find local ssh forward processes listening/forwarding on loopback port.

    Ownership-checked: only returns PIDs owned by expected_uid with ssh cmdline
    containing the expected local forward.
    """
    if expected_uid is None:
        expected_uid = os.getuid()
    pids: list[int] = []
    proc_root = pathlib.Path("/proc")
    marker = f"127.0.0.1:{port}:127.0.0.1:{port}"
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        uid = local_process_uid(pid)
        if uid != expected_uid:
            continue
        cmdline = local_process_cmdline(pid)
        if not cmdline:
            continue
        joined = "\0".join(cmdline)
        if "ssh" not in cmdline[0] and "ssh" not in joined:
            continue
        if marker in joined and "-L" in cmdline:
            pids.append(pid)
    return pids


def terminate_stale_local_forwards(
    port: int,
    *,
    timeout: float = 4.0,
    expected_uid: int | None = None,
) -> list[int]:
    killed: list[int] = []
    for pid in find_stale_local_forward_pids(port, expected_uid=expected_uid):
        if not verify_local_pid_ownership(
            pid,
            expected_uid=expected_uid,
            expected_cmd_substrings=["ssh", f"127.0.0.1:{port}:127.0.0.1:{port}"],
        ):
            continue
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            killed.append(pid)
            continue
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if not pathlib.Path(f"/proc/{pid}").exists():
                break
            time.sleep(0.1)
        if pathlib.Path(f"/proc/{pid}").exists() and verify_local_pid_ownership(
            pid,
            expected_uid=expected_uid,
            expected_cmd_substrings=["ssh", f"127.0.0.1:{port}:127.0.0.1:{port}"],
        ):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        killed.append(pid)
    return killed


def _install_signal_handlers(transport: UsbMfiTransport) -> dict[int, object]:
    previous: dict[int, object] = {}

    def handler(signum: int, _frame: object) -> None:
        try:
            transport.cleanup()
        finally:
            raise SystemExit(128 + signum)

    for sig in (signal.SIGTERM, signal.SIGINT):
        try:
            previous[sig] = signal.getsignal(sig)
            signal.signal(sig, handler)
        except Exception:
            pass
    return previous


def _restore_signal_handlers(previous: dict[int, object]) -> None:
    for sig, old in previous.items():
        try:
            signal.signal(sig, old)  # type: ignore[arg-type]
        except Exception:
            pass


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Bounded authenticated USB MFi bench transport; no radio configuration."
    )
    parser.add_argument(
        "--hold-seconds", type=int, default=0, choices=range(691), metavar="0..690",
        help="Keep validated connection available for this many seconds.",
    )
    parser.add_argument("--stage", type=pathlib.Path, default=DEFAULT_STAGE)
    parser.add_argument("--client", type=pathlib.Path, default=DEFAULT_CLIENT)
    parser.add_argument("--iface", default=DEFAULT_IFACE)
    parser.add_argument("--iface-mac", default=DEFAULT_IFACE_MAC)
    parser.add_argument("--cleanup-stale-remote", action="store_true",
                        help="Before startup, kill verified stale owned remote dropbear/signer processes.")
    parser.add_argument("--cleanup-stale-local", action="store_true",
                        help="Before startup, kill verified stale owned local ssh forwards on signer port.")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    config = TransportConfig(
        stage=args.stage,
        client=args.client,
        iface=args.iface,
        iface_mac=args.iface_mac,
        hold_seconds=args.hold_seconds,
    )
    if args.cleanup_stale_local:
        killed = terminate_stale_local_forwards(config.signer_port)
        if killed:
            print(f"STALE_LOCAL_FORWARDS_CLEANED {len(killed)}", flush=True)
    if args.cleanup_stale_remote:
        out = run_serial(config.stage, build_stale_remote_cleanup_command(config))
        cleaned = [line for line in out.splitlines() if line.startswith("CLEANED_")]
        if cleaned:
            print(f"STALE_REMOTE_CLEANED {len(cleaned)}", flush=True)

    transport = UsbMfiTransport(config)
    previous = _install_signal_handlers(transport)
    try:
        return transport.run()
    finally:
        _restore_signal_handlers(previous)


if __name__ == "__main__":
    raise SystemExit(main())
