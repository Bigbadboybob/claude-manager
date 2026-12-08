"""Destructive integration proof for the dedicated EP-approved disposable VM.

Run only on the two EP-approved disposable VMs, as root, with CM_UNIT_P15_VM
set to the exact hostname. Creates exact-name disposable users, slices, mounts
and files; never uses the installed node config or another user's files.
"""
import fcntl
import importlib.machinery
import importlib.util
import json
import os
import pwd
import signal
import socket
import subprocess
import tempfile
import time
import unittest
import uuid
from pathlib import Path
from types import SimpleNamespace

# Run the script's own `if __name__ == '__main__':` block in the patched module
# namespace, so main-path subprocess tests see production exit codes and
# refusal output (Refused -> exit 3 + JSON error) rather than a raw traceback.
PRODUCTION_ENTRY = '''src=open(loader.path).read()
n.__dict__['__name__']='__main__'
exec(compile(src[src.index("\\nif __name__ == '__main__':"):], loader.path, 'exec'), n.__dict__)
'''

ALLOWED_HOSTS = {'cm-lease-unittest-1206', 'cm-lease-unittest2204-1206'}
ROOT = Path(__file__).resolve().parents[1]
loader = importlib.machinery.SourceFileLoader('cm_lease_p15_root', str(ROOT / 'scripts/cm-lease'))
spec = importlib.util.spec_from_loader(loader.name, loader)
node = importlib.util.module_from_spec(spec)
loader.exec_module(node)


def cmd(*args, check=True):
    return subprocess.run(args, check=check, text=True, capture_output=True, timeout=45)


def stop_group(process):
    if process and process.poll() is None:
        try: os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError: pass
        process.wait(timeout=10)


def authorized_host():
    hostname = socket.gethostname()
    return os.geteuid() == 0 and hostname in ALLOWED_HOSTS and os.environ.get('CM_UNIT_P15_VM') == hostname


@unittest.skipUnless(authorized_host(),
                     'requires explicit root disposable-VM integration authorization')
class DisposableNode(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not authorized_host():
            raise RuntimeError('root, exact disposable VM hostname and explicit CM_UNIT_P15_VM are required')
        cls.base = Path(tempfile.mkdtemp(prefix='cm-unit-p15-', dir='/var/lib'))
        cls.base.chmod(0o711)
        (cls.base / 'OWNER.md').write_text('session: UnitLease-Node integration\ncreated: 2026-12-06\n'
            'purpose: disposable root sandbox proof\nkeep: none\ndelete-after: integration tests\n')
        cls.user = 'cmt' + uuid.uuid4().hex[:10]
        cls.home = cls.base / 'home'
        cls.out = cls.base / 'out'
        cls.workroot = cls.base / 'work'
        cls.states = cls.base / 'state'
        cls.unitstate = Path('/run') / ('cm-unit-p15-' + uuid.uuid4().hex)
        cls.readerstate = Path('/run') / ('cm-unit-p15-readers-' + uuid.uuid4().hex)
        cls.units = []
        cls.user_units = []
        cls.created_user = False
        cls.admin = None
        cls.unit_peer = None
        cls.fake_lxd = None
        cls.made_lxd_dir = False
        cls.addClassCleanup(cls.cleanup_all)
        try:
            pwd.getpwnam(cls.user)
        except KeyError:
            pass
        else:
            raise RuntimeError('fixture user unexpectedly exists')
        cmd('/usr/sbin/useradd', '--system', '--user-group', '--no-create-home',
            '--home-dir', str(cls.home), '--shell', '/usr/sbin/nologin', cls.user)
        cls.created_user = True
        cls.account = pwd.getpwnam(cls.user)
        cls.home.mkdir(mode=0o700); os.chown(cls.home, cls.account.pw_uid, cls.account.pw_gid)
        cls.out.mkdir(mode=0o700); os.chown(cls.out, cls.account.pw_uid, cls.account.pw_gid)
        cls.workroot.mkdir(mode=0o711)
        cls.states.mkdir(mode=0o700)
        (cls.base / 'cleanup').mkdir(mode=0o700)
        cls.trap = cls.base / 'outside-marker'
        cls.trap.write_text('outside must stay unchanged\n'); cls.trap.chmod(0o666)
        cls.credential_root = cls.base / 'credentials'
        cls.credential_root.mkdir(mode=0o700)
        cls.credential = cls.credential_root / 'dummy.env'
        cls.credential.write_text('DUMMY_FIXTURE=not-a-secret\n'); cls.credential.chmod(0o600)
        cls.lease_user = pwd.getpwnam('cmlease')
        node.STATE = cls.states
        node.UNIT_STATE = cls.unitstate
        node.READER_STATE = cls.readerstate
        node.CLEANUP_STATE = cls.base / 'cleanup'
        node.LOG = cls.base / 'audit.log'
        node.CREDENTIAL_ROOT = cls.credential_root
        cls.cfg = {'user': 'cmlease', 'workdir_root': str(cls.workroot),
                   'max_duration_seconds': 3600, 'max_slots': 4, 'cpus_per_slot': 1,
                   'mem_gb_per_slot': 2, 'unit': {'user': cls.user,
                   'credentials': {'dummy': str(cls.credential)}, 'output_roots': [str(cls.out)]}}
        # The outside process is ours and is the only lucas process we signal.
        pwd.getpwnam('lucas')
        admin = pwd.getpwnam('lucas')
        cls.admin = subprocess.Popen(['/usr/bin/setpriv', '--reuid=' + str(admin.pw_uid),
                                      '--regid=' + str(admin.pw_gid), '--clear-groups', '--', '/bin/sleep', '600'],
                                     start_new_session=True, cwd=str(cls.base),
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        cls.unit_peer = subprocess.Popen(['/usr/bin/setpriv', '--reuid=' + str(cls.account.pw_uid),
                                          '--regid=' + str(cls.account.pw_gid), '--clear-groups', '--', '/bin/sleep', '600'],
                                         start_new_session=True, cwd=str(cls.base),
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(.3)
        if cls.admin.poll() is not None or cls.unit_peer.poll() is not None:
            raise RuntimeError('outside process fixture failed to start')
        # Test the real socket when present; otherwise create only our own dummy socket.
        lxd = Path('/var/lib/lxd')
        if not lxd.exists():
            lxd.mkdir(mode=0o755); cls.made_lxd_dir = True
        cls.lxd_path = lxd / 'unix.socket'
        if not os.path.lexists(cls.lxd_path):
            sock = socket.socket(socket.AF_UNIX)
            try:
                sock.bind(str(cls.lxd_path))
            except BaseException:
                sock.close()
                raise
            cls.fake_lxd = sock
            cls.lxd_path.chmod(0o666); cls.fake_lxd.listen(1)

    @classmethod
    def cleanup_all(cls):
        cleanup_failed = False
        for ident in cls.units:
            try:
                stopped = cmd('/usr/bin/systemctl', 'stop', node.unit(ident), check=False)
                if stopped.returncode:
                    raise RuntimeError('slice stop failed: ' + node.unit(ident))
                row = node.load(ident)
                if not row:
                    released = node.load_cleanup(ident)
                    row = released.get('row') if released else None
                if row:
                    node.reset_recorded_units(ident, row)
                    for entry in row.get('units', []):
                        deadline = time.monotonic() + 5
                        while True:
                            state = cmd('/usr/bin/systemctl', 'show', entry['unit'],
                                        '--property=LoadState', '--value').stdout.strip()
                            if state == 'not-found': break
                            if time.monotonic() >= deadline:
                                raise RuntimeError('fixture unit remains loaded: ' + entry['unit'])
                            time.sleep(.1)
                node.clean_unit_scripts(ident)
            except (OSError, node.Refused, RuntimeError, subprocess.SubprocessError) as exc:
                cleanup_failed = True
                print('cleanup mount failed:', exc, flush=True)
        stop_group(cls.admin)
        stop_group(cls.unit_peer)
        for service in cls.user_units:
            runtime = '/run/user/' + str(cls.account.pw_uid)
            cmd('/usr/bin/env', 'XDG_RUNTIME_DIR=' + runtime,
                'DBUS_SESSION_BUS_ADDRESS=unix:path=' + runtime + '/bus',
                '/usr/sbin/runuser', '-p', '-u', cls.user, '--', '/usr/bin/systemctl', '--user',
                'stop', service, check=False)
        if cls.fake_lxd:
            cls.fake_lxd.close()
            cls.lxd_path.unlink(missing_ok=True)
        if cls.made_lxd_dir:
            cls.lxd_path.parent.rmdir()
        if cls.created_user:
            cmd('/usr/sbin/userdel', cls.user, check=False)
        if cls.unitstate.exists():
            try: cls.unitstate.rmdir()
            except OSError as exc: print('unit state retained:', exc, flush=True)
        if cls.readerstate.exists():
            # The lock file persists by design (B5); slot markers must not.
            (cls.readerstate / ".lock").unlink(missing_ok=True)
            leftovers = list(cls.readerstate.iterdir())
            if leftovers:
                cleanup_failed = True
                print('reader state retained:', leftovers, flush=True)
            if not leftovers:
                cls.readerstate.rmdir()
        # The exact self-created subtree is never under another user's home.
        import shutil
        if not cleanup_failed and cls.base.parent == Path('/var/lib') and cls.base.name.startswith('cm-unit-p15-'):
            shutil.rmtree(cls.base)
        if cleanup_failed:
            raise RuntimeError('mount cleanup incomplete; fixture retained at ' + str(cls.base))

    def new_lease(self, lifetime):
        ident = str(uuid.uuid4())
        name = node.unit(ident)
        details = cmd('/usr/bin/systemctl', 'show', name, '--property=ActiveState',
                      '--property=ControlGroup', '--no-pager').stdout
        values = dict(line.split('=', 1) for line in details.splitlines() if '=' in line)
        self.assertEqual(values.get('ActiveState'), 'inactive')
        self.assertEqual(values.get('ControlGroup'), '')
        self.assertFalse(node.record_path(ident).exists())
        self.units.append(ident)
        cmd('/usr/bin/systemctl', 'start', name)
        cpus = sorted(os.sched_getaffinity(0))[:2]
        self.assertTrue(cpus)
        pin = ','.join(map(str, cpus))
        cmd('/usr/bin/systemctl', 'set-property', '--runtime', name, 'MemoryMax=2G', 'AllowedCPUs=' + pin)
        work = self.workroot / ident
        work.mkdir(mode=0o700); os.chown(work, self.lease_user.pw_uid, self.lease_user.pw_gid)
        row = {'lease_id': ident, 'configured': True, 'expires': int(time.time()) + lifetime,
               'workdir': str(work), 'user': 'cmlease', 'owner': 'agent:test', 'pin': pin,
               'mem_gb': 2, 'slots': 1, 'slice': name, 'owner_marker': None}
        node.save(ident, row)
        return ident, work, row, cpus

    def start(self, lifetime, label, race=False, foreign=None, stdout_override=None, network=None):
        ident, work, row, cpus = self.new_lease(lifetime)
        rundir = self.out / (label + '-' + ident)
        stdout = Path(stdout_override) if stdout_override else self.out / (label + '-' + ident + '.out')
        stderr = self.out / (label + '-' + ident + '.err')
        source = work / 'start.py'
        outside_unit = 'cm-unit-p15-' + uuid.UUID(ident).hex + '.service'
        self.user_units.append(outside_unit)
        source.write_text('''#!/usr/bin/python3
import errno, json, os, signal, socket, subprocess, time
from pathlib import Path
trap = %r
other = %r
peer = %r
runtime = %r
lxd = %r
lxd_identity = %r
outside_unit = %r
foreign = %r
result = {}
status = Path('/proc/self/status').read_text()
result['status'] = {line.split(':',1)[0]: line.split(':',1)[1].strip() for line in status.splitlines() if ':' in line}
result['cpus'] = sorted(os.sched_getaffinity(0))
def denied_state(exc):
    if exc.errno in (errno.ENOENT, errno.ENOTDIR): return 'absent'
    if exc.errno in (errno.EACCES, errno.EPERM, errno.EROFS): return 'denied'
    return 'unexpected:' + repr(exc)
group = Path('/sys/fs/cgroup' + next(line.split(':', 2)[2] for line in Path('/proc/self/cgroup').read_text().splitlines() if line.startswith('0::')))
child_group = group / 'cm-p15-proof'
try:
    child_group.mkdir()
    (child_group / 'cgroup.procs').write_text(str(os.getpid()))
    (group / 'cgroup.subtree_control').write_text('+memory')
    (child_group / 'memory.max').write_text('max')
    result['memory_delegate'] = 'ok'
except OSError as exc: result['memory_delegate'] = repr(exc)
finally:
    try: (group / 'cgroup.subtree_control').write_text('-memory')
    except OSError: pass
    try: (group / 'cgroup.procs').write_text(str(os.getpid()))
    except OSError: pass
    try: child_group.rmdir()
    except OSError: pass
try:
    sudo_rc = subprocess.run(['/usr/bin/sudo','-n','/usr/bin/true'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2).returncode
    result['sudo_state'] = 'denied' if sudo_rc != 0 else 'present'
except PermissionError: result['sudo_state'] = 'denied'
except (OSError, subprocess.TimeoutExpired) as exc: result['sudo_state'] = 'unexpected:' + repr(exc)
result['env_unset'] = all(k not in os.environ for k in ('XDG_RUNTIME_DIR','DBUS_SESSION_BUS_ADDRESS'))
try: os.stat(runtime); result['runtime_state'] = 'present'
except OSError as exc: result['runtime_state'] = denied_state(exc)
try:
    env = dict(os.environ, XDG_RUNTIME_DIR=runtime, DBUS_SESSION_BUS_ADDRESS='unix:path=' + runtime + '/bus')
    result['user_manager_state'] = 'denied' if subprocess.run(['/usr/bin/systemd-run', '--user', '--unit=' + outside_unit,
                                                      '/bin/sleep', '600'], env=env, stdout=subprocess.DEVNULL,
                                                     stderr=subprocess.DEVNULL, timeout=2).returncode != 0 else 'present'
except PermissionError: result['user_manager_state'] = 'denied'
except (OSError, subprocess.TimeoutExpired) as exc: result['user_manager_state'] = 'unexpected:' + repr(exc)
try: os.readlink('/proc/' + str(other) + '/root'); result['proc_state'] = 'present'
except OSError as exc: result['proc_state'] = denied_state(exc)
for link in ('root', 'cwd', 'fd/1'):
    try: os.readlink('/proc/' + str(peer) + '/' + link); result['peer_' + link.replace('/', '_') + '_state'] = 'present'
    except OSError as exc: result['peer_' + link.replace('/', '_') + '_state'] = denied_state(exc)
try:
    s = socket.socket(socket.AF_UNIX); s.settimeout(1); s.connect(lxd); s.close(); result['lxd_connect_state'] = 'present'
except OSError as exc:
    result['lxd_connect_state'] = 'denied' if exc.errno == errno.ENOTSOCK else denied_state(exc)
# /proc/self/net follows this process's network namespace (/sys/class/net follows sysfs's).
result['net_ifaces'] = sorted(line.split(':', 1)[0].strip() for line in
                              Path('/proc/self/net/dev').read_text().splitlines()[2:] if ':' in line)
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM); s.settimeout(1)
    try: s.connect(('192.0.2.1', 9)); result['ip_connect_state'] = 'connected'
    finally: s.close()
except OSError as exc:
    result['ip_connect_state'] = 'unreachable' if exc.errno == errno.ENETUNREACH else 'other:' + type(exc).__name__
try:
    info = os.stat(lxd, follow_symlinks=False)
    result['lxd_path_state'] = 'masked' if [info.st_dev, info.st_ino] != lxd_identity else 'present'
except OSError as exc: result['lxd_path_state'] = denied_state(exc)
def blocked(path):
    try:
        with open(path, 'a') as f: f.write('BAD')
        return 'present'
    except OSError as exc: return denied_state(exc)
result['absolute_write_state'] = blocked(trap)
result['relative_write_state'] = blocked(os.path.relpath(trap, os.getcwd()))
result['output_root_write_state'] = blocked(os.path.join(os.path.dirname(os.getcwd()), 'undeclared'))
result['foreign_write_state'] = blocked(foreign) if foreign else 'absent'
result['cwd'] = os.getcwd()
result['cwd_marker'] = Path('pin-marker').read_text() if Path('pin-marker').exists() else None
signal.signal(signal.SIGTERM, signal.SIG_IGN)
result['child_pid'] = subprocess.Popen(['/bin/sleep', '600']).pid
print(json.dumps(result), flush=True)
while True: time.sleep(1)
''' % (str(self.trap), self.admin.pid, self.unit_peer.pid,
       '/run/user/' + str(self.account.pw_uid), str(self.lxd_path),
       [self.lxd_path.stat().st_dev, self.lxd_path.stat().st_ino], outside_unit, foreign))
        os.chown(source, self.lease_user.pw_uid, self.lease_user.pw_gid)
        import hashlib
        cwd = rundir / 'cwd' if race else rundir
        definition = {'name': label, 'exec_script': {'path': str(source), 'sha256': hashlib.sha256(source.read_bytes()).hexdigest()},
                      'working_directory': str(cwd), 'mkdirs': [str(rundir), str(cwd)] if race else [str(rundir)],
                      'stdout': str(stdout), 'stderr': str(stderr), 'credential': 'dummy',
                      'runtime_max_seconds': 600, 'memory_max_mb': 512, 'allowed_cpus': ','.join(map(str, cpus)),
                      'delegate_memory': True}
        if network is not None:
            definition['network'] = network
        data = json.dumps(definition).encode()
        specfile = work / 'spec.json'; specfile.write_bytes(data)
        os.chown(specfile, self.lease_user.pw_uid, self.lease_user.pw_gid)
        original_mounts = node.create_unit_mounts
        original_run = node.run
        def fixture_run(*args, **kwargs):
            try:
                return original_run(*args, **kwargs)
            except subprocess.CalledProcessError as exc:
                if args and args[0] == '/usr/bin/systemd-run':
                    print('fixture systemd-run stderr:', exc.stderr, flush=True)
                raise
        node.run = fixture_run
        if race:
            def swap_parent(lease, name, fds):
                namespace = Path(node.load(lease)['units'][-1]['namespace'])
                physical_rundir = namespace / rundir.relative_to(self.out)
                physical_cwd = namespace / cwd.relative_to(self.out)
                (physical_cwd / 'pin-marker').write_text('pinned')
                os.chown(physical_cwd / 'pin-marker', self.account.pw_uid, self.account.pw_gid)
                mounts = original_mounts(lease, name, fds)
                physical_rundir.rename(physical_rundir.with_name(physical_rundir.name + '-moved'))
                physical_rundir.mkdir(mode=0o700); os.chown(physical_rundir, self.account.pw_uid, self.account.pw_gid)
                physical_cwd.mkdir(mode=0o700); os.chown(physical_cwd, self.account.pw_uid, self.account.pw_gid)
                (physical_cwd / 'pin-marker').write_text('replacement')
                os.chown(physical_cwd / 'pin-marker', self.account.pw_uid, self.account.pw_gid)
                return mounts
            node.create_unit_mounts = swap_parent
        try:
            result = node.unit_start(SimpleNamespace(lease_id=ident, spec=str(specfile),
                                    spec_sha256=hashlib.sha256(data).hexdigest()), self.cfg)
        except BaseException:
            # Disposable fixture uses only dummy credentials. Preserve unit
            # diagnostics even when cm-lease intentionally redacts failures.
            service = node.service_unit(ident, label)
            status = cmd('/usr/bin/systemctl', 'status', service, '--no-pager', '--full', check=False)
            print('fixture systemctl status:', status.stdout, status.stderr, flush=True)
            logs = cmd('/usr/bin/journalctl', '-u', service, '--no-pager', '-n', '30', check=False)
            print('fixture journal:', logs.stdout, logs.stderr, flush=True)
            raise
        finally:
            node.create_unit_mounts = original_mounts
            node.run = original_run
        return ident, row, cpus, stdout, result

    def wait_output(self, ident, stdout):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            data = node.unit_read(ident, self.cfg, str(stdout))
            if data: return json.loads(data)
            row = node.load(ident)
            state = cmd('/usr/bin/systemctl', 'show', row['units'][0]['unit'],
                        '--property=ActiveState', '--value').stdout.strip()
            if state in ('failed', 'inactive'):
                break
            time.sleep(.1)
        stderr = stdout.with_suffix('.err')
        try:
            error = node.unit_read(ident, self.cfg, str(stderr), max_bytes=8192)
        except (OSError, node.Refused) as exc:
            error = ('stderr unavailable: ' + str(exc)).encode()
        self.fail('service did not emit probe output; fixture stderr: ' + error.decode(errors='replace'))

    def assert_dead(self, pid):
        for _ in range(50):
            try:
                state = Path('/proc', str(pid), 'stat').read_text().rsplit(')', 1)[1].split()[0]
                if state == 'Z': return
            except FileNotFoundError:
                return
            time.sleep(.1)
        self.fail('fixture child is still alive: ' + str(pid))

    def test_denials_limits_and_release(self):
        ident, _row, cpus, stdout, result = self.start(600, 'profile')
        probes = self.wait_output(ident, stdout)
        self.assertTrue(probes['env_unset'])
        for key in ('sudo_state', 'runtime_state', 'user_manager_state', 'proc_state', 'lxd_connect_state',
                    'peer_root_state', 'peer_cwd_state', 'peer_fd_1_state',
                    'absolute_write_state', 'relative_write_state', 'output_root_write_state'):
            self.assertIn(probes[key], ('absent', 'denied'), (key, probes[key]))
        self.assertIn(probes['lxd_path_state'], ('absent', 'denied', 'masked'), probes['lxd_path_state'])
        self.assertEqual(probes['status']['NoNewPrivs'], '1')
        for key in ('CapEff', 'CapBnd', 'CapAmb'):
            self.assertEqual(int(probes['status'][key], 16), 0, key)
        self.assertEqual(probes['cpus'], cpus)
        self.assertEqual(probes['memory_delegate'], 'ok')
        self.assertEqual(self.trap.read_text(), 'outside must stay unchanged\n')
        props = cmd('/usr/bin/systemctl', 'show', result['unit'], '--property=Slice',
                    '--property=MemoryMax', '--property=ControlGroup',
                    '--property=TimeoutStartUSec', '--property=TimeoutStopUSec').stdout
        self.assertIn('Slice=' + node.unit(ident), props)
        self.assertIn('MemoryMax=536870912', props)
        self.assertIn(node.unit(ident), props)
        self.assertIn('TimeoutStartUSec=20s', props)
        self.assertIn('TimeoutStopUSec=10s', props)
        # The response pipe is deliberately left undrained. Writers have a
        # hard deadline and a per-lease/node reader cap, while the node lock
        # remains available during the bounded write.
        physical_stdout = Path(next(tree['physical_path'] for tree in result['output_trees']
                                    if tree['path'] == str(stdout)))
        with physical_stdout.open('ab') as stream: stream.write(b'x' * (1024 * 1024))
        config = self.base / 'read-config.json'
        config.write_text(json.dumps(self.cfg)); config.chmod(0o600)
        old_reader_timeout = node.UNIT_READ_WRITE_TIMEOUT
        node.UNIT_READ_WRITE_TIMEOUT = 2
        code = '''import importlib.machinery,importlib.util,sys
loader=importlib.machinery.SourceFileLoader('n',%r)
spec=importlib.util.spec_from_loader(loader.name,loader); n=importlib.util.module_from_spec(spec); loader.exec_module(n)
n.CONFIG=n.Path(%r); n.STATE=n.Path(%r); n.UNIT_STATE=n.Path(%r); n.READER_STATE=n.Path(%r); n.LOG=n.Path(%r)
n.UNIT_READ_WRITE_TIMEOUT=2
sys.argv=['cm-lease','unit-read','--lease-id',%r,'--path',%r]
''' % (str(ROOT / 'scripts/cm-lease'), str(config), str(self.states), str(node.UNIT_STATE),
       str(node.READER_STATE), str(node.LOG), ident, str(stdout)) + PRODUCTION_ENTRY
        readers = []
        reader = subprocess.Popen(['/usr/bin/python3', '-I', '-c', code], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
        readers.append(reader)
        try:
            time.sleep(1)
            self.assertIsNone(reader.poll(), 'reader must be blocked on its undrained pipe')
            with (self.states / '.lock').open('w') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            readers.extend(subprocess.Popen(['/usr/bin/python3', '-I', '-c', code], stdout=subprocess.PIPE,
                                            stderr=subprocess.PIPE, start_new_session=True) for _ in range(2))
            time.sleep(.5)
            results = []
            for process in readers:
                try:
                    results.append(process.communicate(timeout=5))
                except subprocess.TimeoutExpired:
                    self.fail('undrained unit-read writer exceeded its own deadline')
            self.assertTrue(any(b'concurrent reader cap' in stderr for _stdout, stderr in results))
        finally:
            node.UNIT_READ_WRITE_TIMEOUT = old_reader_timeout
            for process in readers:
                stop_group(process)
                if process.stdout: process.stdout.close()
                if process.stderr: process.stderr.close()
        self.assertFalse(node.reap(self.cfg)['failed'])
        released = node.release(ident, self.cfg)
        self.assertTrue(released['released'])
        self.assert_dead(probes['child_pid'])
        self.assertFalse(node.probe(ident)['exists'])
        self.assertFalse((node.UNIT_STATE / ident).exists())

    def test_term_ignoring_unit_exits_before_expiry(self):
        ident, row, _, stdout, result = self.start(70, 'deadline')
        probes = self.wait_output(ident, stdout)
        deadline = row['expires']
        while time.time() < deadline:
            state = cmd('/usr/bin/systemctl', 'show', result['unit'], '--property=ActiveState', '--value').stdout.strip()
            if state in ('inactive', 'failed'):
                break
            time.sleep(.25)
        else:
            self.fail('TERM-ignoring service outlived lease expiry')
        self.assertLess(time.time(), deadline)
        self.assert_dead(probes['child_pid'])
        self.assertTrue(node.release(ident, self.cfg)['released'])
        self.assertFalse(node.probe(ident)['exists'])

    def test_network_none_unit_has_only_loopback_and_no_ip_route(self):
        ident, _row, _cpus, stdout, result = self.start(600, 'netnone', network='none')
        probes = self.wait_output(ident, stdout)
        self.assertEqual(probes['net_ifaces'], ['lo'])
        self.assertEqual(probes['ip_connect_state'], 'unreachable')
        self.assertEqual(result['network'], 'none')
        self.assertEqual(cmd('/usr/bin/systemctl', 'show', result['unit'], '--property=PrivateNetwork',
                             '--value').stdout.strip(), 'yes')
        self.assertEqual(node.unit_status(ident, self.cfg, 'netnone')['units'][0]['PrivateNetwork'], 'yes')
        self.assertTrue(node.release(ident, self.cfg)['released'])
        # The same probe without the key still sees the host network (today's behaviour).
        ident, _row, _cpus, stdout, result = self.start(600, 'nethost')
        probes = self.wait_output(ident, stdout)
        self.assertNotEqual(probes['net_ifaces'], ['lo'])
        self.assertNotEqual(probes['ip_connect_state'], 'unreachable')
        self.assertEqual(result['network'], 'host')
        self.assertEqual(node.unit_status(ident, self.cfg, 'nethost')['units'][0]['PrivateNetwork'], 'no')
        self.assertTrue(node.release(ident, self.cfg)['released'])

    def test_refused_unit_read_does_not_poison_reap_without_unit_config(self):
        ident, _work, _row, _cpus = self.new_lease(600)
        config = self.base / 'no-unit-config.json'
        no_unit = dict(self.cfg); no_unit.pop('unit')
        config.write_text(json.dumps(no_unit)); config.chmod(0o600)
        code = '''import importlib.machinery,importlib.util,sys
loader=importlib.machinery.SourceFileLoader('n',%r)
spec=importlib.util.spec_from_loader(loader.name,loader); n=importlib.util.module_from_spec(spec); loader.exec_module(n)
n.CONFIG=n.Path(%r); n.STATE=n.Path(%r); n.UNIT_STATE=n.Path(%r); n.READER_STATE=n.Path(%r); n.LOG=n.Path(%r)
sys.argv=['cm-lease','unit-read','--lease-id',%r,'--path','/does/not/exist']
''' % (str(ROOT / 'scripts/cm-lease'), str(config), str(self.states), str(node.UNIT_STATE),
       str(node.READER_STATE), str(node.LOG), ident) + PRODUCTION_ENTRY
        refused = subprocess.run(['/usr/bin/python3', '-I', '-c', code], capture_output=True, text=True, timeout=15)
        self.assertEqual(refused.returncode, 3, refused.stderr)
        self.assertNotIn('Traceback', refused.stderr)
        self.assertTrue(json.loads(refused.stderr.strip().splitlines()[-1])['refused'], refused.stderr)
        self.assertIn('unit class not enabled', refused.stderr)
        self.assertFalse(node.READER_STATE.exists() and any(
            node.READER_SLOT_NAME.fullmatch(p.name) for p in node.READER_STATE.iterdir()))
        self.assertFalse(node.reap(no_unit)['failed'])
        self.assertTrue(node.release(ident, self.cfg)['released'])

    def test_failed_validation_does_not_leak_namespace_or_bypass_cap(self):
        import hashlib
        ident, work, _row, _cpus = self.new_lease(600)
        namespace_root = self.out / uuid.UUID(ident).hex
        try:
            for index in range(3):
                label = 'missing-' + str(index)
                rundir = self.out / (label + '-' + ident)
                spec = {'name': label, 'exec_script': {'path': str(work / (label + '.py')), 'sha256': '0' * 64},
                        'working_directory': str(rundir), 'mkdirs': [str(rundir)],
                        'stdout': str(self.out / (label + '.out')), 'stderr': str(self.out / (label + '.err')),
                        'runtime_max_seconds': 600}
                specfile = work / (label + '.json'); data = json.dumps(spec).encode(); specfile.write_bytes(data)
                os.chown(specfile, self.lease_user.pw_uid, self.lease_user.pw_gid)
                with self.assertRaises(node.Refused):
                    node.unit_start(SimpleNamespace(lease_id=ident, spec=str(specfile),
                                                   spec_sha256=hashlib.sha256(data).hexdigest()), self.cfg)
            self.assertFalse(namespace_root.exists())
        finally:
            self.assertTrue(node.release(ident, self.cfg)['released'])

        old_cap = self.cfg['unit'].get('max_units_per_lease', 4)
        self.cfg['unit']['max_units_per_lease'] = 1
        try:
            ident, _row, _cpus, stdout, _result = self.start(600, 'cap')
            self.wait_output(ident, stdout)
            work = Path(node.load(ident)['workdir'])
            label = 'cap-missing'
            spec = {'name': label, 'exec_script': {'path': str(work / 'cap-missing.py'), 'sha256': '0' * 64},
                    'working_directory': str(self.out / ('cap-missing-' + ident)),
                    'mkdirs': [str(self.out / ('cap-missing-' + ident))],
                    'stdout': str(self.out / 'cap-missing.out'), 'stderr': str(self.out / 'cap-missing.err'),
                    'runtime_max_seconds': 600}
            specfile = work / 'cap-missing.json'; data = json.dumps(spec).encode(); specfile.write_bytes(data)
            os.chown(specfile, self.lease_user.pw_uid, self.lease_user.pw_gid)
            with self.assertRaisesRegex(node.Refused, 'max_units_per_lease'):
                node.unit_start(SimpleNamespace(lease_id=ident, spec=str(specfile),
                                               spec_sha256=hashlib.sha256(data).hexdigest()), self.cfg)
            self.assertEqual(len(list((self.out / uuid.UUID(ident).hex).iterdir())), 1)
            self.assertTrue(node.release(ident, self.cfg)['released'])
        finally:
            self.cfg['unit']['max_units_per_lease'] = old_cap

    def test_output_namespace_isolation_across_leases(self):
        ident_a, _row_a, _cpus_a, stdout_a, result_a = self.start(600, 'isolation-a')
        self.wait_output(ident_a, stdout_a)
        physical_a = Path(next(tree['physical_path'] for tree in result_a['output_trees']
                               if tree['path'] == str(stdout_a)))
        stdout_a.write_text('preexisting path')
        os.chown(stdout_a, self.account.pw_uid, self.account.pw_gid)
        with self.assertRaisesRegex(node.Refused, 'already exists'):
            self.start(600, 'isolation-reuse', stdout_override=stdout_a)
        ident_b, _row_b, _cpus_b, stdout_b, _result_b = self.start(600, 'isolation-b', foreign=str(physical_a))
        probes_b = self.wait_output(ident_b, stdout_b)
        self.assertIn(probes_b['foreign_write_state'], ('absent', 'denied'))
        with self.assertRaisesRegex(node.Refused, 'not in this lease'):
            node.unit_read(ident_b, self.cfg, str(stdout_a))
        with self.assertRaisesRegex(node.Refused, 'not in this lease'):
            node.unit_read(ident_b, self.cfg, str(physical_a))
        self.assertTrue(node.release(ident_a, self.cfg)['released'])
        self.assertTrue(node.release(ident_b, self.cfg)['released'])

    def test_swapped_directory_refused_and_broken_credential_does_not_block_stop(self):
        ident, _row, _cpus, stdout, result = self.start(600, 'identity')
        self.wait_output(ident, stdout)
        tree_record = next(tree for tree in result['output_trees'] if tree['directory'])
        tree = Path(tree_record['path'])
        physical_tree = Path(tree_record['physical_path'])
        payload = physical_tree / 'result'
        payload.write_text('fixture')
        os.chown(payload, self.account.pw_uid, self.account.pw_gid)
        self.assertEqual(node.unit_read(ident, self.cfg, str(tree / 'result')), b'fixture')
        physical_tree.rename(physical_tree.parent / (physical_tree.name + '-original'))
        physical_tree.mkdir(mode=0o700); os.chown(physical_tree, self.account.pw_uid, self.account.pw_gid)
        (physical_tree / 'result').write_text('replacement')
        os.chown(physical_tree / 'result', self.account.pw_uid, self.account.pw_gid)
        with self.assertRaisesRegex(node.Refused, 'identity changed'):
            node.unit_read(ident, self.cfg, str(tree / 'result'))
        rotated = self.credential.with_suffix('.rotated')
        self.credential.rename(rotated)
        try:
            self.assertTrue(node.unit_stop(ident, self.cfg, 'identity')['stopped'])
            self.assertTrue(node.release(ident, self.cfg)['released'])
        finally:
            rotated.rename(self.credential)

    def test_stopped_and_chatty_helpers_are_bounded(self):
        ident, work, _row, _cpus = self.new_lease(600)
        old_code, old_timeout = node.UNIT_IO, node.UNIT_IO_TIMEOUT
        old_cap = node.UNIT_HELPER_OUTPUT_CAP
        try:
            node.UNIT_IO = 'import os,signal; os.kill(os.getpid(), signal.SIGSTOP)'
            node.UNIT_IO_TIMEOUT = 1
            start = time.monotonic()
            with self.assertRaisesRegex(node.Refused, 'hard timeout'):
                node.unit_io('cmlease', {'op': 'read', 'path': '/does-not-matter', 'limit': 32},
                             scope_slice=node.unit(ident))
            self.assertLess(time.monotonic() - start, 5)
            node.UNIT_IO = "import os; os.write(1, b'x' * 4096)"
            node.UNIT_HELPER_OUTPUT_CAP = 128
            with self.assertRaisesRegex(node.Refused, 'byte cap'):
                node.unit_io('cmlease', {'op': 'read', 'path': '/does-not-matter', 'limit': 128},
                             scope_slice=node.unit(ident))
            node.UNIT_HELPER_OUTPUT_CAP = old_cap
            node.UNIT_IO_TIMEOUT = 3
            node.UNIT_IO = "import pathlib; print(pathlib.Path('/proc/self/cgroup').read_text())"
            cgroup = node.unit_io('cmlease', {'op': 'read', 'path': '/does-not-matter', 'limit': 4096},
                                  scope_slice=node.unit(ident)).decode()
            self.assertIn(node.unit(ident), cgroup)
            self.assertIn('cmlease-helper-', cgroup)
            # A process that escapes the original process group stays in the
            # helper's bounded scope and must die when that scope is stopped.
            pidfile = work / 'escaped-helper-child'
            node.UNIT_IO = ("import os,subprocess,sys,time; p=subprocess.Popen([sys.executable,'-c',"
                            "'import os,time; os.setsid(); time.sleep(600)']); "
                            "open(%r,'w').write(str(p.pid)); time.sleep(600)" % str(pidfile))
            node.UNIT_IO_TIMEOUT = 1
            with self.assertRaisesRegex(node.Refused, 'hard timeout'):
                node.unit_io('cmlease', {'op': 'read', 'path': '/does-not-matter', 'limit': 32},
                             scope_slice=node.unit(ident))
            self.assert_dead(int(pidfile.read_text()))
        finally:
            node.UNIT_IO, node.UNIT_IO_TIMEOUT = old_code, old_timeout
            node.UNIT_HELPER_OUTPUT_CAP = old_cap

    def test_parent_swap_after_pinning_keeps_private_working_tree(self):
        ident, _row, _cpus, stdout, _result = self.start(600, 'race', race=True)
        probes = self.wait_output(ident, stdout)
        self.assertEqual(probes['cwd_marker'], 'pinned')
        self.assertTrue(node.release(ident, self.cfg)['released'])
        self.assert_dead(probes['child_pid'])

    def test_stopped_start_helper_releases_node_lock_and_its_process_group(self):
        ident, work, _row, _cpus = self.new_lease(600)
        config = self.base / 'stopped-helper-config.json'
        config.write_text(json.dumps(self.cfg)); config.chmod(0o600)
        pidfile = self.base / 'stopped-helper-pgid'
        code = '''import importlib.machinery,importlib.util,pathlib,subprocess,sys
loader=importlib.machinery.SourceFileLoader('n',%r)
spec=importlib.util.spec_from_loader(loader.name,loader); n=importlib.util.module_from_spec(spec); loader.exec_module(n)
n.CONFIG=n.Path(%r); n.STATE=n.Path(%r); n.UNIT_STATE=n.Path(%r); n.LOG=n.Path(%r); n.CREDENTIAL_ROOT=n.Path(%r)
n.UNIT_START_ENABLED=True; n.UNIT_IO_TIMEOUT=1
n.UNIT_IO='import os,signal; os.kill(os.getpid(),signal.SIGSTOP)'
real=subprocess.Popen
def capture(argv,**kwargs):
    process=real(argv,**kwargs)
    if argv[0] == '/usr/bin/systemd-run' and '--scope' in argv: pathlib.Path(%r).write_text(str(process.pid))
    return process
subprocess.Popen=capture
sys.argv=['cm-lease','unit-start','--lease-id',%r,'--spec',%r,'--spec-sha256','0'*64]
try: n.main()
except n.Refused as exc: print(str(exc),file=sys.stderr); sys.exit(3)
''' % (str(ROOT / 'scripts/cm-lease'), str(config), str(self.states), str(self.unitstate),
       str(node.LOG), str(self.credential_root), str(pidfile), ident, str(work / 'spec.json'))
        process = subprocess.Popen(['/usr/bin/python3', '-I', '-c', code], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
        try:
            _stdout, stderr = process.communicate(timeout=15)
            self.assertEqual(process.returncode, 3, stderr)
            self.assertIn(b'hard timeout', stderr)
            pgid = int(pidfile.read_text())
            for _ in range(50):
                alive = []
                for proc in Path('/proc').iterdir():
                    if not proc.name.isdecimal(): continue
                    try:
                        fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
                        if int(fields[2]) == pgid and fields[0] != 'Z': alive.append(int(proc.name))
                    except (FileNotFoundError, ProcessLookupError, PermissionError):
                        pass
                if not alive: break
                time.sleep(.1)
            self.assertFalse(alive, 'stopped helper process group survived')
            with (self.states / '.lock').open('w') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertTrue(node.release(ident, self.cfg)['released'])
        finally:
            stop_group(process)


if __name__ == '__main__':
    if not authorized_host():
        raise SystemExit('refusing: root, disposable VM hostname and CM_UNIT_P15_VM are required')
    unittest.main(verbosity=2)
