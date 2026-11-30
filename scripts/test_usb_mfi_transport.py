import io
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import usb_mfi_transport as t


class FakeProc:
    def __init__(self, pid=1234, poll_seq=None):
        self.pid = pid
        self._poll_seq = list(poll_seq or [None])
        self.returncode = None
        self.stdout = None
        self.stderr = io.StringIO("")

    def poll(self):
        if self._poll_seq:
            v = self._poll_seq.pop(0)
            self.returncode = v
        return self.returncode

    def wait(self, timeout=None):
        if self.returncode is None:
            self.returncode = 0
        return self.returncode

    def terminate(self):
        self.terminated = True
        self.returncode = -15

    def kill(self):
        self.killed = True
        self.returncode = -9


def completed(args, rc=0, stdout="", stderr=""):
    return subprocess.CompletedProcess(args, rc, stdout=stdout, stderr=stderr)


class TransportTests(unittest.TestCase):
    def test_sanitize_diagnostic_redacts_secrets_and_paths(self):
        text = "err /home/fowl/secret ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMOCKKEY user@host PRIVATE KEY-----"
        out = t.sanitize_diagnostic(text)
        self.assertNotIn("/home/fowl", out)
        self.assertNotIn("AAAAC3NzaC1lZDI1NTE5AAAAIMOCKKEY", out)
        self.assertNotIn("user@host", out)
        self.assertNotIn("PRIVATE KEY", out)
        self.assertIn("[REDACTED]", out)

    def test_serial_failure_labels(self):
        labels = t.serial_failure_labels("No such process", "Address already in use")
        self.assertIn("SERIAL_ERROR_PROCESS_MISSING", labels)
        self.assertIn("SERIAL_ERROR_ADDR_BUSY", labels)

    def test_run_serial_raises_on_failure(self):
        def runner(cmd, **kwargs):
            return completed(cmd, rc=7, stdout="bad", stderr="oops")
        with self.assertRaises(t.SerialCommandError) as ctx:
            t.run_serial(pathlib.Path("/stage"), "echo hi", runner=runner)
        self.assertEqual(ctx.exception.returncode, 7)

    def test_remote_cleanup_command_verifies_ownership(self):
        cfg = t.TransportConfig()
        cmd = t.build_remote_cleanup_command(
            cfg,
            "ssh-test-abc",
            expected_cmd_substrings={"signer": ["catplay_mfi_selftestfix"], "wrapper": ["dropbear"]},
        )
        self.assertIn("catplay_mfi_selftestfix", cmd)
        self.assertIn("dropbear", cmd)
        self.assertIn("kill -TERM", cmd)
        self.assertIn("kill -KILL", cmd)
        self.assertIn("SKIP_UNOWNED", cmd)
        self.assertNotIn("kill $(cat", cmd)
        # Must scope to session dir pidfiles
        self.assertIn("/run/catplay-hu-433/ssh-test-abc/signer", cmd)

    def test_remote_cleanup_command_skips_unverified(self):
        cfg = t.TransportConfig()
        cmd = t.build_remote_cleanup_command(cfg, "ssh-test-abc", expected_cmd_substrings={})
        self.assertIn("SKIP_UNVERIFIED:signer", cmd)
        self.assertIn("SKIP_UNVERIFIED:wrapper", cmd)
        self.assertNotIn("kill -TERM", cmd)

    def test_stale_remote_cleanup_targets_expected_markers_only(self):
        cfg = t.TransportConfig()
        cmd = t.build_stale_remote_cleanup_command(cfg)
        for marker in ["dropbearmulti", "catplay_mfi_selftestfix", "10.42.0.2:2222", "127.0.0.1:19002"]:
            self.assertIn(marker, cmd)
        self.assertIn("CLEANED_DROPBEAR", cmd)
        self.assertIn("CLEANED_SIGNER", cmd)
        # bounded kill
        self.assertIn("kill -TERM", cmd)
        self.assertIn("kill -KILL", cmd)

    def test_verify_local_pid_ownership_checks_uid_and_cmdline(self):
        with mock.patch.object(t, "local_process_uid", return_value=os.getuid()):
            with mock.patch.object(t, "local_process_cmdline", return_value=["ssh", "-L", "127.0.0.1:19002:127.0.0.1:19002", "root@10.42.0.2"]):
                self.assertTrue(t.verify_local_pid_ownership(123, expected_cmd_substrings=["ssh", "127.0.0.1:19002:127.0.0.1:19002"]))
                self.assertFalse(t.verify_local_pid_ownership(123, expected_cmd_substrings=["ssh", "other"]))
        with mock.patch.object(t, "local_process_uid", return_value=99999):
            with mock.patch.object(t, "local_process_cmdline", return_value=["ssh"]):
                self.assertFalse(t.verify_local_pid_ownership(123, expected_cmd_substrings=["ssh"]))

    def test_terminate_local_process_refuses_unverified(self):
        proc = FakeProc(pid=4321)
        with mock.patch.object(t, "verify_local_pid_ownership", return_value=False):
            with self.assertRaises(t.LocalProcessError):
                t.terminate_local_process(proc, expected_cmd_substrings=["ssh"])

    def test_terminate_local_process_escalates_to_kill(self):
        proc = FakeProc(pid=4321)
        proc.terminate = mock.Mock()
        proc.kill = mock.Mock()
        calls = {"n": 0}

        def wait(timeout=None):
            calls["n"] += 1
            if calls["n"] == 1:
                raise subprocess.TimeoutExpired(cmd="ssh", timeout=timeout)
            proc.returncode = -9
            return -9

        proc.wait = wait
        proc.poll = mock.Mock(return_value=None)
        with mock.patch.object(t, "verify_local_pid_ownership", return_value=True):
            t.terminate_local_process(proc, timeout=0.01, expected_cmd_substrings=["ssh"])
        proc.terminate.assert_called_once()
        proc.kill.assert_called_once()

    def test_config_rejects_unsafe_values(self):
        with self.assertRaises(ValueError):
            t.TransportConfig(hold_seconds=999).validate()
        with self.assertRaises(ValueError):
            t.TransportConfig(signer_port=19003).validate()
        with self.assertRaises(ValueError):
            t.TransportConfig(device_run="/tmp/bad").validate()
        with self.assertRaises(ValueError):
            t.TransportConfig(iface="bad iface").validate()

    def test_cleanup_is_idempotent(self):
        cfg = t.TransportConfig()
        serial_calls = []

        def serial(cmd):
            serial_calls.append(cmd)
            return ""

        tr = t.UsbMfiTransport(cfg, runner=lambda *a, **k: completed(a[0]), serial_runner=serial)
        tr._session = "ssh-test-abc"
        tr._tmp = tempfile.TemporaryDirectory()
        tr.cleanup()
        n = len(serial_calls)
        tr.cleanup()
        self.assertEqual(len(serial_calls), n)

    def test_cleanup_runs_on_startup_failure_and_sanitizes(self):
        cfg = t.TransportConfig(local_poll_seconds=0, remote_startup_sleep=0)
        events = []

        def runner(cmd, **kwargs):
            events.append(list(cmd))
            if cmd[:3] == ["ip", "-4", "route"]:
                return completed(cmd, stdout="")
            if cmd[:2] == ["ip", "addr"]:
                return completed(cmd)
            if cmd[0] == "ssh-keygen":
                key = pathlib.Path(cmd[cmd.index("-f") + 1])
                key.write_text("private")
                key.with_suffix(".pub").write_text("ssh-ed25519 AAAATEST test\n")
                return completed(cmd)
            return completed(cmd)

        def serial(cmd):
            events.append(["serial", cmd])
            if "dropbearkey -y" in cmd:
                return "ssh-ed25519 AAAAHOST\n"
            if "SSH_READY" in cmd:
                raise t.SerialCommandError(7, "Address already in use", "")
            return ""

        tr = t.UsbMfiTransport(cfg, runner=runner, serial_runner=serial)
        real_read = pathlib.Path.read_text

        def fake_read(self, *a, **k):
            if str(self).endswith("/address"):
                return "02:56:85:1e:00:01\n"
            return real_read(self, *a, **k)

        with mock.patch.object(pathlib.Path, "read_text", autospec=True, side_effect=fake_read):
            with self.assertRaises(t.SerialCommandError):
                tr.run()
        serial_cmds = [e[1] for e in events if e[0] == "serial"]
        self.assertTrue(any("rm -f" in c for c in serial_cmds), serial_cmds)
        self.assertTrue(any(e[:2] == ["ip", "addr"] and "del" in e for e in events), events)

    def test_run_cleans_up_when_tunnel_exits_during_hold(self):
        cfg = t.TransportConfig(hold_seconds=1, local_poll_seconds=0, remote_startup_sleep=0, shutdown_timeout=0.1)
        tunnel = FakeProc(pid=2222, poll_seq=[None, 1, 1, 1])
        events = []

        def runner(cmd, **kwargs):
            if cmd[:3] == ["ip", "-4", "route"]:
                return completed(cmd, stdout="")
            if cmd[:2] == ["ip", "addr"]:
                return completed(cmd)
            if cmd[0] == "ssh-keygen":
                key = pathlib.Path(cmd[cmd.index("-f") + 1])
                key.write_text("private")
                key.with_suffix(".pub").write_text("ssh-ed25519 AAAATEST test\n")
                return completed(cmd)
            if str(cfg.client) == cmd[0]:
                return completed(cmd)
            return completed(cmd)

        def serial(cmd):
            events.append(cmd)
            if "dropbearkey -y" in cmd:
                return "ssh-ed25519 AAAAHOST\n"
            if "SSH_READY" in cmd:
                return "SSH_READY\n"
            if "SIGNER_READY" in cmd:
                return "SIGNER_READY\n"
            return ""

        tr = t.UsbMfiTransport(cfg, runner=runner, popen=lambda *a, **k: tunnel, serial_runner=serial, sleep=lambda s: None)
        real_read = pathlib.Path.read_text
        def fake_read(self, *a, **k):
            if str(self).endswith("/address"):
                return "02:56:85:1e:00:01\n"
            return real_read(self, *a, **k)
        with mock.patch.object(pathlib.Path, "read_text", autospec=True, side_effect=fake_read):
            with mock.patch.object(t, "verify_local_pid_ownership", return_value=True):
                with self.assertRaises(t.LocalProcessError):
                    tr.run()
        self.assertTrue(any("rm -f" in c for c in events))

    def test_stale_local_forward_scan_filters_ownership(self):
        with mock.patch.object(pathlib.Path, "iterdir") as iterdir:
            e1 = mock.Mock(); e1.name = "100"; e1.__truediv__ = lambda s, x: pathlib.Path(f"/proc/100/{x}")
            e2 = mock.Mock(); e2.name = "200"; e2.__truediv__ = lambda s, x: pathlib.Path(f"/proc/200/{x}")
            iterdir.return_value = [e1, e2]
            def uid(pid):
                return os.getuid() if pid == 100 else 0
            def cmdline(pid):
                if pid == 100:
                    return ["ssh", "-L", "127.0.0.1:19002:127.0.0.1:19002", "root@10.42.0.2"]
                return ["ssh", "-L", "127.0.0.1:19002:127.0.0.1:19002", "root@10.42.0.2"]
            with mock.patch.object(t, "local_process_uid", side_effect=uid):
                with mock.patch.object(t, "local_process_cmdline", side_effect=cmdline):
                    pids = t.find_stale_local_forward_pids(19002)
        self.assertEqual(pids, [100])

    def test_remote_expected_cmds_match_realistic_relative_cmdlines(self):
        cfg = t.TransportConfig()
        tr = t.UsbMfiTransport(cfg, runner=lambda *a, **k: completed(a[0]), serial_runner=lambda c: "")
        tr._session = "ssh-test-abc123"
        tr._tmp = tempfile.TemporaryDirectory()
        try:
            expected = tr._remote_expected_cmds()
            # Realistic cmdlines as launched by the module (relative binary after cd).
            wrapper_cmd = "./dropbearmulti dropbear -F -E -r /run/catplay-hu-433/ssh-test-abc123/host -D /run/catplay-hu-433/ssh-test-abc123 -k -c /bin/false -p 10.42.0.2:2222 -l usb0 -P /run/catplay-hu-433/ssh-test-abc123/pid"
            signer_cmd = "./catplay_mfi_selftestfix server 127.0.0.1:19002"
            for pat in expected["wrapper"]:
                self.assertIn(pat, wrapper_cmd)
            for pat in expected["signer"]:
                self.assertIn(pat, signer_cmd)
            # Signer marker must not require session dir (it is not in cmdline).
            self.assertNotIn("ssh-test-abc123", signer_cmd)
            self.assertFalse(any("ssh-test-abc123" == p or "/ssh-test-abc123" in p for p in expected["signer"]))
        finally:
            tr._tmp.cleanup()

    def test_stale_remote_cleanup_matches_realistic_relative_cmdlines(self):
        cfg = t.TransportConfig()
        cmd = t.build_stale_remote_cleanup_command(cfg)
        # Command should match relative/basename markers, not absolute-only paths.
        self.assertIn("dropbearmulti", cmd)
        self.assertIn("catplay_mfi_selftestfix", cmd)
        # Ensure it doesn't require absolute binary path that won't appear in /proc cmdline.
        self.assertNotIn("/run/catplay-hu-433/dropbearmulti", cmd)
        self.assertNotIn("/run/catplay-hu-433/catplay_mfi_selftestfix", cmd)

    def test_local_process_cmdline_race_safe(self):
        with mock.patch.object(pathlib.Path, "read_bytes", side_effect=FileNotFoundError):
            self.assertEqual(t.local_process_cmdline(999999), [])

    def test_terminate_local_process_allows_already_dead(self):
        proc = FakeProc(pid=4321)
        proc.poll = mock.Mock(return_value=0)
        with mock.patch.object(t, "verify_local_pid_ownership", return_value=False):
            t.terminate_local_process(proc, expected_cmd_substrings=["ssh"])  # should not raise


if __name__ == "__main__":
    unittest.main()

