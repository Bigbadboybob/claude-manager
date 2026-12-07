"""Exercise the exact read-only deployment preflight embedded in the guide."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class CleanupPreflightTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='cm-preflight-')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        text = (Path(__file__).resolve().parents[1] / 'doc/task-worktree-cleanup.md').read_text()
        self.script = text.split("python3 - <<'PY'\n", 1)[1].split('\nPY\n', 1)[0]
        self.directory = self.home / '.cm/worktree-cleanup'

    def run_preflight(self):
        return subprocess.run([sys.executable, '-c', self.script], env={**os.environ, 'HOME': str(self.home)},
                              text=True, capture_output=True, timeout=10)

    def test_absent_directory_is_clear(self):
        self.assertEqual(self.run_preflight().returncode, 0)

    def test_unreadable_directory_fails_closed(self):
        self.directory.mkdir(parents=True)
        self.directory.chmod(0)
        self.addCleanup(self.directory.chmod, 0o700)
        result = self.run_preflight()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('cannot verify', result.stdout)

    def test_unreadable_receipt_fails_closed(self):
        self.directory.mkdir(parents=True)
        path = self.directory / 'job.json'
        path.write_text('{"phase":"complete"}')
        path.chmod(0)
        self.addCleanup(path.chmod, 0o600)
        result = self.run_preflight()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('cannot verify', result.stdout)

    def test_queued_job_fails_closed(self):
        self.directory.mkdir(parents=True)
        (self.directory / 'job.json').write_text('{"phase":"queued"}')
        result = self.run_preflight()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('pending job', result.stdout)
