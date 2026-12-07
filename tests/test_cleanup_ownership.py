"""Actual workers competing for a cleanup receipt and the reaper lock."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

from scripts import worktree_cleanup as cleanup, worktree_lineage as lineage


class CleanupOwnershipTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='cm-owner-test-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.cm = self.root / 'cm'
        self.cm.mkdir()
        self.ident = str(uuid.uuid4())
        self.children = []
        self.env = patch.dict(os.environ, {'CM_LINEAGE_HOME': str(self.cm), 'PYTHONPATH': str(Path(cleanup.__file__).resolve().parents[1])})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.patch_home = patch.object(cleanup, 'home', return_value=self.cm)
        self.patch_home.start()
        self.addCleanup(self.patch_home.stop)
        self.real_popen = subprocess.Popen
        def capture(*args, **kwargs):
            child = self.real_popen(*args, **kwargs)
            self.children.append(child)
            return child
        self.patch_popen = patch.object(cleanup.subprocess, 'Popen', side_effect=capture)
        self.patch_popen.start()
        self.addCleanup(self.patch_popen.stop)

    def make_helper(self, body):
        helper = self.root / 'worktree_cleanup.py'
        source = Path(cleanup.__file__).read_text()
        override = '\ndef test_apply(job):\n' + ''.join('    ' + line + '\n' for line in body.splitlines()) + 'apply=test_apply\n'
        helper.write_text(source.replace("if __name__ == '__main__':", override + "\nif __name__ == '__main__':"))
        return helper

    def delayed_helper(self, helper):
        path = self.root / 'delayed.py'
        path.write_text('import os,sys,time\ntime.sleep(.6)\nos.execv(sys.executable,[sys.executable,'
                        + repr(str(helper)) + ']+sys.argv[1:])\n')
        return path

    def job(self, phase='queued'):
        return {'id': self.ident, 'phase': phase, 'worker_protocol': 3, 'confirmation_version': 2,
                'task_id': 't', 'family': ['t'], 'candidates': []}

    def spawn(self, helper, timeout=None):
        with patch.object(cleanup, '__file__', str(helper)):
            if timeout is None:
                return cleanup.spawn_or_error(self.ident)
            with patch.object(cleanup, 'STARTUP_TIMEOUT', timeout):
                try:
                    return cleanup.spawn_or_error(self.ident)
                except RuntimeError:
                    return None

    def wait_for(self, path):
        deadline = time.monotonic() + 10
        while not path.exists():
            if time.monotonic() > deadline:
                self.fail(f'worker did not create {path}')
            time.sleep(.01)

    def wait_children(self):
        for child in self.children:
            child.wait(timeout=10)

    def test_completed_receipt_duplicate_is_noop(self):
        job = self.job('complete')
        job['results'] = [{'removed': True}]
        cleanup.write_job(job)
        before = cleanup.read_job(self.ident)
        self.spawn(Path(cleanup.__file__).resolve())
        self.wait_children()
        self.assertEqual(cleanup.read_job(self.ident), before)

    def test_apply_retries_while_preview_worker_still_owns_job(self):
        job = self.job('preview')
        job.update(confirmation_protocol=2, closing_sessions=[], unfinished_sessions=[])
        cleanup.write_job(job)
        with lineage.locked(cleanup.job_path(self.ident).with_suffix('.worker-lock')):
            with self.assertRaisesRegex(RuntimeError, 'finishing'):
                cleanup.request({'action': 'apply', 'id': self.ident, 'confirmation_version': 2})
            self.assertEqual(cleanup.read_job(self.ident)['phase'], 'preview')
        with patch.object(cleanup, 'spawn') as spawn:
            self.assertEqual(cleanup.request({'action': 'apply', 'id': self.ident, 'confirmation_version': 2})['phase'], 'queued')
            spawn.assert_called_once_with(self.ident)

    def test_live_owner_gets_duplicate_noop_handshake(self):
        cleanup.write_job(self.job())
        with lineage.locked(cleanup.job_path(self.ident).with_suffix('.worker-lock')):
            before = cleanup.read_job(self.ident)
            self.spawn(Path(cleanup.__file__).resolve())
            self.wait_children()
            self.assertEqual(cleanup.read_job(self.ident), before)

    def test_blocked_owner_duplicate_timeout_preserves_receipt_and_rechecks(self):
        killed = self.root / 'killed'
        helper = self.make_helper(f'Path({str(killed)!r}).touch()')
        delayed = self.delayed_helper(helper)
        cleanup.write_job(self.job())
        try:
            with lineage.locked(self.cm / 'worktree-reaper.lock'):
                self.spawn(helper)
                self.spawn(delayed, timeout=.1)
                self.assertEqual(cleanup.read_job(self.ident)['phase'], 'queued')
                # Simulate a terminal change while the owner is waiting on reaper.
                current = cleanup.read_job(self.ident)
                current.update(phase='error', message='cancelled externally')
                cleanup.write_job(current)
        finally:
            self.wait_children()
        self.assertFalse(killed.exists())
        self.assertEqual(cleanup.read_job(self.ident)['message'], 'cancelled externally')

    def test_cancelled_duplicate_arriving_after_completion_leaves_it_unchanged(self):
        started, go = self.root / 'applying', self.root / 'go'
        helper = self.make_helper(f'Path({str(started)!r}).touch()\nwhile not Path({str(go)!r}).exists(): time.sleep(.01)\njob.update(phase="complete", message="owner finished")\nwrite_job(job)')
        delayed = self.delayed_helper(helper)
        cleanup.write_job(self.job())
        try:
            self.spawn(helper)
            self.wait_for(started)
            self.spawn(delayed, timeout=.1)
            go.touch()
            self.children[0].wait(timeout=10)
            expected = cleanup.read_job(self.ident)
        finally:
            go.touch()
            self.wait_children()
        self.assertEqual(expected['phase'], 'complete')
        self.assertEqual(cleanup.read_job(self.ident), expected)
