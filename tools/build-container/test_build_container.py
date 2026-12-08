import os
import importlib.machinery
import importlib.util
import sys
import signal
import subprocess
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
BACKEND = ROOT / "backend"
CONTAINERFILE = ROOT / "Containerfile"
CONTAINERIGNORE = ROOT / ".containerignore"


def write_exe(path: Path, content: str) -> None:
    path.write_text(content)
    path.chmod(0o755)


def load_link_adapter():
    loader = importlib.machinery.SourceFileLoader("catplay_msvc_link", str(ROOT / "msvc-link"))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


class LinkAdapterTests(unittest.TestCase):
    def test_response_quoting_round_trip(self):
        adapter = load_link_adapter()
        args = ["", "/DEBUG", 'two words', 'C:\\Program Files\\ends\\', 'literal"quote', 'multiple\\\\"slashes', '/LIBPATH:/target/space dir']
        content = "\r\n".join(subprocess.list2cmdline([arg]) for arg in args)
        self.assertEqual(adapter.parse_response(content), args)

    def test_long_link_arguments_use_single_response_file(self):
        adapter = load_link_adapter()
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            linker = root / "bin/x64/link"
            linker.parent.mkdir(parents=True)
            output = root / "received"
            write_exe(linker, "#!/bin/sh\n[ $# = 1 ] || exit 3\ncase \"$1\" in @z:*) cat \"${1#@z:}\" > \"$RESPONSE_COPY\";; *) exit 4;; esac\n")
            args = ["/NOLOGO", "/OUT:/target/output file.exe", "/LIBPATH:/cache/lib"] + [f"/target/{i:04d}/" + "x" * 80 + ".obj" for i in range(500)]
            self.assertGreater(sum(map(len, args)), 32767)
            env = dict(os.environ, MSVC_ROOT=d, RESPONSE_COPY=str(output))
            p = subprocess.run([sys.executable, str(ROOT / "msvc-link"), *args], env=env, capture_output=True, text=True)
            self.assertEqual(p.returncode, 0, p.stderr)
            received = adapter.parse_response(output.read_text(encoding="utf-16"))
            self.assertEqual(received, [adapter.convert(arg) for arg in args])
            self.assertEqual(received[:3], ["/NOLOGO", "/OUT:z:/target/output file.exe", "/LIBPATH:z:/cache/lib"])

    def test_rustc_response_file_is_expanded_and_translated(self):
        adapter = load_link_adapter()
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "rustc.rsp"
            p.write_text('"/target/file with spaces.obj"\n/DEBUG\n', encoding="utf-16")
            self.assertEqual(list(adapter.expand(["@" + str(p)])), ["z:/target/file with spaces.obj", "/DEBUG"])


class BuildContainerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.tmpdir = Path(self.tmp.name)
        self.cache = self.tmpdir / "cache"
        self.cache.mkdir()
        (self.cache / "msvc/bin/x64").mkdir(parents=True)
        for n in ["cl", "link", "lib"]:
            p = self.cache / "msvc/bin/x64" / n
            p.write_text("")
            p.chmod(0o755)
        (self.cache / "msvc-ready").write_text("ok\n")
        (self.cache / "license-accepted").write_text("ok\n")
        (self.cache / "home").mkdir(parents=True, exist_ok=True)
        self.bin = self.tmpdir / "bin"
        self.bin.mkdir()
        self.log = self.tmpdir / "log"
        self.env = os.environ.copy()
        self.env["PATH"] = f"{self.bin}:{self.env['PATH']}"
        self.env["CACHE_ROOT"] = str(self.cache)
        self.env["HOME"] = str(self.cache / "home")
        self.env["XWIN_ARCH"] = "x86_64"
        self.env["MSVC_ROOT"] = str(self.cache / "msvc")
        # Existing effective Wine settings by default. The path translator
        # maps to a real temporary directory owned by this test.
        (self.cache / "wine/drive_c/windows/temp").mkdir(parents=True)
        self.env["WINE_TEST_TEMP"] = str(self.cache / "wine/drive_c/windows/temp")
        write_exe(self.bin / "winepath", '#!/bin/bash\n[[ "$1" == -u && -n "$2" ]] || exit 1\nprintf "%s\\n" "$WINE_TEST_TEMP"\n')
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            if [[ "$1" == reg ]]; then
              printf '    TEMP    REG_SZ    C:\temp\n    TMP    REG_SZ    C:\temp\n'
            elif [[ "$1" == cmd ]]; then
              printf '%s=C:\temp\r\n' "${3#set }"
            else exit 1; fi
        """).lstrip())

    def fake_cargo(self, body: str) -> None:
        write_exe(self.bin / "cargo", "#!/bin/bash\nset -euo pipefail\n" + body)

    def test_container_build_context_includes_all_copied_files(self):
        included = {
            line[1:]
            for line in CONTAINERIGNORE.read_text().splitlines()
            if line.startswith("!")
        }
        copied = {
            line.split()[1]
            for line in CONTAINERFILE.read_text().splitlines()
            if line.startswith("COPY ")
        }
        self.assertTrue(copied)
        self.assertTrue(copied <= included)

    def test_sccache_defaults_are_used_for_all_build_modes(self):
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        self.fake_cargo(textwrap.dedent(r"""
            [[ "$RUSTC_WRAPPER" == sccache ]]
            [[ "$SCCACHE_DIR" == "$CACHE_ROOT/sccache" ]]
            [[ "$SCCACHE_CACHE_SIZE" == 10G ]]
            [[ -d "$SCCACHE_DIR" ]]
            printf '%s\n' "$*"
        """))
        for mode in ("linux", "xwin", "msvc"):
            with self.subTest(mode=mode):
                result = self.run_backend(mode, "build")
                self.assertIn("build", result.stdout)

    def test_sccache_settings_can_be_overridden(self):
        self.fake_cargo(textwrap.dedent(r"""
            [[ "$RUSTC_WRAPPER" == custom-wrapper ]]
            [[ "$SCCACHE_DIR" == "$CACHE_ROOT/custom-cache" ]]
            [[ "$SCCACHE_CACHE_SIZE" == 2G ]]
        """))
        self.run_backend("linux", "build", env={
            "RUSTC_WRAPPER": "custom-wrapper",
            "SCCACHE_DIR": str(self.cache / "custom-cache"),
            "SCCACHE_CACHE_SIZE": "2G",
        })

    def run_backend(self, *args, env=None, check=True, timeout=30):
        e = self.env.copy()
        if env:
            e.update(env)
        p = subprocess.run(
            ["bash", str(BACKEND), *args],
            env=e,
            cwd=self.tmpdir,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        if check and p.returncode != 0:
            raise AssertionError(f"rc={p.returncode}\nstdout={p.stdout}\nstderr={p.stderr}")
        return p

    def popen_backend(self, *args, env=None):
        e = self.env.copy()
        if env:
            e.update(env)
        return subprocess.Popen(
            ["bash", str(BACKEND), *args],
            env=e,
            cwd=self.tmpdir,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )

    def wait_for(self, path: Path, timeout=10):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if path.exists():
                return
            time.sleep(0.02)
        self.fail(f"timed out waiting for {path}")

    def test_xwin_exclusive_whole_invocation_serializes(self):
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == xwin ]]; then
              echo start $$ >> "$LOG"
              sleep 0.3
              echo end $$ >> "$LOG"
              exit 0
            fi
            exit 0
        """))
        e = {"LOG": str(self.log)}
        p1 = self.popen_backend("xwin", "build", env=e)
        p2 = self.popen_backend("xwin", "build", env=e)
        o1, e1 = p1.communicate(timeout=20)
        o2, e2 = p2.communicate(timeout=20)
        self.assertEqual(p1.returncode, 0, o1 + e1)
        self.assertEqual(p2.returncode, 0, o2 + e2)
        lines = self.log.read_text().splitlines()
        starts = [i for i, l in enumerate(lines) if l.startswith("start ")]
        ends = [i for i, l in enumerate(lines) if l.startswith("end ")]
        self.assertEqual(len(starts), 2)
        self.assertEqual(len(ends), 2)
        # Serialized: second start must be after first end.
        self.assertTrue(ends[0] < starts[1] or ends[1] < starts[0])

    def test_xwin_failure_releases_lock_for_retry(self):
        counter = self.tmpdir / "count"
        counter.write_text("0")
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == xwin ]]; then
              n=$(cat "$COUNT"); n=$((n+1)); echo "$n" > "$COUNT"
              if [[ "$n" == 1 ]]; then echo fail >&2; exit 3; fi
              exit 0
            fi
            exit 0
        """))
        e = {"COUNT": str(counter)}
        p = self.run_backend("xwin", "build", env=e, check=False)
        self.assertNotEqual(p.returncode, 0)
        p = self.run_backend("xwin", "build", env=e, check=False)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertEqual(counter.read_text().strip(), "2")

    def test_xwin_interrupt_releases_lock_for_retry(self):
        ready = self.tmpdir / "ready"
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == xwin ]]; then
              if [[ ! -f "$READY" ]]; then
                echo started > "$READY"
                sleep 30
              fi
              exit 0
            fi
            exit 0
        """))
        e = {"READY": str(ready)}
        p = self.popen_backend("xwin", "build", env=e)
        self.wait_for(ready)
        os.killpg(p.pid, signal.SIGTERM)
        try:
            p.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            p.communicate(timeout=5)
        p2 = self.run_backend("xwin", "build", env=e, check=False)
        self.assertEqual(p2.returncode, 0, p2.stdout + p2.stderr)

    def test_msvc_repairs_only_missing_windows_temp_values(self):
        (self.cache / "wine/drive_c/windows/temp").mkdir(parents=True, exist_ok=True)
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        self.env["WINE_TEST_LOG"] = str(self.log)
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            set -eu
            printf '%s\n' "$*" >> "$WINE_TEST_LOG"
            if [[ "$1" == reg && "$2" == query && $# == 3 ]]; then
              printf 'HKEY_CURRENT_USER\\Environment\n    TEMP    REG_SZ    C:\\existing\n'
              exit 0
            fi
            if [[ "$1" == reg && "$2" == add && "$5" == TMP && "$9" == 'C:\windows\temp' ]]; then exit 0; fi
            if [[ "$1" == cmd ]]; then
              printf '%s=C:\windows\temp\r\n' "${3#set }"
              exit 0
            fi
            exit 99
        """).lstrip())
        self.fake_cargo("exit 0\n")
        self.run_backend("msvc", "build")
        entries = self.log.read_text().splitlines()
        self.assertEqual(sum("reg add " in line for line in entries), 1)
        self.assertIn(r"/v TMP /t REG_SZ /d C:\windows\temp /f", entries[1])
        self.assertEqual(sum("cmd /c set " in line for line in entries), 2)

    def test_msvc_registry_error_never_modifies_values(self):
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        self.env["WINE_TEST_LOG"] = str(self.log)
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            printf '%s\n' "$*" >> "$WINE_TEST_LOG"
            exit 1
        """).lstrip())
        self.fake_cargo("exit 99\n")
        result = self.run_backend("msvc", "build", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refusing to modify registry", result.stderr)
        self.assertNotIn("reg add", self.log.read_text())

    def test_msvc_missing_effective_temp_aborts(self):
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            if [[ "$1" == reg && "$2" == query ]]; then
              printf '    TEMP    REG_SZ    C:\\temp\n    TMP    REG_SZ    C:\\temp\n'
              exit 0
            fi
            exit 1
        """).lstrip())
        self.fake_cargo("exit 99\n")
        result = self.run_backend("msvc", "build", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("TEMP is not defined", result.stderr)

    def test_msvc_rejects_invalid_effective_directory(self):
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        self.env["WINE_TEST_TEMP"] = str(self.tmpdir / "nonexistent")
        self.fake_cargo("exit 99\n")
        result = self.run_backend("msvc", "build", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not point to a writable directory", result.stderr)

    def test_msvc_sets_target_specific_cmake_toolchain(self):
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        self.fake_cargo(textwrap.dedent(r"""
            [[ "${CMAKE_GENERATOR_x86_64_pc_windows_msvc:-}" == Ninja ]]
            [[ "${CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc:-}" == "$CACHE_ROOT/msvc-wine-toolchain.cmake" ]]
            [[ -z "${CMAKE_GENERATOR:-}" ]]
            cat "$CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc"
        """))
        result = self.run_backend("msvc", "build", env={"CMAKE_GENERATOR": ""})
        self.assertIn("set(CMAKE_SYSTEM_NAME Windows)", result.stdout)
        self.assertIn("set(CMAKE_SYSTEM_PROCESSOR AMD64)", result.stdout)
        for variable, executable in [("C_COMPILER", "cl"), ("CXX_COMPILER", "cl"), ("RC_COMPILER", "rc"), ("LINKER", "link"), ("AR", "lib"), ("MT", "mt")]:
            self.assertIn(f'set(CMAKE_{variable} "{self.cache / "msvc/bin/x64" / executable}")', result.stdout)
        self.fake_cargo('[[ -z "${CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc:-}" ]]\n')
        self.run_backend("linux", "build", env={"CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc": ""})

    def test_msvc_fails_explicitly_on_unexpected_wine_query_error(self):
        (self.cache / "wine/drive_c/windows/temp").mkdir(parents=True, exist_ok=True)
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            echo "ERROR: registry access denied" >&2
            exit 1
        """).lstrip())
        self.fake_cargo("exit 0\n")
        p = self.run_backend("msvc", "build", check=False)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("Cannot read Wine HKCU Environment", p.stderr)
        self.assertIn("registry access denied", p.stderr)

    def test_msvc_fails_when_windows_temp_dir_missing(self):
        (self.cache / "wine/drive_c/windows/temp").rmdir()
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        write_exe(self.bin / "wine", textwrap.dedent(r"""
            #!/bin/bash
            # Successful enumeration of a key with no TEMP or TMP values.
            echo 'HKEY_CURRENT_USER\Environment'
            exit 0
        """).lstrip())
        self.fake_cargo("exit 0\n")
        p = self.run_backend("msvc", "build", check=False)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("absent or not writable", p.stderr)

    def test_msvc_and_xwin_overlap_independent_locks(self):
        # Real overlap proves independent lock files.
        xwin_started = self.tmpdir / "xwin-started"
        msvc_started = self.tmpdir / "msvc-started"
        release = self.tmpdir / "release"
        self.fake_cargo(textwrap.dedent(r"""
            if [[ "${1:-}" == xwin ]]; then
              echo xwin > "$XWIN_STARTED"
              while [[ ! -f "$RELEASE" ]]; do sleep 0.05; done
              exit 0
            fi
            echo msvc > "$MSVC_STARTED"
            while [[ ! -f "$RELEASE" ]]; do sleep 0.05; done
            exit 0
        """))
        # fake wineboot for msvc
        write_exe(self.bin / "wineboot", "#!/bin/bash\nexit 0\n")
        e = {
            "XWIN_STARTED": str(xwin_started),
            "MSVC_STARTED": str(msvc_started),
            "RELEASE": str(release),
        }
        px = self.popen_backend("xwin", "build", env=e)
        pm = self.popen_backend("msvc", "build", env=e)
        self.wait_for(xwin_started)
        self.wait_for(msvc_started)
        release.write_text("go\n")
        ox, ex = px.communicate(timeout=20)
        om, em = pm.communicate(timeout=20)
        self.assertEqual(px.returncode, 0, ox + ex)
        self.assertEqual(pm.returncode, 0, om + em)

    def test_shell_takes_msvc_then_xwin_lock_order(self):
        # Hold xwin lock: shell should block on xwin after taking msvc (msvc not
        # taken by us), so acquiring msvc from here should still be possible? No.
        # Better: hold msvc lock only, shell must block before command and must NOT
        # hold xwin lock, so we can acquire xwin lock while shell is blocked.
        msvc_lock = self.cache / "msvc.lock"
        xwin_lock = self.cache / "xwin.lock"
        marker = self.tmpdir / "shell-ran"
        holder_ready = self.tmpdir / "msvc-held"
        holder = subprocess.Popen([
            "bash", "-c",
            f"exec 9>'{msvc_lock}'; flock 9; echo ok > '{holder_ready}'; sleep 0.4"
        ], start_new_session=True, text=True)
        self.wait_for(holder_ready)
        write_exe(self.bin / "touchcmd", f"#!/bin/bash\ntouch '{marker}'\n")
        p = self.popen_backend("shell", "touchcmd")
        time.sleep(0.15)
        self.assertFalse(marker.exists(), "shell ran command while msvc lock held")
        # Shell is blocked on msvc; xwin lock should be acquirable (not taken yet).
        probe = subprocess.run(
            ["bash", "-c", f"exec 8>'{xwin_lock}'; flock -n 8"],
            capture_output=True, text=True,
        )
        self.assertEqual(probe.returncode, 0, "xwin lock was held while shell blocked on msvc")
        holder.wait(timeout=5)
        out, err = p.communicate(timeout=20)
        self.assertEqual(p.returncode, 0, out + err)
        self.assertTrue(marker.exists())

    def test_shell_holds_both_locks_during_command(self):
        xwin_lock = self.cache / "xwin.lock"
        msvc_lock = self.cache / "msvc.lock"
        started = self.tmpdir / "started"
        release = self.tmpdir / "release"
        write_exe(self.bin / "hold", f"#!/bin/bash\ntouch '{started}'\nwhile [[ ! -f '{release}' ]]; do sleep 0.05; done\n")
        p = self.popen_backend("shell", "hold")
        self.wait_for(started)
        # Both locks must be held by shell/backend.
        m = subprocess.run(["bash", "-c", f"exec 9>'{msvc_lock}'; flock -n 9"], capture_output=True)
        x = subprocess.run(["bash", "-c", f"exec 8>'{xwin_lock}'; flock -n 8"], capture_output=True)
        self.assertNotEqual(m.returncode, 0, "msvc lock not held during shell")
        self.assertNotEqual(x.returncode, 0, "xwin lock not held during shell")
        release.write_text("go\n")
        out, err = p.communicate(timeout=20)
        self.assertEqual(p.returncode, 0, out + err)


if __name__ == "__main__":
    unittest.main()
