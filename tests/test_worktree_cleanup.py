from __future__ import annotations

import dataclasses
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

from scripts import worktree_cleanup as cleanup, worktree_lineage as lineage, worktree_reaper as reaper


class CleanupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='cm-cleanup-test-')
        self.base = Path(self.temp.name)
        self.cm = self.base / 'cm'
        self.root = self.cm / 'worktrees'
        self.root.mkdir(parents=True)
        self.env = patch.dict(os.environ, {'CM_LINEAGE_HOME': str(self.cm), 'HOME': str(self.base), 'CM_TUI_SESSION_ID': ''})
        self.env.start()
        self.repo = self.base / 'repo'
        self.repo.mkdir()
        self.git(self.repo, 'init', '-b', 'main')
        self.git(self.repo, 'config', 'user.name', 'Cleanup test')
        self.git(self.repo, 'config', 'user.email', 'test@example.invalid')
        (self.repo / '.gitignore').write_text('data/\n.env\n')
        (self.repo / 'file.txt').write_text('base\n')
        self.git(self.repo, 'add', 'file.txt', '.gitignore')
        self.git(self.repo, 'commit', '-qm', 'base')
        self.git(self.repo, 'update-ref', 'refs/remotes/origin/main', 'HEAD')
        self.worktree = self.root / 'parent'
        self.git(self.repo, 'worktree', 'add', '-b', 'parent', str(self.worktree))
        self.parent = lineage.register(self.worktree, task_ids=['task-1'], inherit_session=False)
        self.context = reaper.ScanContext(root=self.root, cm_home=self.cm, config_path=self.cm / 'daemon.toml',
            manifest_paths=(), now=time.time(), retention_days=7, unowned_retention_days=7,
            workspaces={self.worktree: reaper.WorkspaceFacts(task_ids={'task-1'})},
            tasks={'task-1': reaper.TaskFacts('task-1', 'done', 'oneshot', None, None, None)},
            tasks_by_branch={}, live_paths=set(), process_paths={}, task_state_available=True,
            session_state_available=True, fetch=False, artifact_root=self.cm / 'worktree-artifacts')

    def tearDown(self):
        self.env.stop()
        self.temp.cleanup()

    @staticmethod
    def git(path, *args):
        return subprocess.check_output(['git', '-C', str(path), *args], text=True, stderr=subprocess.DEVNULL).strip()

    def child(self, name, parent=None):
        path = self.root / name
        self.git(parent or self.worktree, 'worktree', 'add', '-b', name, str(path))
        return path

    def job(self, rows=None):
        return {'id': str(uuid.uuid4()), 'phase': 'queued', 'worker_protocol': 3, 'task_id': 'task-1', 'family': ['task-1'],
                'candidates': rows or [self.parent]}

    def run_apply(self, job):
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(reaper, 'refresh_dynamic_state'), patch.object(reaper, 'process_references', return_value={}):
            cleanup.apply(job)
        return cleanup.read_job(job['id'])

    def test_raw_git_hook_tracks_nested_descendants_and_chains_existing_hook(self):
        hook = self.repo / '.git/hooks/post-checkout'
        evidence = self.base / 'old-hook.log'
        hook.write_text(f'#!/bin/sh\nprintf "%s\\n" "$3" >> "{evidence}"\n')
        hook.chmod(0o755)
        lineage.install_hook(self.repo)
        child = self.child('raw-child')
        grandchild = self.child('raw-grandchild', child)
        records = lineage.records()
        child_record = next(row for row in records.values() if row['path'] == str(child))
        grand_record = next(row for row in records.values() if row['path'] == str(grandchild))
        self.assertIn(self.parent['id'], child_record['parents'])
        self.assertIn(child_record['id'], grand_record['parents'])
        self.assertEqual(evidence.read_text(), '1\n1\n')
        self.assertEqual(cleanup.inherited_owners(records)[grand_record['id']], {'task-1'})
        lineage.install_hook(self.repo)
        self.assertEqual(hook.read_text().count(lineage.MARKER), 1)

    def test_hook_keeps_preexisting_failure_and_does_not_reparent_branch_switches(self):
        hook = self.repo / '.git/hooks/post-checkout'
        hook.write_text('#!/bin/sh\nexit 7\n')
        hook.chmod(0o755)
        lineage.install_hook(self.repo)
        child = self.root / 'hook-exit'
        proc = subprocess.run(['git', '-C', str(self.worktree), 'worktree', 'add', '-b', 'hook-exit', str(child)], capture_output=True)
        self.assertEqual(proc.returncode, 7)
        before = next(row for row in lineage.records().values() if row['path'] == str(child))
        subprocess.run(['git', '-C', str(child), 'checkout', '-b', 'other'], capture_output=True)
        after = lineage.records()[before['id']]
        self.assertEqual(before['parents'], after['parents'])

    def commit(self, *args, session=''):
        env = {**os.environ, 'CM_TUI_SESSION_ID': session}
        subprocess.run(['git', '-C', str(self.repo), 'commit', '-q', '--allow-empty', *args],
                       check=True, capture_output=True, env=env)
        return self.git(self.repo, 'log', '-1', '--format=%B')

    def test_commit_trailer_hook_credits_the_authoring_session(self):
        hook = self.repo / '.git/hooks/prepare-commit-msg'
        hook.write_text('#!/bin/sh\nprintf "\\n[template]\\n" >> "$1"\n')
        hook.chmod(0o755)
        results = lineage.install_hooks(self.repo)
        self.assertEqual([Path(r['hook']).name for r in results], ['post-checkout', 'prepare-commit-msg'])
        lineage.install_hooks(self.repo)
        self.assertEqual(hook.read_text().count(lineage.TRAILER_MARKER), 1)
        message = self.commit('-m', 'feat: one', session='ts-author-1')
        self.assertIn('[template]', message, 'the pre-existing hook still runs')
        self.assertTrue(message.rstrip().endswith('CM-Session: ts-author-1'), message)
        # An amend by another session keeps the author's trailer.
        message = self.commit('--amend', '--no-edit', session='ts-lander-2')
        self.assertIn('CM-Session: ts-author-1', message)
        self.assertNotIn('ts-lander-2', message)
        # Outside a session nothing is added.
        self.assertNotIn('CM-Session', self.commit('-m', 'plain'))

    def test_commit_trailer_hook_skips_merges_and_keeps_a_failing_hook(self):
        lineage.install_trailer_hook(self.repo)
        msg = self.base / 'MERGE_MSG'
        msg.write_text('Merge branch x\n')
        with patch.dict(os.environ, {'CM_TUI_SESSION_ID': 'ts-lander'}):
            lineage.trailers([str(msg), 'merge'])
            self.assertEqual(msg.read_text(), 'Merge branch x\n')
            lineage.trailers([str(msg), 'message'])
        self.assertIn('CM-Session: ts-lander', msg.read_text())
        with patch.dict(os.environ, {'CM_TUI_SESSION_ID': 'ts-a', 'CM_MEMBER_ID': 'm-7'}):
            self.assertEqual(lineage.commit_trailers(), ['CM-Session: ts-a', 'CM-Member: m-7'])

        other = self.base / 'other'
        other.mkdir()
        self.git(other, 'init', '-b', 'main')
        hook = other / '.git/hooks/prepare-commit-msg'
        hook.write_text('#!/bin/sh\nexit 3\n')
        hook.chmod(0o755)
        lineage.install_trailer_hook(other)
        proc = subprocess.run(['git', '-C', str(other), '-c', 'user.name=t', '-c', 'user.email=t@t',
                               'commit', '-q', '--allow-empty', '-m', 'x'], capture_output=True)
        self.assertNotEqual(proc.returncode, 0, 'a failing pre-existing hook still aborts the commit')

    def test_checkout_local_hooks_are_not_modified_or_claimed_as_tracked(self):
        hooks = self.repo / '.hooks'
        hooks.mkdir()
        hook = hooks / 'post-checkout'
        original = '#!/bin/sh\nexit 0\n'
        hook.write_text(original)
        hook.chmod(0o755)
        for configured in ('.hooks', str(hooks)):
            with self.subTest(configured=configured):
                self.git(self.repo, 'config', 'core.hooksPath', configured)
                with self.assertRaisesRegex(ValueError, 'leaving checkout-'):
                    lineage.install_hook(self.repo)
                self.assertEqual(hook.read_text(), original)
                self.assertFalse(hook.with_name('post-checkout.before-cm-lineage').exists())

    def test_absolute_shared_custom_hook_directory_is_chained(self):
        hooks = self.base / 'shared-hooks'
        hooks.mkdir()
        hook = hooks / 'post-checkout'
        hook.write_text('#!/bin/sh\nexit 0\n')
        hook.chmod(0o755)
        self.git(self.repo, 'config', 'core.hooksPath', str(hooks))
        lineage.install_hook(self.repo)
        child = self.child('custom-hook-child')
        row = next(r for r in lineage.records().values() if r['path'] == str(child))
        self.assertIn(self.parent['id'], row['parents'])
        self.assertIn(lineage.MARKER, hook.read_text())

    def test_shared_hook_in_a_separate_dotfiles_repository_is_not_modified(self):
        hooks = self.base / 'dotfiles'
        hooks.mkdir()
        self.git(hooks, 'init')
        hook = hooks / 'post-checkout'
        hook.write_text('#!/bin/sh\nexit 0\n')
        self.git(hooks, 'add', 'post-checkout')
        self.git(self.repo, 'config', 'core.hooksPath', str(hooks))
        with self.assertRaisesRegex(ValueError, 'tracked hook'):
            lineage.install_hook(self.repo)
        self.assertNotIn(lineage.MARKER, hook.read_text())

    def test_deleted_recreated_path_gets_a_different_checkout_identity(self):
        old = self.parent['id']
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        self.git(self.repo, 'worktree', 'add', str(self.worktree), 'parent')
        self.assertNotEqual(lineage.checkout(self.worktree)['id'], old)
        self.assertNotIn(old, lineage.records())
        result = self.run_apply(self.job())
        self.assertTrue(self.worktree.exists())
        self.assertIn('identity changed', result['results'][0]['message'])

    def test_task_family_and_raw_descendants_exclude_unrelated_checkouts(self):
        self.context.tasks['child-task'] = reaper.TaskFacts('child-task', 'done', 'oneshot', None, None, None, 'task-1')
        child = self.child('cm-child')
        child_record = lineage.register(child, task_ids=['child-task'], inherit_session=False)
        raw = self.child('raw-grandchild', child)
        raw_record = lineage.register(raw, child, inherit_session=False)
        unrelated = self.child('unrelated')
        unrelated_record = lineage.register(unrelated, task_ids=['task-2'], inherit_session=False)
        rows = cleanup.selected_records(lineage.records(), cleanup.task_family(self.context.tasks, 'task-1'), self.parent)
        self.assertEqual({r['id'] for r in rows}, {self.parent['id'], child_record['id'], raw_record['id']})
        self.assertNotIn(unrelated_record['id'], {r['id'] for r in rows})

    def test_immediate_cleanup_overrides_age_but_preserves_wip_branch_and_artifacts(self):
        (self.worktree / 'file.txt').write_text('unique uncommitted work\n')
        (self.worktree / 'data').mkdir()
        (self.worktree / 'data/result.txt').write_text('important result\n')
        self.assertFalse(reaper.decision(self.worktree, self.context).eligible)
        result = self.run_apply(self.job())
        self.assertTrue(result['results'][0]['removed'], result)
        self.assertFalse(self.worktree.exists())
        self.assertEqual(self.git(self.repo, 'show', 'parent:file.txt'), 'unique uncommitted work')
        artifacts = list((self.cm / 'worktree-artifacts').rglob('result.txt'))
        self.assertEqual(len(artifacts), 1)
        self.assertEqual(artifacts[0].read_text(), 'important result\n')

    def test_live_sessions_shared_tasks_and_continuous_work_are_retained(self):
        for mode in ('live', 'shared', 'continuous'):
            with self.subTest(mode=mode):
                original = self.context
                self.context = dataclasses.replace(original, live_paths={self.worktree} if mode == 'live' else set())
                if mode == 'shared':
                    lineage.register(self.worktree, task_ids=['other-task'], inherit_session=False)
                if mode == 'continuous':
                    self.context = dataclasses.replace(original, workspaces={self.worktree: reaper.WorkspaceFacts(continuous=True)})
                result = self.run_apply(self.job())
                self.assertFalse(result['results'][0]['removed'])
                self.assertTrue(self.worktree.exists())
                expected = {'live': 'live_session', 'shared': 'shared with another task', 'continuous': 'continuous_workspace'}[mode]
                self.assertIn(expected, result['results'][0]['message'])
                lineage.atomic_json(self.cm / 'worktree-lineage' / (self.parent['id'] + '.json'), self.parent)
                self.context = original

    def test_reap_waits_out_its_own_dying_session_instead_of_refusing(self):
        """The operator chooses reap at close time and must not have to choose
        again. Closing a session is asynchronous — the agent's stdio MCP child
        exits a moment later, and under memory pressure that took MINUTES on
        2026-09-18 — so a single verdict turned "reap now" into a silent "keep"."""
        self.context.live_paths = {self.worktree}
        calls = {'n': 0}
        real = reaper.decision

        def decide(path, ctx, **kw):
            calls['n'] += 1
            if calls['n'] >= 3:          # the session finally goes away
                ctx.live_paths.discard(self.worktree)
            return real(path, ctx, **kw)

        job = self.job()
        with patch.object(cleanup, 'SETTLE_POLL_SECS', 0), \
             patch.object(cleanup, 'close_job_sessions', return_value=['ts-mine']), \
             patch.object(reaper, 'decision', side_effect=decide):
            done = self.run_apply(job)
        self.assertTrue(done['results'][0]['removed'], done['results'][0]['message'])
        self.assertGreaterEqual(calls['n'], 3, 'must have re-checked rather than refusing once')
        self.assertFalse(self.worktree.exists())

    def test_reap_gives_up_with_the_real_reason_when_the_session_never_dies(self):
        self.context.live_paths = {self.worktree}
        job = self.job()
        with patch.object(cleanup, 'SETTLE_POLL_SECS', 0), \
             patch.object(cleanup, 'SETTLE_TIMEOUT_SECS', -1), \
             patch.object(cleanup, 'close_job_sessions', return_value=['ts-mine']):
            done = self.run_apply(job)
        row = done['results'][0]
        self.assertFalse(row['removed'])
        self.assertIn('live_session', row['message'])
        self.assertIn('still held after', row['message'])
        self.assertTrue(self.worktree.exists())

    def test_a_live_session_this_job_did_not_close_is_refused_at_once(self):
        """Waiting is only honest when we just closed something. A session we
        did not close belongs to someone still using it."""
        self.context.live_paths = {self.worktree}
        started = time.monotonic()
        with patch.object(cleanup, 'SETTLE_POLL_SECS', 5), \
             patch.object(cleanup, 'close_job_sessions', return_value=[]):
            done = self.run_apply(self.job())
        self.assertLess(time.monotonic() - started, 5, 'must not wait when it closed nothing')
        self.assertIn('live_session', done['results'][0]['message'])
        self.assertNotIn('still held after', done['results'][0]['message'])

    def test_a_refusal_that_waiting_cannot_fix_is_reported_at_once(self):
        """Pinned, continuous and shared-with-another-task are real answers.
        Waiting on them would strand the operator on a "no" that never flips."""
        self.context.workspaces[self.worktree] = reaper.WorkspaceFacts(task_ids={'task-1'}, pinned=True)
        job = self.job()
        started = time.monotonic()
        with patch.object(cleanup, 'SETTLE_POLL_SECS', 5), \
             patch.object(cleanup, 'close_job_sessions', return_value=[]):
            done = self.run_apply(job)
        self.assertLess(time.monotonic() - started, 5, 'must not have slept on a permanent refusal')
        self.assertIn('pinned_workspace', done['results'][0]['message'])
        self.assertNotIn('still held after', done['results'][0]['message'])
        self.assertTrue(self.worktree.exists())

    def test_closing_is_scoped_to_the_family_and_spares_scheduler_owned_sessions(self):
        sent = []

        def rpc(method, params, timeout=15):
            if method == 'list_sessions':
                return {'ok': True, 'result': [
                    {'session_uid': 'ts-mine', 'task_id': 'task-1'},
                    {'session_uid': 'ts-orch', 'task_id': 'task-1', 'continuous_task_id': 'bug-triage'},
                    {'session_uid': 'ts-wf', 'task_id': 'task-1', 'workflow_run_id': 'run-1'},
                    {'session_uid': 'ts-other', 'task_id': 'task-elsewhere'},
                ]}
            sent.append((method, params))
            return {'ok': True, 'result': {}}

        job = self.job()
        job['closing_sessions'] = [{'session_uid': 'ts-mine', 'task_id': 'task-1'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'daemon_rpc', side_effect=rpc):
            closed = cleanup.close_job_sessions(job)
        self.assertEqual(closed, ['ts-mine'])
        self.assertEqual(sent, [('kill_session', {'session_uid': 'ts-mine'})])

    def test_an_unreachable_daemon_never_fails_the_job(self):
        job = self.job()
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'daemon_rpc', side_effect=OSError('socket gone')):
            self.assertEqual(cleanup.close_job_sessions(job), [])
        self.assertTrue(any('could not list sessions' in w for w in job.get('warnings', [])))

    def test_review107_kept_unfinished_remains_kept_after_terminal_transition(self):
        job = self.job()
        job.update(unfinished_sessions=[{'session_uid': 'kept', 'task_id': 'task-1'}],
                   closing_sessions=[], approved_unfinished_sessions=[])
        rows = [{'session_uid': 'kept', 'task_id': 'task-1', 'type': 'codex'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}) as rpc:
            self.assertEqual(cleanup.close_job_sessions(job), [])
            self.assertFalse(any(c.args[0] == 'kill_session' for c in rpc.call_args_list))

    def test_review107_late_terminal_session_never_closes(self):
        job = self.job()
        job.update(unfinished_sessions=[], closing_sessions=[{'session_uid': 'seen', 'task_id': 'task-1'}],
                   approved_unfinished_sessions=[])
        rows = [{'session_uid': 'seen', 'task_id': 'task-1', 'type': 'codex'},
                {'session_uid': 'late', 'task_id': 'task-1', 'type': 'codex'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}):
            self.assertEqual(cleanup.close_job_sessions(job), ['seen'])

    def test_review107_owner_shell_never_closes_even_if_previewed(self):
        job = self.job()
        job.update(unfinished_sessions=[], closing_sessions=[{'session_uid': 'shell', 'task_id': 'task-1'}],
                   approved_unfinished_sessions=[])
        rows = [{'session_uid': 'shell', 'task_id': 'task-1', 'type': 'bash', 'kind': 'shell'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}) as rpc:
            self.assertEqual(cleanup.close_job_sessions(job), [])
            self.assertTrue(any(c.args[1] == {'include_shells': True} for c in rpc.call_args_list))

    def test_review107_unversioned_apply_is_rejected_before_and_after_preview(self):
        job = self.job()
        for phase in ('scanning', 'preview'):
            with self.subTest(phase=phase):
                job['phase'] = phase
                cleanup.write_job(job)
                with patch.object(cleanup, 'spawn') as spawn:
                    with self.assertRaisesRegex(ValueError, '(?i)upgrade.*tui'):
                        cleanup.request({'action': 'apply', 'id': job['id']})
                    spawn.assert_not_called()
                self.assertEqual(cleanup.read_job(job['id'])['phase'], phase)

    def test_review107_legacy_queued_job_never_resumes_apply(self):
        job = self.job()
        cleanup.write_job(job)
        with patch.object(cleanup, 'apply') as apply:
            cleanup.worker(job['id'])
            apply.assert_not_called()
        result = cleanup.read_job(job['id'])
        self.assertEqual(result['phase'], 'error')
        self.assertIn('Upgrade the TUI', result['message'])

    def test_round5_incomplete_runtime_actual_spawn_records_error(self):
        tools = self.base / 'incomplete-runtime'
        tools.mkdir()
        helper = tools / 'worktree_cleanup.py'
        helper.write_text(Path(cleanup.__file__).read_text())
        (tools / 'worktree_lineage.py').write_text(Path(lineage.__file__).read_text())
        ident = str(uuid.uuid4())
        real_popen = subprocess.Popen
        children = []
        def capture(*args, **kwargs):
            child = real_popen(*args, **kwargs)
            children.append(child)
            return child
        with patch.object(cleanup, '__file__', str(helper)), \
             patch.object(cleanup.subprocess, 'Popen', side_effect=capture), \
             patch.dict(os.environ, {'PYTHONPATH': ''}):
            try:
                cleanup.request({'action': 'preview', 'id': ident, 'task_id': 'task-1', 'confirmation_version': 2})
            except RuntimeError:
                pass
            children[0].wait(timeout=10)
            job = cleanup.read_job(ident)
        self.assertEqual(job['phase'], 'error')
        self.assertIn('worktree_reaper', job['message'])

    def test_round5_worker_exit_before_handshake_records_exit_and_stderr(self):
        helper = self.base / 'early_exit.py'
        helper.write_text('import sys\nprint("startup diagnostic", file=sys.stderr)\nsys.exit(7)\n')
        job = self.job()
        job['phase'] = 'scanning'
        cleanup.write_job(job)
        with patch.object(cleanup, '__file__', str(helper)):
            with self.assertRaisesRegex(RuntimeError, 'exit code 7'):
                cleanup.spawn_or_error(job['id'])
        result = cleanup.read_job(job['id'])
        self.assertEqual(result['phase'], 'error')
        self.assertIn('startup diagnostic', result['message'])

    def test_round5_slow_worker_keeps_lock_after_launcher_timeout(self):
        helper = self.base / 'delayed.py'
        real_helper = str(Path(cleanup.__file__).resolve())
        helper.write_text('import os, sys, time\ntime.sleep(0.4)\nos.execv(sys.executable, [sys.executable, '
                          + repr(real_helper) + '] + sys.argv[1:])\n')
        job = self.job()
        job['phase'] = 'scanning'
        cleanup.write_job(job)
        children = []
        real_popen = subprocess.Popen
        def capture(*args, **kwargs):
            child = real_popen(*args, **kwargs)
            children.append(child)
            return child
        with patch.object(cleanup, '__file__', str(helper)), patch.object(cleanup, 'STARTUP_TIMEOUT', 0.1), \
             patch.object(cleanup.subprocess, 'Popen', side_effect=capture):
            self.assertEqual(cleanup.spawn_or_error(job['id']), 'starting')
            with cleanup.worker_lock(job['id']) as competing:
                self.assertIsNone(competing)
            children[0].wait(timeout=10)
        # The test runtime has no daemon state; the started worker fails safe.
        self.assertEqual(cleanup.read_job(job['id'])['phase'], 'error')

    def test_round4_startup_failure_marks_own_job_error(self):
        job = self.job()
        job['phase'] = 'scanning'
        cleanup.write_job(job)
        with patch.object(cleanup, 'load_project_modules', side_effect=RuntimeError('startup failed')):
            try:
                cleanup.worker(job['id'])
            except RuntimeError:
                pass
        self.assertEqual(cleanup.read_job(job['id'])['phase'], 'error')

    def test_round4_spawn_failure_marks_new_job_error(self):
        ident = str(uuid.uuid4())
        with patch.object(cleanup.subprocess, 'Popen', side_effect=RuntimeError('spawn failed')):
            with self.assertRaisesRegex(RuntimeError, 'spawn failed'):
                cleanup.request({'action': 'preview', 'id': ident, 'task_id': 'task-1', 'confirmation_version': 2})
        self.assertEqual(cleanup.read_job(ident)['phase'], 'error')

    def test_round4_startup_system_exit_marks_own_job_error(self):
        job = self.job()
        job['phase'] = 'scanning'
        cleanup.write_job(job)
        with patch.object(cleanup, 'load_project_modules', side_effect=SystemExit('stopping')):
            with self.assertRaises(SystemExit):
                cleanup.worker(job['id'])
        self.assertEqual(cleanup.read_job(job['id'])['phase'], 'error')

    def test_round4_legacy_preview_is_refused(self):
        with patch.object(cleanup, 'spawn') as spawn:
            with self.assertRaisesRegex(ValueError, 'Upgrade the TUI'):
                cleanup.request({'action': 'preview', 'id': str(uuid.uuid4()), 'task_id': 'task-1'})
            spawn.assert_not_called()

    def test_round4_replayed_legacy_worker_is_marked_error(self):
        job = self.job()
        job.update(phase='scanning', worker_protocol=2)
        cleanup.write_job(job)
        with patch.object(cleanup, 'preview') as preview:
            cleanup.worker(job['id'])
            preview.assert_not_called()
        self.assertEqual(cleanup.read_job(job['id'])['phase'], 'error')

    def test_round4_shared_checkout_does_not_include_or_close_other_workspace(self):
        rows = [
            {'session_uid': 'a', 'task_id': None, 'workspace_id': 'A', 'worktree_path': str(self.worktree), 'type': 'codex'},
            {'session_uid': 'b', 'task_id': None, 'workspace_id': 'B', 'worktree_path': str(self.worktree), 'type': 'codex'},
            {'session_uid': 'b-task', 'task_id': 'task-1', 'workspace_id': 'B', 'worktree_path': str(self.worktree), 'type': 'codex'},
        ]
        job = {'id': str(uuid.uuid4()), 'phase': 'scanning', 'task_id': None, 'mark_done': False,
               'workspace_id': 'A', 'worktree_path': str(self.worktree)}
        killed = []
        def rpc(method, params, timeout=15):
            if method == 'list_sessions':
                return {'ok': True, 'result': rows}
            killed.append(params['session_uid'])
            return {'ok': True}
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', side_effect=rpc), \
             patch.object(reaper, 'process_references', return_value={}):
            cleanup.preview(job)
            cleanup.close_job_sessions(job)
        self.assertEqual([row['session_uid'] for row in job['closing_sessions']], ['a'])
        self.assertEqual(killed, ['a'])

    def test_round4_workspace_cleanup_requires_workspace_id(self):
        with patch.object(cleanup, 'spawn') as spawn:
            with self.assertRaisesRegex(ValueError, 'requires workspace_id'):
                cleanup.request({'action': 'preview', 'id': str(uuid.uuid4()),
                                 'worktree_path': str(self.worktree), 'mark_done': False,
                                 'confirmation_version': 2})
            spawn.assert_not_called()

    def test_round4_validation_rechecks_reopened_and_missing_tasks(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        rows = [
            {'session_uid': 'reopened', 'task_id': 'task-1', 'workspace_id': 'A', 'type': 'codex'},
            {'session_uid': 'missing', 'task_id': 'missing', 'workspace_id': 'A', 'type': 'codex'},
            {'session_uid': 'taskless', 'task_id': None, 'workspace_id': 'A', 'type': 'codex'},
            {'session_uid': 'other', 'task_id': None, 'workspace_id': 'B', 'type': 'codex'},
        ]
        job = {'id': str(uuid.uuid4()), 'task_id': None, 'mark_done': False, 'workspace_id': 'A',
               'root_task_ids': ['task-1', 'missing'], 'family': ['task-1', 'missing'],
               'closing_sessions': rows, 'unfinished_sessions': []}
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}):
            self.assertEqual(cleanup.validate_local_sessions(job, []), ['taskless'])
            self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='unknown')
            self.assertEqual(cleanup.validate_local_sessions(job, []), ['taskless'])
            self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='done')
            self.assertEqual(cleanup.validate_local_sessions(job, []), ['reopened', 'taskless'])

    def test_round4_apply_preserves_sessions_kept_by_validation(self):
        job = self.job()
        job.update(mark_done=False, workspace_id='A', closing_sessions=[
            {'session_uid': 'reopened', 'task_id': 'task-1', 'workspace_id': 'A'}],
            protected_session_ids=['reopened'])
        rows = [{'session_uid': 'reopened', 'task_id': 'task-1', 'workspace_id': 'A', 'type': 'codex'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}):
            self.assertEqual(cleanup.close_job_sessions(job), [])

    def test_round4_validate_then_apply_keeps_reopened_session_even_if_it_finishes_later(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        rows = [
            {'session_uid': 'reopened', 'task_id': 'task-1', 'workspace_id': 'A', 'type': 'codex'},
            {'session_uid': 'taskless', 'task_id': None, 'workspace_id': 'A', 'type': 'codex'},
            {'session_uid': 'other', 'task_id': None, 'workspace_id': 'B', 'type': 'codex'},
        ]
        job = self.job()
        job.update(phase='preview', confirmation_protocol=2, task_id=None, root_task_ids=['task-1'],
                   family=['task-1'], mark_done=False, workspace_id='A', closing_sessions=rows,
                   unfinished_sessions=[])
        cleanup.write_job(job)
        killed = []
        def rpc(method, params, timeout=15):
            if method == 'list_sessions':
                return {'ok': True, 'result': rows}
            killed.append(params['session_uid'])
            return {'ok': True}
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', side_effect=rpc), patch.object(cleanup, 'spawn'):
            checked = cleanup.request({'action': 'validate', 'id': job['id'], 'workspace_id': 'A', 'confirmation_version': 2})
            self.assertEqual(checked['allowed_session_ids'], ['taskless'])
            queued = cleanup.request({'action': 'apply', 'id': job['id'], 'workspace_id': 'A',
                                      'confirmation_version': 2, 'protected_session_ids': ['reopened']})
            self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='done')
            self.assertEqual(cleanup.close_job_sessions(queued), ['taskless'])
            self.assertEqual(killed, ['taskless'])

    def test_round3_workspace_preview_includes_taskless_agents_not_shells(self):
        rows = [
            {'session_uid': 'taskless', 'task_id': None, 'workspace_id': 'ws', 'worktree_path': str(self.worktree), 'type': 'codex'},
            {'session_uid': 'shell', 'task_id': None, 'workspace_id': 'ws', 'worktree_path': str(self.worktree), 'type': 'bash', 'kind': 'shell'},
            {'session_uid': 'elsewhere', 'task_id': None, 'workspace_id': 'other', 'worktree_path': str(self.repo), 'type': 'codex'},
        ]
        job = {'id': str(uuid.uuid4()), 'phase': 'scanning', 'task_id': None, 'mark_done': False, 'workspace_id': 'ws', 'worktree_path': str(self.worktree)}
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}), \
             patch.object(reaper, 'process_references', return_value={}):
            cleanup.preview(job)
        self.assertEqual([row['session_uid'] for row in job['closing_sessions']], ['taskless'])

    def test_round3_host_closes_only_previewed_taskless_in_same_workspace(self):
        job = self.job()
        job.update(mark_done=False, workspace_id='ws', worktree_path=str(self.worktree),
                   closing_sessions=[{'session_uid': 'taskless', 'task_id': None, 'workspace_id': 'ws'}])
        rows = [
            {'session_uid': 'taskless', 'task_id': None, 'workspace_id': 'ws', 'worktree_path': str(self.worktree), 'type': 'codex'},
            {'session_uid': 'late', 'task_id': None, 'workspace_id': 'ws', 'worktree_path': str(self.worktree), 'type': 'codex'},
            {'session_uid': 'shell', 'task_id': None, 'workspace_id': 'ws', 'worktree_path': str(self.worktree), 'type': 'bash'},
        ]
        def rpc(method, params, timeout=15):
            return {'ok': True, 'result': rows if method == 'list_sessions' else {}}
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'daemon_rpc', side_effect=rpc):
            self.assertEqual(cleanup.close_job_sessions(job), ['taskless'])

    def test_review107_previewed_terminal_reopened_or_reassigned_is_kept(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        job = self.job()
        job['closing_sessions'] = [{'session_uid': 'reopened', 'task_id': 'task-1'},
                                   {'session_uid': 'moved', 'task_id': 'old-task'}]
        rows = [{'session_uid': 'reopened', 'task_id': 'task-1', 'type': 'codex'},
                {'session_uid': 'moved', 'task_id': 'task-1', 'type': 'codex'}]
        with patch.object(cleanup, 'base_context', return_value=self.context), \
             patch.object(cleanup, 'daemon_rpc', return_value={'ok': True, 'result': rows}):
            self.assertEqual(cleanup.close_job_sessions(job), [])

    def test_unfinished_sessions_require_previewed_identity_approval(self):
        self.context.tasks['child'] = reaper.TaskFacts('child', 'running', 'oneshot', None, None, None, 'task-1')
        rows = [{'session_uid': 'root', 'task_id': 'task-1', 'label': 'Root'},
                {'session_uid': 'child-one', 'task_id': 'child', 'label': 'Worker One'}]
        job = self.job()
        job.update(phase='scanning', worktree_path=str(self.worktree), mark_done=True)
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'family_sessions', return_value=rows):
            cleanup.preview(job)
        self.assertEqual(job['unfinished_sessions'], [{'session_uid': 'child-one', 'label': 'Worker One', 'task_id': 'child', 'workspace_id': None}])
        self.assertEqual(job['closing_sessions'][0]['label'], 'Root')
        with patch.object(cleanup, 'spawn'):
            with self.assertRaises(ValueError):
                cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2, 'approved_unfinished_sessions': ['new']})
            queued = cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2, 'approved_unfinished_sessions': ['child-one']})
        rows.append({'session_uid': 'new', 'task_id': 'child', 'label': 'Late worker'})
        sent = []
        def rpc(method, params, timeout=15):
            if method == 'list_sessions':
                return {'ok': True, 'result': rows}
            sent.append(params['session_uid'])
            return {'ok': True}
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'daemon_rpc', side_effect=rpc):
            self.assertEqual(cleanup.close_job_sessions({**queued, 'approved_unfinished_sessions': []}), ['root'])
            sent.clear()
            self.assertEqual(cleanup.close_job_sessions(queued), ['root', 'child-one'])
            self.assertEqual(sent, ['root', 'child-one'])

    def test_primary_checkout_is_never_removed(self):
        primary = lineage.register(self.repo, task_ids=['task-1'], inherit_session=False)
        result = self.run_apply(self.job([primary]))
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('primary', result['results'][0]['message'])
        self.assertTrue(self.repo.exists())

    def test_missing_state_and_live_process_guard_remain_effective(self):
        ctx = cleanup.scoped_context(self.context, self.parent, {'task-1'})
        for field in ('task_state_available', 'session_state_available'):
            self.assertFalse(reaper.decision(self.worktree, dataclasses.replace(ctx, **{field: False})).eligible)
        ctx.process_paths = {self.worktree: {123}}
        self.assertEqual(reaper.decision(self.worktree, ctx).reason, 'live_process_reference')

    def test_preview_is_read_only_and_apply_request_is_idempotent(self):
        job = self.job()
        job.update(worktree_path=str(self.worktree), phase='scanning')
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'family_sessions', return_value=[]):
            cleanup.preview(job)
        self.assertTrue(self.worktree.exists())
        self.assertEqual(cleanup.read_job(job['id'])['phase'], 'preview')
        with patch.object(cleanup, 'spawn') as spawn:
            first = cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2})
            with cleanup.worker_lock(job['id']):
                second = cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2})
        self.assertEqual(first['phase'], 'queued')
        self.assertEqual(second['phase'], 'queued')
        spawn.assert_called_once_with(job['id'])

    def test_changed_parent_and_nested_untracked_checkout_protect_parent(self):
        nested = self.worktree / 'nested'
        self.git(self.repo, 'worktree', 'add', '-b', 'nested', str(nested))
        result = self.run_apply(self.job())
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('nested checkout', result['results'][0]['message'])
        self.assertTrue(nested.exists())

    def workspace_preview(self):
        job = {'id': str(uuid.uuid4()), 'phase': 'scanning', 'task_id': None, 'worktree_path': str(self.worktree)}
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'family_sessions', return_value=[]), patch.object(reaper, 'process_references', return_value={}):
            cleanup.preview(job)
        return job

    def test_workspace_close_owns_its_bound_task_and_reaps_terminal_descendants(self):
        child = self.child('workspace-raw-child')
        lineage.register(child, self.worktree, inherit_session=False)
        job = self.workspace_preview()
        self.assertEqual(job['root_task_ids'], ['task-1'])
        self.assertEqual(job['family'], ['task-1'])
        self.assertTrue(all(r['reason'] != 'shared_with_another_task' for r in job['candidates']))
        result = self.run_apply(job)
        self.assertEqual(sum(r['removed'] for r in result['results']), 2)
        self.assertFalse(child.exists())

    def test_workspace_close_explains_running_task_instead_of_false_sharing(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        job = self.workspace_preview()
        self.assertEqual(job['candidates'][0]['reason'], 'task_not_terminal')
        self.assertEqual(job['root_tasks'][0]['status'], 'running')
        with patch.object(cleanup.time, 'monotonic', side_effect=[0, 31]):
            result = self.run_apply(job)
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('task_not_terminal', result['results'][0]['message'])

    def test_resolved_workspace_task_waits_for_done_update_before_cleanup(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        job = self.workspace_preview()
        def finish_task(_):
            self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='done')
        with patch.object(cleanup.time, 'sleep', side_effect=finish_task) as sleep:
            result = self.run_apply(job)
        sleep.assert_any_call(1)
        self.assertTrue(result['results'][0]['removed'])

    def test_workspace_close_rechecks_new_owners_against_preview_scope(self):
        job = self.workspace_preview()
        lineage.register(self.worktree, task_ids=['new-owner'], inherit_session=False)
        result = self.run_apply(job)
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('shared with another task', result['results'][0]['message'])

    def test_already_reaped_workspace_can_preview_and_complete_again(self):
        first = self.run_apply(self.workspace_preview())
        self.assertTrue(first['results'][0]['removed'])
        job = self.workspace_preview()
        self.assertEqual(job['phase'], 'preview')
        self.assertEqual(job['root_task_ids'], ['task-1'])
        self.assertEqual(job['candidates'], [])
        self.assertEqual(job['warnings'], [])
        self.assertIn('already absent', job['message'])
        result = self.run_apply(job)
        self.assertEqual(result['phase'], 'complete')
        self.assertIn('retained 0', result['message'])
        self.assertEqual(self.git(self.repo, 'show', 'parent:file.txt'), 'base')

    def test_missing_workspace_still_finds_durable_descendants_without_manifest(self):
        child = self.child('surviving-child')
        child_record = lineage.register(child, self.worktree, inherit_session=False)
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        self.context.workspaces = {}
        job = self.workspace_preview()
        self.assertEqual([row['id'] for row in job['candidates']], [child_record['id']])
        self.assertEqual(job['root_task_ids'], ['task-1'])
        result = self.run_apply(job)
        self.assertTrue(result['results'][0]['removed'], result)
        self.assertFalse(child.exists())

    def test_unknown_missing_workspace_closes_without_claiming_other_checkouts(self):
        unrelated = self.child('unrelated')
        lineage.register(unrelated, task_ids=['task-2'], inherit_session=False)
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        (self.cm / 'worktree-lineage' / (self.parent['id'] + '.json')).unlink()
        self.context.workspaces = {}
        job = self.workspace_preview()
        self.assertEqual(job['root_task_ids'], [])
        self.assertEqual(job['candidates'], [])
        self.assertEqual(self.run_apply(job)['phase'], 'complete')
        self.assertTrue(unrelated.exists())

    def test_missing_checkout_during_apply_is_a_noop_without_weakening_reused_path_guard(self):
        job = self.workspace_preview()
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        result = self.run_apply(job)
        self.assertTrue(result['results'][0]['already_absent'])
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('already absent 1; retained 0', result['message'])
        self.git(self.repo, 'worktree', 'add', str(self.worktree), 'parent')
        lineage.register(self.worktree, task_ids=['new-owner'], inherit_session=False)
        result = self.run_apply(job)
        self.assertTrue(self.worktree.exists())
        self.assertFalse(result['results'][0]['already_absent'])
        self.assertIn('identity changed', result['results'][0]['message'])

    def test_checkout_recreated_after_missing_preview_is_outside_approved_candidates(self):
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        job = self.workspace_preview()
        self.git(self.repo, 'worktree', 'add', str(self.worktree), 'parent')
        lineage.register(self.worktree, task_ids=['new-owner'], inherit_session=False)
        self.run_apply(job)
        self.assertTrue(self.worktree.exists())

    def test_missing_root_does_not_bypass_active_descendant_protection(self):
        child = self.child('live-child')
        lineage.register(child, self.worktree, inherit_session=False)
        self.context.live_paths = {child}
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        job = self.workspace_preview()
        self.assertEqual(job['candidates'][0]['reason'], 'live_session')
        result = self.run_apply(job)
        self.assertFalse(result['results'][0]['removed'])
        self.assertTrue(child.exists())

    def test_invalid_existing_checkout_and_dangling_symlink_are_not_absent(self):
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        self.worktree.symlink_to(self.root / 'nonexistent')
        with self.assertRaisesRegex(ValueError, 'symlink'):
            self.workspace_preview()
        self.worktree.unlink()
        self.worktree.mkdir()
        with self.assertRaises(subprocess.CalledProcessError):
            self.workspace_preview()

    def test_request_ids_cannot_escape_job_directory(self):
        with self.assertRaises(ValueError):
            cleanup.request({'action': 'status', 'id': '../daemon-sessions'})

    def test_creation_links_are_not_inferred_from_branch_ancestry(self):
        child = self.child('unattributed')
        with patch.object(cleanup, 'base_context', return_value=self.context):
            records, _ = cleanup.inventory(self.context, self.worktree)
        record = next(row for row in records.values() if row['path'] == str(child))
        self.assertEqual(record['parents'], [])
        self.assertEqual(record['task_ids'], [])
        self.assertNotIn(record['id'], {r['id'] for r in cleanup.selected_records(records, {'task-1'}, self.parent)})

    def test_ownership_changed_during_wip_preservation_prevents_removal(self):
        original = reaper.preserve_dirty_worktree
        def change_owner(*args):
            result = original(*args)
            lineage.register(self.worktree, task_ids=['another-task'], inherit_session=False)
            return result
        with patch.object(reaper, 'preserve_dirty_worktree', side_effect=change_owner):
            result = self.run_apply(self.job())
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('cleanup_scope_changed', result['results'][0]['message'])
        self.assertTrue(self.worktree.exists())

    def test_nested_unrelated_repository_created_during_archive_is_retained(self):
        original = reaper.archive_ignored_paths
        def add_checkout(*args):
            result = original(*args)
            nested = self.worktree / 'data/nested'
            nested.mkdir(parents=True)
            self.git(nested, 'init')
            return result
        with patch.object(reaper, 'archive_ignored_paths', side_effect=add_checkout):
            result = self.run_apply(self.job())
        self.assertFalse(result['results'][0]['removed'])
        self.assertTrue((self.worktree / 'data/nested/.git').exists())

    def test_files_created_after_preservation_are_not_discarded(self):
        original = reaper.archive_ignored_paths
        for ignored in (False, True):
            with self.subTest(ignored=ignored):
                late = self.worktree / ('data/late.txt' if ignored else 'late.txt')
                def add_file(*args):
                    result = original(*args)
                    late.parent.mkdir(exist_ok=True)
                    late.write_text('late important work')
                    return result
                with patch.object(reaper, 'archive_ignored_paths', side_effect=add_file):
                    result = self.run_apply(self.job())
                self.assertFalse(result['results'][0]['removed'])
                self.assertEqual(late.read_text(), 'late important work')
                late.unlink()

    def test_reparented_cm_child_and_pinned_ancestor_protect_raw_descendants(self):
        child = self.child('child')
        row = lineage.register(child, self.worktree, task_ids=['child-task'], inherit_session=False)
        self.context.tasks['child-task'] = reaper.TaskFacts('child-task', 'done', 'oneshot', None, None, None, 'different-parent')
        job = self.job([row])
        job['family'].append('child-task')
        result = self.run_apply(job)
        self.assertIn('shared with another task', result['results'][0]['message'])
        self.context.tasks['child-task'] = dataclasses.replace(self.context.tasks['child-task'], parent_task_id='task-1')
        self.context.workspaces[self.worktree].pinned = True
        result = self.run_apply(job)
        self.assertIn('pinned_workspace', result['results'][0]['message'])
        self.assertTrue(child.exists())

    def test_deleted_parent_keeps_descendant_lineage_without_claiming_reused_path(self):
        child = self.child('child')
        row = lineage.register(child, self.worktree, inherit_session=False)
        self.git(self.repo, 'worktree', 'remove', str(self.worktree))
        self.git(self.repo, 'worktree', 'add', str(self.worktree), 'parent')
        lineage.register(self.worktree, task_ids=['unrelated'], inherit_session=False)
        rows = cleanup.selected_records(lineage.records(), {'task-1'}, None)
        self.assertEqual([r['id'] for r in rows], [row['id']])
        facts = cleanup.scope_facts(self.context, row, {'task-1'}, 'task-1')
        self.assertEqual(facts.task_ids, {'task-1'})

    def test_lineage_prune_drops_only_old_unreachable_records_of_gone_checkouts(self):
        directory = self.cm / 'worktree-lineage'
        kept_child = lineage.register(self.child('kept-child'), self.worktree, inherit_session=False)
        leaf_path = self.child('gone-leaf')
        leaf = lineage.register(leaf_path, self.worktree, inherit_session=False)
        middle_path = self.child('gone-middle')
        middle = lineage.register(middle_path, self.worktree, inherit_session=False)
        grandchild = lineage.register(self.child('grandchild', middle_path), middle_path, inherit_session=False)
        moved_path = self.child('moved')
        moved = lineage.register(moved_path, self.worktree, inherit_session=False)
        recent_path = self.child('gone-recent')
        recent = lineage.register(recent_path, self.worktree, inherit_session=False)
        for path in (leaf_path, middle_path, recent_path):
            self.git(self.repo, 'worktree', 'remove', str(path))
        self.git(self.repo, 'worktree', 'move', str(moved_path), str(self.root / 'moved-elsewhere'))
        orphan_lock = directory / (str(uuid.uuid4()) + '.lock')
        orphan_lock.touch()
        hook_lock = directory / 'hook-0123.lock'
        hook_lock.touch()
        old = time.time() - 40 * 86400
        for path in directory.iterdir():
            if path.name != recent['id'] + '.json':
                os.utime(path, (old, old))

        before = sorted(p.name for p in directory.iterdir())
        dry = lineage.prune(14)
        self.assertEqual(sorted(p.name for p in directory.iterdir()), before)
        self.assertEqual((dry['live'], dry['ancestors_kept'], dry['stamped_kept'], dry['recent_kept']), (3, 1, 1, 1))
        self.assertEqual((dry['removed'], dry['orphan_locks_removed']), (1, 1))

        self.assertEqual(lineage.prune(14, apply=True)['removed'], 1)
        self.assertFalse((directory / (leaf['id'] + '.json')).exists())
        self.assertFalse((directory / (leaf['id'] + '.lock')).exists())
        self.assertFalse(orphan_lock.exists())
        self.assertTrue(hook_lock.exists())
        for row in (self.parent, kept_child, middle, grandchild, moved, recent):
            self.assertTrue((directory / (row['id'] + '.json')).exists(), row['path'])
        # The surviving descendant still inherits its removed parent's owners.
        facts = cleanup.scope_facts(self.context, lineage.records()[grandchild['id']], {'task-1'}, 'task-1')
        self.assertEqual(facts.task_ids, {'task-1'})
        self.assertEqual(lineage.prune(14, apply=True)['removed'], 0)

    def test_symlink_checkout_is_rejected(self):
        link = self.root / 'alias'
        link.symlink_to(self.worktree)
        with self.assertRaisesRegex(ValueError, 'symlink'):
            lineage.checkout(link)

    def test_session_task_is_precise_and_git_cwd_and_session_parent_are_both_recorded(self):
        lineage.atomic_json(self.cm / 'daemon-sessions.json', {
            'workspaces': {'ws': {'id': 'ws', 'worktree_path': str(self.worktree),
                                  'sessions': [{'session_uid': 'session-1', 'task_id': 'task-1'}]}},
            'bindings': {'task-1': 'ws', 'other-task': 'ws'}})
        child = self.child('from-primary', self.repo)
        with patch.dict(os.environ, {'GIT_DIR': str(self.repo / '.git')}):
            row = lineage.register(child, self.repo, session_uid='session-1')
        self.assertEqual(row['task_ids'], ['task-1'])
        self.assertIn(self.parent['id'], row['parents'])
        self.assertIn(lineage.checkout(self.repo)['id'], row['parents'])

    def test_nonterminal_task_after_failed_close_is_not_removed(self):
        self.context.tasks['task-1'] = dataclasses.replace(self.context.tasks['task-1'], status='running')
        with patch.object(cleanup.time, 'monotonic', side_effect=[0, 31]):
            result = self.run_apply(self.job())
        self.assertFalse(result['results'][0]['removed'])
        self.assertIn('task_not_terminal', result['results'][0]['message'])

    def test_versioned_apply_during_scan_requires_a_completed_preview(self):
        job = self.job()
        job.update(phase='scanning', worktree_path=str(self.worktree))
        cleanup.write_job(job)
        with patch.object(cleanup, 'spawn') as spawn:
            with cleanup.worker_lock(job['id']):
                with self.assertRaisesRegex(ValueError, 'preview is not ready'):
                    cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2})
        spawn.assert_not_called()
        with patch.object(cleanup, 'base_context', return_value=self.context), \
                patch.object(cleanup, 'family_sessions', return_value=[]), \
                patch.object(reaper, 'refresh_dynamic_state'), \
                patch.object(reaper, 'process_references', return_value={}):
            cleanup.worker(job['id'])
        done = cleanup.read_job(job['id'])
        self.assertEqual(done['phase'], 'preview')
        self.assertTrue(self.worktree.exists())

    def test_preview_ignores_legacy_apply_requested_during_scan(self):
        job = self.job()
        job.update(phase='scanning', worktree_path=str(self.worktree))
        cleanup.write_job(job)
        in_memory = dict(job)  # the worker's copy, read before the request
        job['apply_requested'] = True
        cleanup.write_job(job)
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'family_sessions', return_value=[]):
            cleanup.preview(in_memory)
        saved = cleanup.read_job(job['id'])
        self.assertEqual(saved['phase'], 'preview')
        self.assertNotIn('apply_requested', saved)
        self.assertTrue(saved['candidates'])

    def test_fast_git_reads_match_git_for_linked_primary_and_detached_checkouts(self):
        detached = self.root / 'detached'
        self.git(self.repo, 'worktree', 'add', '--detach', str(detached))
        for path in (self.repo, self.worktree, detached):
            self.assertIsNotNone(lineage.git_dirs(path))
            common = str(Path(self.git(path, 'rev-parse', '--path-format=absolute', '--git-common-dir')).resolve())
            self.assertEqual(lineage.common_dir(path), common, path)
            self.assertEqual(lineage.current_branch(path), self.git(path, 'branch', '--show-current'), path)
        self.assertEqual(lineage.current_branch(detached), '')
        # Anything unusual falls back to Git.
        odd = self.base / 'odd'
        odd.mkdir()
        (odd / '.git').write_text('not a gitdir line\n')
        self.assertIsNone(lineage.git_dirs(odd))

    def test_inventory_skips_up_to_date_checkouts_without_running_git(self):
        with patch.object(cleanup, 'base_context', return_value=self.context):
            cleanup.inventory(self.context)  # first pass registers what is new
            calls = []
            real = lineage.git
            with patch.object(lineage, 'git', side_effect=lambda *a: calls.append(a[1:]) or real(*a)):
                records, warnings = cleanup.inventory(self.context)
        self.assertEqual(warnings, [])
        self.assertIn(self.parent['id'], records)
        # Only the once-per-repository calls remain (worktree list, hook
        # check); no per-checkout identity, branch or remote lookups.
        per_checkout = [c for c in calls if '--absolute-git-dir' in c or c[:1] == ('branch',)
                        or c[:2] == ('remote', 'get-url')]
        self.assertEqual(per_checkout, [], f'per-checkout Git calls: {calls}')
        # A new owner found for a checkout still re-registers it.
        ctx = dataclasses.replace(self.context, workspaces={self.worktree: reaper.WorkspaceFacts(task_ids={'task-1', 'task-9'})})
        records, _ = cleanup.inventory(ctx)
        self.assertIn('task-9', records[self.parent['id']]['task_ids'])

    def test_preview_retry_and_worker_resume_are_idempotent(self):
        job = self.job()
        job.update(phase='scanning', worktree_path=str(self.worktree), mark_done=True)
        cleanup.write_job(job)
        with patch.object(cleanup, 'spawn') as spawn:
            with cleanup.worker_lock(job['id']):
                result = cleanup.request({'action': 'preview', 'id': job['id'], 'task_id': 'task-1', 'worktree_path': str(self.worktree), 'confirmation_version': 2, 'mark_done': True})
        self.assertEqual(result['id'], job['id'])
        spawn.assert_not_called()
        with patch.object(cleanup, 'base_context', return_value=self.context), patch.object(cleanup, 'family_sessions', return_value=[]), patch.object(reaper, 'refresh_dynamic_state'), patch.object(reaper, 'process_references', return_value={}):
            cleanup.worker(job['id'])
            with patch.object(cleanup, 'spawn'):
                cleanup.request({'action': 'apply', 'id': job['id'], 'confirmation_version': 2})
            cleanup.worker(job['id'])
            before = cleanup.read_job(job['id'])
            cleanup.worker(job['id'])
            self.assertEqual(cleanup.read_job(job['id']), before)
        self.assertTrue(before['results'][0]['removed'])


if __name__ == '__main__':
    unittest.main()
