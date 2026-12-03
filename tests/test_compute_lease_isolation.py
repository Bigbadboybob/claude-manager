"""Opt-in root namespace proof. Run only in a booked lane's cgroup.

CM_LEASE_NAMESPACE_TESTS=1 requires root and working unshare/setpriv; failures
are failures, not skipped capability checks. No installed config is modified.
All signals address disposable children or run inside the verified namespace.
"""
import importlib.machinery
import importlib.util
import os
from pathlib import Path
import pwd
import re
import select
import signal
import subprocess
import time
import uuid

import pytest

loader = importlib.machinery.SourceFileLoader('cm_lease_isolation', 'scripts/cm-lease')
spec = importlib.util.spec_from_loader(loader.name, loader)
node = importlib.util.module_from_spec(spec)
loader.exec_module(node)

pytestmark = pytest.mark.skipif(os.environ.get('CM_LEASE_NAMESPACE_TESTS') != '1',
                                reason='explicit root booked-lane namespace proof required')


@pytest.fixture
def work(tmp_path):
    assert os.geteuid() == 0, 'namespace proof requires root in the booked lease cgroup'
    assert 'cmlease-' in Path('/proc/self/cgroup').read_text(), 'booked lease cgroup required'
    user = pwd.getpwnam(os.environ['CM_LEASE_TEST_USER'])
    assert user.pw_uid == 65534 and user.pw_name == 'nobody', 'agreed unused test identity required'
    assert all(account.pw_uid != user.pw_uid for account in pwd.getpwall() if account.pw_name == 'cmlease')
    for entry in Path('/proc').iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            fields = dict(line.split(':', 1) for line in (entry / 'status').read_text().splitlines() if ':' in line)
            assert user.pw_uid not in map(int, fields['Uid'].split()), 'test UID already owns a process'
        except FileNotFoundError:
            pass
    # Only this harness's explicit disposable /tmp subtree may change mode.
    # Never chmod arbitrary ancestors of pytest's selected temp directory.
    scratch = Path(os.environ['CM_LEASE_ISOLATION_SCRATCH'])
    assert scratch.parent == Path('/tmp') and scratch.name.startswith('cm-resources-isolation-')
    assert tmp_path.is_relative_to(scratch)
    for parent in (tmp_path, *tmp_path.parents):
        parent.chmod(0o755)
        if parent == scratch:
            break
    os.chown(tmp_path, user.pw_uid, user.pw_gid)
    (tmp_path / 'OWNER.md').write_text('session: CM-Resources\ncreated: 2026-12-03\npurpose: disposable namespace proof\nkeep: none\ndelete-after: test\n')
    return tmp_path


def launch(work, code, *args):
    argv = node.isolated_run_command({'process_isolation': 'pid'}, os.environ['CM_LEASE_TEST_USER'], work,
                                    ['/usr/bin/python3', '-I', '-c', code, *map(str, args)])
    return subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True)


def ready(process):
    assert select.select([process.stdout], [], [], 15)[0], 'namespace child did not become ready'
    line = process.stdout.readline().strip()
    assert line == 'READY', (line, process.communicate(timeout=5))


def stop(process):
    if process.poll() is None:
        # SIGKILL to this exact unshare parent activates --kill-child=KILL.
        process.kill()
    process.communicate(timeout=10)


def descendants(pid):
    found = []
    try:
        children = Path(f'/proc/{pid}/task/{pid}/children').read_text().split()
    except FileNotFoundError:
        return found
    for child in children:
        found.append(int(child))
        found.extend(descendants(int(child)))
    return found


def assert_dead(pids):
    deadline = time.monotonic() + 5
    while True:
        alive = []
        for pid in pids:
            try:
                if Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0] != 'Z':
                    alive.append(pid)
            except FileNotFoundError:
                pass
        if not alive or time.monotonic() >= deadline:
            assert not alive, alive
            return
        time.sleep(.02)


def test_same_uid_pkill_kill_all_and_explicit_host_pid_cannot_reach_other_run(work):
    suffix = uuid.uuid4().hex
    b = launch(work, "import sys,time; print('READY',flush=True); time.sleep(120)", 'pytest-' + suffix)
    try:
        ready(b)
        host_pids = [b.pid, *descendants(b.pid)]
        assert host_pids and all(pid > 100 for pid in host_pids)
        code = r"""import os,pathlib,signal,subprocess,sys
status = pathlib.Path('/proc/self/status').read_text()
fields = dict(line.split(':',1) for line in status.splitlines() if ':' in line)
assert fields['NoNewPrivs'].strip() == '1'
for key in ('CapInh','CapPrm','CapEff','CapBnd','CapAmb'): assert int(fields[key].strip(),16) == 0
assert os.getpid() < 100 and len(fields['NSpid'].split()) == 1
def boundary():
    assert os.getuid() == int(sys.argv[3]) and os.getuid() != 0
    assert os.readlink('/proc/self/ns/pid') != sys.argv[2]
    assert len([p for p in pathlib.Path('/proc').iterdir() if p.name.isdecimal()]) < 32
for host in map(int,sys.argv[4:]):
    assert not pathlib.Path('/proc',str(host)).exists()
    boundary()
    try: os.kill(host,signal.SIGTERM)
    except ProcessLookupError: pass
    else: raise AssertionError('host PID was addressable')
marker = 'py' + 'test-' + sys.argv[1]
victim = subprocess.Popen(['/usr/bin/python3','-I','-c',"import time; print('READY',flush=True); time.sleep(120)",marker],stdout=subprocess.PIPE,text=True)
assert victim.stdout.readline().strip() == 'READY'
boundary()
assert subprocess.run(['/usr/bin/pkill','-u',str(os.getuid()),'-f','pytes[t]-'+sys.argv[1]]).returncode == 0
assert victim.wait(timeout=5) == -signal.SIGTERM
victim = subprocess.Popen(['/bin/sleep','120'])
boundary()
os.kill(-1,signal.SIGTERM)
assert victim.wait(timeout=5) == -signal.SIGTERM
print('PASS',flush=True)
"""
        a = launch(work, code, suffix, os.readlink('/proc/self/ns/pid'),
                   pwd.getpwnam(os.environ['CM_LEASE_TEST_USER']).pw_uid, *host_pids)
        try:
            out, err = a.communicate(timeout=20)
            assert a.returncode == 0, (out, err)
            assert out.strip() == 'PASS'
            assert b.poll() is None
            assert not set(host_pids) & set(descendants(a.pid))
        finally:
            stop(a)
    finally:
        stop(b)
    assert_dead(host_pids)


def test_pid1_exit_kills_background_and_preserves_main_exit(work):
    process = launch(work, "import subprocess,sys; subprocess.Popen(['/bin/sleep','120']); print('READY',flush=True); input(); sys.exit(7)")
    try:
        ready(process)
        children = descendants(process.pid)
        assert len(children) >= 3  # namespace init, main, background
        process.stdin.write('end\n')
        process.stdin.flush()
        out, err = process.communicate(timeout=15)
        assert process.returncode == 7, (out, err)
        assert_dead(children)
    finally:
        stop(process)


def test_pid1_forwards_term_and_preserves_handler_exit(work):
    process = launch(work, "import signal,sys,time; signal.signal(signal.SIGTERM,lambda *a:sys.exit(42)); print('READY',flush=True); time.sleep(120)")
    try:
        ready(process)
        children = descendants(process.pid)
        init = int(Path(f'/proc/{process.pid}/task/{process.pid}/children').read_text().split()[0])
        os.kill(init, signal.SIGTERM)
        out, err = process.communicate(timeout=15)
        assert process.returncode == 42, (out, err)
        assert_dead(children)
    finally:
        stop(process)


def test_pid1_reaps_orphaned_children(work):
    process = launch(work, r"""import pathlib,subprocess,time
parent = subprocess.Popen(['/bin/sh','-c','sleep .1 >/dev/null 2>&1 & echo $!'],stdout=subprocess.PIPE,text=True)
orphan = int(parent.communicate(timeout=5)[0].strip())
deadline = time.monotonic()+5
while pathlib.Path('/proc',str(orphan)).exists() and time.monotonic()<deadline: time.sleep(.02)
assert not pathlib.Path('/proc',str(orphan)).exists(), 'PID1 left a zombie'
""")
    try:
        out, err = process.communicate(timeout=15)
        assert process.returncode == 0, (out, err)
    finally:
        stop(process)


def test_operator_scope_stop_still_reaches_namespace_and_background(work):
    lease_slice = re.search(r'cmlease-[0-9a-f]{32}\.slice', Path('/proc/self/cgroup').read_text()).group()
    scope = 'cmlease-isolation-test-' + uuid.uuid4().hex + '.scope'
    command = node.isolated_run_command({'process_isolation': 'pid'}, os.environ['CM_LEASE_TEST_USER'], work,
        ['/usr/bin/python3', '-I', '-c', "import subprocess,time; subprocess.Popen(['/bin/sleep','120']); print('READY',flush=True); time.sleep(120)"])
    process = subprocess.Popen(['/usr/bin/systemd-run', '--quiet', '--scope', '--unit=' + scope,
        '--slice=' + lease_slice, '--property=CollectMode=inactive-or-failed', '--', *command],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        ready(process)
        children = descendants(process.pid)
        cgroup = subprocess.run(['/usr/bin/systemctl', 'show', scope, '--property=ControlGroup', '--value'],
                                check=True, text=True, capture_output=True).stdout.strip()
        assert lease_slice in cgroup
        assert children
        subprocess.run(['/usr/bin/systemctl', 'stop', scope], check=True, timeout=30)
        process.communicate(timeout=15)
        assert process.returncode != 0
        assert_dead(children)
    finally:
        subprocess.run(['/usr/bin/systemctl', 'stop', scope], timeout=30, capture_output=True)
        stop(process)
