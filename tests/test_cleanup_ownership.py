"""Actual workers competing for a cleanup receipt and the reaper lock."""
import os
import signal
import threading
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

    def test_round7_concurrent_launches_never_lose_all_workers(self):
        marker, ran = self.root / 'owner', self.root / 'ran'
        helper = self.root / 'race-helper.py'
        source = Path(cleanup.__file__).read_text()
        needle = "        with worker_lock(ident) as owned:\n            if not owned:\n"
        if needle in source:
            source = source.replace(needle, "        with worker_lock(ident) as owned:\n            if owned:\n                Path(" + repr(str(marker)) + ").touch()\n                time.sleep(.5)\n            if not owned:\n", 1)
        source = source.replace("if __name__ == '__main__':", "def race_preview(job):\n    Path(" + repr(str(ran)) + ").touch()\n    job['phase']='preview'; write_job(job)\npreview=race_preview\n\nif __name__ == '__main__':")
        helper.write_text(source)
        wrapper = self.root / 'wait-owner.py'
        wrapper.write_text('import os,sys,time\nfrom pathlib import Path\nwhile not Path(' + repr(str(marker)) + ').exists(): time.sleep(.01)\nos.execv(sys.executable,[sys.executable,' + repr(str(helper)) + ']+sys.argv[1:])\n')
        a_entered, release_a = threading.Event(), threading.Event()
        results = []
        def capture(args, **kwargs):
            args = list(args)
            if threading.current_thread().name == 'A':
                a_entered.set()
                if not release_a.wait(5):
                    raise RuntimeError('launcher barrier timed out')
            else:
                args[1] = str(wrapper)
            child = self.real_popen(args, **kwargs)
            self.children.append(child)
            return child
        def launch():
            try:
                cleanup.spawn_or_error(self.ident)
            except Exception as exc:
                results.append(exc)
        cleanup.write_job(self.job('scanning'))
        with patch.object(cleanup, '__file__', str(helper)), patch.object(cleanup.subprocess, 'Popen', side_effect=capture):
            a = threading.Thread(target=launch, name='A')
            b = threading.Thread(target=launch, name='B')
            a.start()
            self.assertTrue(a_entered.wait(5))
            b.start()
            time.sleep(.2)
            release_a.set()
            a.join(10); b.join(10)
            self.wait_children()
        self.assertFalse(a.is_alive() or b.is_alive())
        self.assertEqual(results, [])
        self.assertEqual(cleanup.read_job(self.ident)['phase'], 'preview')
        self.assertTrue(ran.exists())

    def test_round7_reservation_write_failure_marks_job_error(self):
        original = cleanup.write_job
        calls = []
        def write(job):
            calls.append(job['phase'])
            if len(calls) == 2:
                raise OSError('transient reservation write failure')
            return original(job)
        with patch.object(cleanup, 'write_job', side_effect=write), patch.object(cleanup.subprocess, 'Popen') as popen:
            with self.assertRaises(OSError):
                cleanup.request({'action':'preview', 'id':self.ident, 'task_id':'t', 'confirmation_version':2})
            popen.assert_not_called()
        self.assertEqual(cleanup.read_job(self.ident)['phase'], 'error')

    def test_round7_exit_after_handshake_does_not_leave_orphan(self):
        helper = self.root / 'crash-after-start.py'
        source = Path(cleanup.__file__).read_text()
        marker = "job_path(ident).with_suffix(f'.{token}.started').touch(mode=0o600)"
        self.assertIn(marker, source)
        helper.write_text(source.replace(marker, marker + '\n                    os._exit(8)', 1))
        cleanup.write_job(self.job('scanning'))
        try:
            self.spawn(helper)
        except RuntimeError:
            pass
        self.wait_children()
        state = cleanup.request({'action': 'status', 'id': self.ident})
        self.assertEqual(state['phase'], 'error')

    def test_round7_killed_worker_is_recovered_as_orphan(self):
        ready = self.root / 'scanning'
        helper = self.root / 'orphan-helper.py'
        source = Path(cleanup.__file__).read_text().replace("if __name__ == '__main__':", "def slow_preview(job):\n    Path(" + repr(str(ready)) + ").touch()\n    time.sleep(60)\npreview=slow_preview\n\nif __name__ == '__main__':")
        helper.write_text(source)
        cleanup.write_job(self.job('scanning'))
        self.spawn(helper)
        self.wait_for(ready)
        with cleanup.worker_lock(self.ident) as competing:
            self.assertIsNone(competing, 'the child must retain the launcher lock')
        os.kill(self.children[0].pid, signal.SIGKILL)
        self.children[0].wait(timeout=5)
        result = cleanup.request({'action':'status', 'id':self.ident})
        self.assertEqual(result['phase'], 'error')
        self.assertIn('worker lost', result['message'])

    def test_round7_worker_deadline_after_launcher_returns_starting(self):
        entered = self.root / 'stalled-bootstrap'
        helper = self.root / 'slow-bootstrap.py'
        source = Path(cleanup.__file__).read_text().replace('WORKER_STARTUP_TIMEOUT = 60.0', 'WORKER_STARTUP_TIMEOUT = 0.4')
        needle = "                load_project_modules()\n                with startup_gate:"
        self.assertIn(needle, source)
        source = source.replace(needle, "                Path(" + repr(str(entered)) + ").touch()\n                time.sleep(5)\n" + needle, 1)
        helper.write_text(source)
        before = time.monotonic()
        with patch.object(cleanup, '__file__', str(helper)), patch.object(cleanup, 'STARTUP_TIMEOUT', .1):
            result = cleanup.request({'action':'preview', 'id':self.ident, 'task_id':'t', 'confirmation_version':2})
        elapsed = time.monotonic() - before
        self.assertEqual(result['phase'], 'scanning')
        self.assertIn('starting', result['message'].lower())
        self.assertLess(elapsed, 1)
        self.wait_for(entered)
        receipt = cleanup.read_job(self.ident)
        self.assertEqual(receipt['phase'], 'scanning')
        with cleanup.worker_lock(self.ident) as competing:
            self.assertIsNone(competing, 'worker retains inherited lock after launcher returns')
        self.assertEqual(cleanup.read_job(self.ident), receipt)
        self.wait_children()
        result = cleanup.request({'action': 'status', 'id': self.ident})
        self.assertEqual(result['phase'], 'error')
        self.assertIn('worker lost', result['message'])
        with cleanup.worker_lock(self.ident) as available:
            self.assertIsNotNone(available, 'worker exit releases the lock')

    def test_round8_watchdog_exits_when_receipt_section_is_stalled(self):
        entered = self.root / 'receipt-stalled'
        helper = self.root / 'stalled-receipt.py'
        source = Path(cleanup.__file__).read_text().replace('WORKER_STARTUP_TIMEOUT = 60.0', 'WORKER_STARTUP_TIMEOUT = 0.3')
        needle = '                with startup_gate:\n                    job = read_job(ident)\n'
        self.assertIn(needle, source)
        source = source.replace(needle, '                with startup_gate:\n                    Path(' + repr(str(entered)) + ').touch()\n                    time.sleep(1)\n                    job = read_job(ident)\n', 1)
        helper.write_text(source)
        cleanup.write_job(self.job('scanning'))
        self.assertEqual(self.spawn(helper, timeout=.1), 'starting')
        self.wait_for(entered)
        time.sleep(.45)
        try:
            self.assertIsNotNone(self.children[0].poll(), 'watchdog must not wait on the stalled receipt gate')
        finally:
            self.wait_children()
        result = cleanup.request({'action': 'status', 'id': self.ident})
        self.assertEqual(result['phase'], 'error')
        self.assertIn('worker lost', result['message'])

    def test_round8_watchdog_does_not_interrupt_scan_after_handshake(self):
        entered = self.root / 'slow-preview'
        helper = self.root / 'slow-preview.py'
        source = Path(cleanup.__file__).read_text().replace('WORKER_STARTUP_TIMEOUT = 60.0', 'WORKER_STARTUP_TIMEOUT = 0.2')
        source = source.replace("if __name__ == '__main__':", "def slow_preview(job):\n    Path(" + repr(str(entered)) + ").touch()\n    time.sleep(.5)\n    job['phase']='preview'; write_job(job)\npreview=slow_preview\n\nif __name__ == '__main__':")
        helper.write_text(source)
        cleanup.write_job(self.job('scanning'))
        self.spawn(helper)
        self.wait_for(entered)
        self.wait_children()
        self.assertEqual(self.children[0].returncode, 0)
        self.assertEqual(cleanup.read_job(self.ident)['phase'], 'preview')

    def test_round8_watchdog_exits_if_startup_error_receipt_stalls(self):
        entered = self.root / 'error-receipt-stalled'
        helper = self.root / 'stalled-error-receipt.py'
        source = Path(cleanup.__file__).read_text().replace('WORKER_STARTUP_TIMEOUT = 60.0', 'WORKER_STARTUP_TIMEOUT = 0.3')
        override = ("def failing_import():\n    raise RuntimeError('bootstrap failed')\n"
                    "load_project_modules=failing_import\n"
                    "_original_mark_job_error=mark_job_error\n"
                    "def slow_mark(*args, **kwargs):\n    Path(" + repr(str(entered)) + ").touch()\n"
                    "    time.sleep(1)\n    return _original_mark_job_error(*args, **kwargs)\n"
                    "mark_job_error=slow_mark\n\nif __name__ == '__main__':")
        helper.write_text(source.replace("if __name__ == '__main__':", override))
        cleanup.write_job(self.job('scanning'))
        self.assertEqual(self.spawn(helper, timeout=.1), 'starting')
        self.wait_for(entered)
        time.sleep(.45)
        try:
            self.assertIsNotNone(self.children[0].poll(), 'watchdog must also cover a stalled error receipt')
        finally:
            self.wait_children()
        result = cleanup.request({'action': 'status', 'id': self.ident})
        self.assertEqual(result['phase'], 'error')
        self.assertIn('worker lost', result['message'])

    def test_round7_bootstrap_recovers_only_unowned_jobs(self):
        cleanup.write_job(self.job('queued'))
        other = str(uuid.uuid4())
        cleanup.write_job({**self.job('scanning'), 'id': other})
        with cleanup.worker_lock(other), patch.object(cleanup, 'inventory'), patch.object(cleanup, 'base_context'):
            cleanup.bootstrap()
            self.assertEqual(cleanup.read_job(other)['phase'], 'scanning')
        self.assertEqual(cleanup.read_job(self.ident)['phase'], 'error')
        self.assertIn('worker lost', cleanup.read_job(self.ident)['message'])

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
