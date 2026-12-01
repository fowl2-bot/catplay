import os
import signal
import subprocess
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
BACKEND = ROOT / "backend"
LAUNCHER = ROOT / "catplay-build"


def write_exe(path: Path, content: str) -> None:
    path.write_text(content)
    path.chmod(0o755)


class BuildContainerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.tmpdir = Path(self.tmp.name)
        self.cache = self.tmpdir / "cache"
        self.cache.mkdir()
        self.bin = self.tmpdir / "bin"
        self.bin.mkdir()
        self.log = self.tmpdir / "log"
        self.env = os.environ.copy()
        self.env["PATH"] = f"{self.bin}:{self.env['PATH']}"
        self.env["CACHE_ROOT"] = str(self.cache)
        self.env["HOME"] = str(self.cache / "home")
        self.env["XWIN_ARCH"] = "x86_64"
        (self.cache / "license-accepted").write_text("ok\n")
        (self.cache / "home").mkdir(parents=True, exist_ok=True)

    def fake_cargo(self, body: str) -> None:
        write_exe(self.bin / "cargo", "#!/bin/bash\nset -euo pipefail\n" + body)

    def run_backend(self, *args, env=None, check=True):
        e = self.env.copy()
        if env:
            e.update(env)
        p = subprocess.run(
            ["bash", str(BACKEND), *args],
            env=e,
            cwd=self.tmpdir,
            text=True,
            capture_output=True,
            timeout=30,
        )
        if check and p.returncode != 0:
            raise AssertionError(f"rc={p.returncode}\nstdout={p.stdout}\nstderr={p.stderr}")
        return p

    def test_xwin_concurrent_first_use_provisions_once(self):
        self.fake_cargo(textwrap.dedent(r"""
            echo "$$:$*" >> "$LOG"
            if [[ "${1:-}" == "xwin" && "${2:-}" == "cache" && "${3:-}" == "xwin" ]]; then
              echo start >> "$PROV"
              sleep 0.3
              mkdir -p "$CACHE_ROOT/xwin/xwin"
              printf 'x86_64\nfile\n' > "$CACHE_ROOT/xwin/xwin/DONE"
              echo done >> "$PROV"
              exit 0
            fi
            if [[ "${1:-}" == "xwin" ]]; then
              [[ -f "$CACHE_ROOT/xwin/xwin/DONE" ]] || { echo missing-done >&2; exit 9; }
              exit 0
            fi
            exit 0
        """))
        prov = self.tmpdir / "prov"
        e = {"LOG": str(self.log), "PROV": str(prov)}
        p1 = subprocess.Popen(["bash", str(BACKEND), "xwin", "build"], env={**self.env, **e}, cwd=self.tmpdir, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        p2 = subprocess.Popen(["bash", str(BACKEND), "xwin", "build"], env={**self.env, **e}, cwd=self.tmpdir, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        o1, e1 = p1.communicate(timeout=20)
        o2, e2 = p2.communicate(timeout=20)
        self.assertEqual(p1.returncode, 0, o1 + e1)
        self.assertEqual(p2.returncode, 0, o2 + e2)
        lines = prov.read_text().splitlines()
        self.assertEqual(lines.count("start"), 1)
        self.assertEqual(lines.count("done"), 1)

    def test_xwin_provisioned_builds_concurrent(self):
        done = self.cache / "xwin/xwin/DONE"
        done.parent.mkdir(parents=True, exist_ok=True)
        done.write_text("x86_64\nfile\n")
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == "xwin" && "${2:-}" == "cache" ]]; then echo unexpected >&2; exit 7; fi
            if [[ "${1:-}" == "xwin" ]]; then
              echo start $$ >> "$LOG"
              sleep 0.3
              echo end $$ >> "$LOG"
              exit 0
            fi
            exit 0
        """))
        e = {"LOG": str(self.log)}
        t0 = time.time()
        p1 = subprocess.Popen(["bash", str(BACKEND), "xwin", "build"], env={**self.env, **e}, cwd=self.tmpdir, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        p2 = subprocess.Popen(["bash", str(BACKEND), "xwin", "build"], env={**self.env, **e}, cwd=self.tmpdir, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        p1.communicate(timeout=20)
        p2.communicate(timeout=20)
        self.assertEqual(p1.returncode, 0)
        self.assertEqual(p2.returncode, 0)
        elapsed = time.time() - t0
        self.assertLess(elapsed, 0.8)
        self.assertNotIn("unexpected", self.log.read_text() if self.log.exists() else "")

    def test_xwin_provision_failure_then_retry(self):
        counter = self.tmpdir / "count"
        counter.write_text("0")
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == "xwin" && "${2:-}" == "cache" && "${3:-}" == "xwin" ]]; then
              n=$(cat "$COUNT")
              n=$((n+1))
              echo "$n" > "$COUNT"
              if [[ "$n" == "1" ]]; then echo fail >&2; exit 3; fi
              mkdir -p "$CACHE_ROOT/xwin/xwin"
              printf 'x86_64\nfile\n' > "$CACHE_ROOT/xwin/xwin/DONE"
              exit 0
            fi
            if [[ "${1:-}" == "xwin" ]]; then
              [[ -f "$CACHE_ROOT/xwin/xwin/DONE" ]] || { echo missing >&2; exit 9; }
              exit 0
            fi
            exit 0
        """))
        e = {"COUNT": str(counter)}
        p = self.run_backend("xwin", "build", env=e, check=False)
        self.assertNotEqual(p.returncode, 0)
        self.assertFalse((self.cache / "xwin/xwin/DONE").exists())
        p = self.run_backend("xwin", "build", env=e, check=False)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertEqual(counter.read_text().strip(), "2")

    def test_xwin_interrupt_provision_then_retry(self):
        ready = self.tmpdir / "ready"
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == "xwin" && "${2:-}" == "cache" && "${3:-}" == "xwin" ]]; then
              if [[ ! -f "$READY" ]]; then
                echo started > "$READY"
                sleep 30
              fi
              mkdir -p "$CACHE_ROOT/xwin/xwin"
              printf 'x86_64\nfile\n' > "$CACHE_ROOT/xwin/xwin/DONE"
              exit 0
            fi
            if [[ "${1:-}" == "xwin" ]]; then
              [[ -f "$CACHE_ROOT/xwin/xwin/DONE" ]] || { echo missing >&2; exit 9; }
              exit 0
            fi
            exit 0
        """))
        e = {"READY": str(ready)}
        p = subprocess.Popen(["bash", str(BACKEND), "xwin", "build"], env={**self.env, **e}, cwd=self.tmpdir, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        for _ in range(100):
            if ready.exists():
                break
            time.sleep(0.05)
        self.assertTrue(ready.exists())
        os.killpg(p.pid, signal.SIGTERM)
        try:
            p.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            p.communicate(timeout=5)
        self.assertFalse((self.cache / "xwin/xwin/DONE").exists())
        p2 = self.run_backend("xwin", "build", env=e, check=False)
        self.assertEqual(p2.returncode, 0, p2.stdout + p2.stderr)
        self.assertTrue((self.cache / "xwin/xwin/DONE").exists())

    def test_launcher_shell_takes_xwin_lock(self):
        # fake podman exits immediately; we test lock ordering by holding xwin lock.
        write_exe(self.bin / "podman", "#!/bin/bash\nexit 0\n")
        xwin_lock = self.cache / "xwin.lock"
        xwin_lock.write_text("")
        # hold exclusive xwin lock in background, shell should block then succeed after release
        holder = subprocess.Popen(["bash", "-c", f"exec 8>'{xwin_lock}'; flock 8; echo locked > '{self.tmpdir}/locked'; sleep 0.3"], text=True)
        for _ in range(100):
            if (self.tmpdir / "locked").exists():
                break
            time.sleep(0.02)
        env = self.env.copy()
        env["XDG_DATA_HOME"] = str(self.tmpdir / "data")
        src = self.tmpdir / "proj"
        src.mkdir()
        (src / "Cargo.toml").write_text("[package]\nname='x'\nversion='0.0.0'\n")
        t0 = time.time()
        p = subprocess.Popen([str(LAUNCHER), "shell", "true"], cwd=src, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        out, err = p.communicate(timeout=20)
        holder.wait(timeout=5)
        elapsed = time.time() - t0
        self.assertEqual(p.returncode, 0, out + err)
        self.assertGreaterEqual(elapsed, 0.25)


    def test_xwin_ignores_msvc_lock(self):
        # MSVC/Wine lock is independent from Xwin SDK lock.
        msvc = self.tmpdir / "msvc.lock"
        msvc.write_text("")
        done = self.cache / "xwin/xwin/DONE"
        done.parent.mkdir(parents=True, exist_ok=True)
        done.write_text("x86_64\nfile\n")
        self.fake_cargo('if [[ "${1:-}" == xwin ]]; then exit 0; fi\nexit 0\n')
        holder = subprocess.Popen(["bash", "-c", f"exec 9>'{msvc}'; flock 9; sleep 0.3"], text=True)
        try:
            p = self.run_backend("xwin", "build", check=False)
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        finally:
            holder.wait(timeout=5)

if __name__ == "__main__":
    unittest.main()
