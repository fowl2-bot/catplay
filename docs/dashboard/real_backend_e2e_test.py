"""Host harness regressions; no firmware or browser runtime required."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    'real_backend_e2e', Path(__file__).with_name('real-backend-e2e.py'))
E2E = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(E2E)


class HarnessTests(unittest.TestCase):
    def test_archive_is_pinned_not_worktree(self):
        with tempfile.TemporaryDirectory() as temp:
            repo = Path(temp) / 'repo'
            repo.mkdir()

            def git(*args):
                return subprocess.check_output(['git', '-C', str(repo), *args], text=True).strip()

            git('init', '-q')
            git('config', 'user.name', 'Harness Test')
            git('config', 'user.email', 'harness@example.invalid')
            src = E2E.firmware_crate(repo)
            src.mkdir(parents=True)
            tracked = src / 'tracked.rs'
            tracked.write_text('first')
            git('add', '.')
            git('commit', '-qm', 'first')
            first = git('rev-parse', 'HEAD')
            tracked.write_text('second')
            git('commit', '-qam', 'second')
            second = git('rev-parse', 'HEAD')
            tracked.write_text('uncommitted')
            (src / 'untracked.rs').write_text('do not copy')
            for ref, expected, commit in [(first, 'first', first), ('HEAD', 'second', second)]:
                dest = Path(temp) / ('archive-' + expected)
                self.assertEqual(E2E.archive_crate(repo, ref, dest), commit)
                self.assertEqual((dest / 'tracked.rs').read_text(), expected)
                self.assertFalse((dest / 'untracked.rs').exists())
            self.assertEqual(tracked.read_text(), 'uncommitted')

    def test_staged_content_changes_fail(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / 'source'
            source.write_bytes(b'original')
            evidence = {'staged_crate_sha256': E2E.tree_digest(root)}
            E2E.verify_staged(root, evidence)
            source.write_bytes(b'modified')
            with self.assertRaisesRegex(AssertionError, 'staged crate changed'):
                E2E.verify_staged(root, evidence)
            source.write_bytes(b'original')
            (root / 'unexpected').write_bytes(b'new')
            with self.assertRaises(AssertionError):
                E2E.verify_staged(root, evidence)
            (root / 'unexpected').unlink()
            (root / 'link').symlink_to(source)
            with self.assertRaisesRegex(AssertionError, 'symlink'):
                E2E.verify_staged(root, evidence)

    def test_only_complete_local_ready_marker(self):
        marker = b'test web::host_e2e ... CATPLAY_E2E_READY 127.0.0.1:43210\n'
        self.assertEqual(E2E.ready_port(marker), 43210)
        self.assertEqual(E2E.ready_port(marker.replace(b'\n', b'\r\n')), 43210)
        for invalid in [marker[:-1], marker.replace(b'127.0.0.1', b'0.0.0.0'),
                        marker.replace(b'43210', b'65536'), marker.replace(b'43210', b'0')]:
            self.assertIsNone(E2E.ready_port(invalid))


if __name__ == '__main__':
    unittest.main()
