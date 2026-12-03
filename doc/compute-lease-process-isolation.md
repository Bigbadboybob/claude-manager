# Compute lease process isolation

Agreed with Compute-Manager by DM on 2026-12-03 after the 20:35:30 UTC d7
incident. This change is code and booked-lane tests only: no deployment,
service restart, account creation or box configuration change is authorized.
Portal live proof preempts this work when its routes are ready; the separately
assigned bounded compute_status fix is also ahead of implementation here.

## Choice and cost

Keep the current per-lease slice and per-run transient scope for CPU/memory
accounting, stop and expiry. Add a **private PID and mount namespace with a
private /proc for each managed run command**, using root's util-linux unshare
before dropping to the configured lease user. Drop effective/inheritable/
ambient/bounding capabilities and set no_new_privs before any job code runs.
This prevents same-UID pkill/kill(-1) and explicit host-PID signals from reaching
another run. Missing utilities or denied namespace setup must fail closed;
there is no fallback that executes the job in the host PID namespace.

| Option | Isolation and cost | Decision |
| --- | --- | --- |
| Existing scope/cgroup plus lease-scoped kill | Already installed; useful for operator release, but ordinary kill/pkill still uses the shared UID and host PID view | Insufficient alone |
| Private PID/mount/proc namespace per run | Small setup cost and a tiny reaping init; keeps the existing UID, workdir permissions and cgroups | Selected |
| Persistent PID namespace per lease | Supports cross-command background services, but adds a root init, namespace identity persistence and crash recovery | Not required for current workloads |
| Per-lease UID pool | Adds a DAC signal boundary, but requires account/pool lifecycle, supplementary-group policy and ownership rules for retained iteration files/logs | Larger migration than the incident needs |

Compute-Manager confirmed there is no known cross-command daemon requirement:
a test needing PostgreSQL must start and use it inside the same run. The
namespace's small PID 1 forwards termination and reaps children; when its main
command ends, remaining descendants die with that namespace. Each run, even
within one lease, has its own process view. Whole-lease stop still uses the
outer lease cgroup, so it includes every run and its namespace launcher.

## Iteration and cleanup

Iteration leases continue to retain disk state, caches, results and their
existing UID ownership. They do not retain live daemons between run commands
or across release. No recursive chown, UID reassignment or checkout format
change is needed. One-off repo cleanup and iteration retention stay as
documented in compute-lease-checkout-cleanup.md. The privileged cleanup process
stays in the host namespaces, so its existing /proc cwd checks can still see
all lease processes. CPU pinning, run output/JUnit capture, exit status,
extend/release and cgroup limits remain in effect.

## Boundary and d7 rollout requirements

This isolates managed command process visibility and signals. It does not
claim hostile filesystem/network multi-tenancy for the shared Unix account.
Privileged operators and direct unwrapped host logins remain outside this
boundary; the supported job entry remains cm-lease run. no_new_privs prevents
job descendants from turning a setuid/sudo helper into a host-side escape.

Future d7 deployment must explicitly enable/require the PID isolation mode in
its root-owned cm-lease config and verify /usr/bin/unshare and /usr/bin/setpriv,
root PID/mount namespace support, private proc mounting and capability drop.
setpriv must support --pdeathsig=KILL: changing UID clears the kernel's inherited
parent-death signal, so setpriv explicitly rearms it after dropping privileges.
The root integration gate caught this before landing; killing the exact outer
launcher must also kill its namespace init and descendants.
No per-lease users, new IAM role or new long-lived service is needed. Drain
old unisolated managed runs before activation: an old ancestor-namespace job
can still signal new same-UID processes until it exits. Do not change sysctls
or AppArmor to force a test/deployment through a refusal.

## Tests and incident receipts

Required booked-lane integration tests use two same-UID victim processes and
unique test-owned markers: run A's pkill cannot reach B, kill(-1) stays inside
the namespace, host PIDs are not visible/addressable, and no_new_privs/capability
checks hold. Test only owned victims; never issue a host-wide pytest pkill as
a test. Also verify PID-1 signal/exit/reaping behavior, no surviving background
child, failure before job exec when namespace creation fails, pinned/loose
launches, iteration reuse and release/extend cgroup behavior. Existing cleanup
and executor/API regressions remain required. Any unavailable privileged
integration capability is reported rather than replaced by a claimed pass.

Compute-Manager's harness condition: destructive signal probes use an existing
otherwise unused test UID, never root or the shared cmlease UID. The root test
fixture scans /proc first and refuses if that test UID already owns any process.
Immediately before every signal the dropped job verifies its expected non-root
UID, a PID-namespace inode different from the captured host namespace, and a
private proc view containing fewer than 32 PIDs. The harness runs ephemerally
inside its booked lease slice; it changes no installed script, account, config,
sysctl or service. Opt in with CM_LEASE_NAMESPACE_TESTS=1 and an explicitly
agreed CM_LEASE_TEST_USER. The ordinary Python suite skips this opt-in file;
the separate enabled root gate must run all cases without skips.

Read-only retained d7 receipts found three runs with rc 143 and rc-file mtime
exactly 20:35:30 UTC: 3f8032ee-c792-45f7-a134-02387f97592a,
607c18a6-49e5-4fc9-9220-92d149c1fa23 and
62ec94f1-e98c-4d30-a866-256e02b79050. All belonged to Sync-Loop-Lead's
ts-18eb202aab90a174-12 session. The holder was told these were interrupted by
the signal incident, not red test results. Only run rc/lease-id/mtime and
root-owned owner metadata were read, not command/stdout or PostgreSQL data.

## Validation and deployment handoff

Booked d6 pair 1,9 under CM-CMRES-D6-1-1203: all five enabled root
namespace tests passed, zero skips (0.58s). Both attackers/victims used the
otherwise idle nobody UID65534, with the guards above. This exercised real
unshare/setpriv, capability/no_new_privs checks, pkill, kill(-1), explicit host
PIDs, launcher death, PID1 exit/TERM forwarding/orphan reaping and operator
scope stop. Earlier failed harness runs were cleaned only through their exact
test slice. Final receipts show zero nobody processes, the exact slice
inactive and the labelled /tmp subtree absent. No account was created.

Booked CM-CMRES2-D6-1-1203 then passed all 90 node/executor regressions plus
ruff fatal-error checks and py_compile. This includes pinned/loose launch,
failure/cleanup handling, iteration reuse, exact checkout safety and expiry,
and extension retaining the same slice before release stops it. All d6 source,
venvs and runtime scratch were removed; both grants and the unused queued d7
lease were released. No Rust changed for isolation.

Only a future separately approved node deployment needs this script and
process_isolation=pid in the d7 root-owned config, util-linux including
setpriv --pdeathsig, capability/mount preflight and a drain of old unisolated
runs. No API migration, daemon/brain restart, executor update, accounts or
long-lived service is needed for isolation. The independently staged
deploy-af6ba803 status package does not contain this isolation patch. Nothing
from this process-isolation change has been installed on any box.
