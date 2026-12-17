# Compute leases

The pool configuration starts every box off. The deployer must verify node
systemd behavior on a drained, approved box before enabling the rest of the
pool; the implementation tests do not contact lane boxes.

Agents use `compute_request(cpus, mem_gb, duration, priority, purpose, class,
pinned, justification)` with duration in seconds, then `compute_status(lease_id)` while
waiting. Priorities are `v221-gate`, `normal`, and `low`; classes are `burst`
and `long`. A granted lease identifies its box, CPU slots, expiry, SSH alias,
workdir, and command prefix. Every newly scheduled grant is confined to its
reserved CPUs by the node slice's AllowedCPUs and the run's taskset. The optional
`pinned` argument remains compatible; false no longer permits unbound execution.

`compute_extend` is refused while another session is queued for the lease's
box ("other sessions are waiting"). One exception (Phase 2 #1): a `v221-gate`
lease whose purpose names an EP ruling word (`EP-…-NNNN`) may take **one**
extension of at most `ep_extend_max_seconds` (pool policy, default 1200) past
that queue, so an EP-gated run is not cut off minutes before its END. The
extension is logged and marked `queue_exception` in its action and response.
Pending legacy grant actions also receive their authoritative reserved cpuset
at executor poll. Active pre-cutover loose leases are unchanged until they end
or an operator separately approves rebinding. Release
with `compute_release`.
Shells in older sessions can use `scripts/cm-lease-client` without reconnecting:
`cm-lease-client request --cpus 2 --mem-gb 16 --duration 300 --purpose 'tests'`.
Its `status`, `extend` and `release` commands accept `--lease-id`; request
supports `--iteration`, `--fresh` and `--justification`. It recovers only its
parent CM session identity and checks the daemon's live ping.
`cm-lease-client schedule` prints the all-holder schedule, the same reply as
`compute_schedule`, so a script can save it (`> schedule.json`). The schedule is
the portal's copy, fed asynchronously from lease changes, so it can lag the
lease table. Its `observed_at` is the time of the newest change it holds, not
the read time: on a quiet pool it stays put for minutes while still current
(12-14: unchanged 18:30:58–18:33:16Z, matching live `status`). Don't gate on its
age; check that it is no older than the change you need it to include (for
example your grant's `granted_at`). For a live check use `status`: the pool
rows and your own leases come straight from the lease table. See the
[helper and key-install runbook](compute-lease-key-install.md).
Current pool configuration allows 1800 seconds for the default `burst` class,
14400 seconds for `long`, and 43200 seconds total across extensions. A 60-minute
run should request `class="long", duration=3600`; extensions are refused when
another queued holder can fit the box. These numeric caps are configuration,
not hardcoded limits. CPU pair ownership across lq and booking is coordinated
by Compute-Manager; there is no automatic lane_grant join. See
[CPU binding and scheduler split](compute-cpu-binding.md).
Only work run under the returned prefix is accounted to the lease.
Use `v221-gate` only for work named by EP or the deploy lead, and put the
authorizing ruling ID in the purpose. Requests above the normal per-lease slot
limit require a separate `justification`; the session limit still applies.
Gate requests bypass the team soft cap, but still obey the session limit. When
a request is deferred by the team cap, later requests from that team wait;
other teams can use available capacity.
Each box may set `policy_overrides` (empty in the example pool) for
`max_slots_per_lease`, `max_slots_per_session`, `max_slots_per_team`,
`long_max_seconds`, and `mem_gb_per_slot`; omitted values inherit the global
policy. For a 44-slot box, `"policy_overrides": {"max_slots_per_lease": 44, "max_slots_per_session": 44,
"max_slots_per_team": 44, "long_max_seconds": 18000}` permits a whole-box
five-hour long lease. Slot caps must be integers in 1..the box's slot
count, and the long duration must be a positive integer within the global
absolute limit. Placement and extensions use the target box's limits;
`mem_gb_per_slot` must be a positive integer (for example, 7 on jd-cpu),
and slot sizing uses the target box's memory value with the global CPUs per
slot. Session and team usage still counts reserved slots on every box.
A box's `max_slots_per_session` / `max_slots_per_team` override is therefore
the holder's overall allowance for a grant on that box, not a limit on that
box alone. It can only raise the global cap: a value below the global is
refused and disables that box (EP-89-CAP-VALIDATOR-1214, #89; jd's override
of 2 in 12-13 kept anyone holding 2 slots anywhere off it). A box with fewer
slots than the global session or team cap must omit those keys and inherit.
`max_slots_per_lease` stays independently configurable, below the global
too (jd: 2). The `session cap (…)` and `team soft cap (…)` waits name a box
override as `N for a grant on <box>` (#90).
A request needs `max(ceil(cpus / 2), ceil(mem_gb / mem_gb_per_slot))` slots on
each box, and a box where that exceeds its slot count (or its per-lease cap) is
left out of `waiting_for`. So jd (2 slots of 7 GB) takes only requests with
`mem_gb <= 14` and `cpus <= 4` (one slot: `<= 7` GB, `<= 2` CPUs); a 4c / 16 GB
burst waits for d6/d7/d8 only (CM 12-09). Ask for the memory you need, not a
round number: 14 GB fits jd, 16 GB does not.

### Retry safely after a lost reply (request_token)

A `compute_request` whose reply never arrives (an API restart, a dropped
connection) may or may not have filed a lease. Pass an optional
`request_token` (8–64 characters of `A-Za-z0-9._:-`, unique per owner) and the
call becomes idempotent (#92): run **the same request again with the same
token** and the API returns the request already filed
(`request_token_replayed: true`, its live status or terminal status), or files
it once if the first call never committed. The token is checked against the
request as first submitted, so every argument must match the original,
including defaults: `scripts/cm-lease-client` always sends `pinned=true` while
the MCP tool defaults to `false`, so retry through the same client. The same
token with a different request is refused (409); a later amend does not change
what the token matches. `compute_status(request_token=…)` returns that request
in any status with `request_token_found`; `false` is a snapshot, not proof that
a call still in flight won't commit, so the retry is the safe answer.
`cm-lease-client request --request-token T` and `status --request-token T`
work now; the MCP parameters arrive with a later CM rollout.

A queue operator (`queue_cancel_pids` or the quarantine operator) can call
`compute_status(owner=<pid>)` to list another owner's live and queued leases,
for example when the holder's session is gone. It returns reconciliation
fields and queue positions only, records no activity, and cannot be combined
with `lease_id`, `history`, `cursor` or `request_token`.

### Amend a queued request

`POST /compute/amend` accepts the authenticated `actor`, `lease_id` and one or
more of `duration_seconds`, `mem_gb` and `cpus` (positive integers). Duration is
the new total in **seconds**, so 90 minutes is `duration_seconds=5400`; it must
fit the request's existing class. Only the owner may amend, and an old lease id
follows its owner-scoped replacement chain. A request must still be `queued`;
otherwise the API returns 409 with its current status.

The row keeps its id and original queue time. Class, priority, boxes,
`pin_strict`, iteration settings and other request fields are immutable. The
API revalidates limits and box fit, appends `{at, field, old, new}` to the
`amendments` audit array, then schedules under the same lock. Each request is
limited to 20 changed fields in total: changing two fields consumes two entries.
Exceeding the limit returns 409 `amendment limit (20) reached; release and refile`.
Responses expose only `amendments_count` and `last_amendment`; scheduling does
not read the audit array. The response contains the updated lease row and queue
position; an amendment that now fits
may return `granting`. Client/MCP support requires the later daemon proxy
update; this endpoint is API-only initially.

**Big windows are leases** (EP-LANE-GRANT-IDENTITY-1209.x1). A window of
more than 4 slots (for example 10 CPUs / 64 GiB for 2 h) is an ordinary
request with a justification, not a lane grant:
`compute_request(cpus=10, mem_gb=64, duration=7200, class="long",
priority="v221-gate", purpose="<EP ruling word> …", justification="…")`.
At gate priority it becomes the queue head and holds the earliest box that
fits as it drains, while smaller work backfills only on other boxes. So a
full-box window must be booked ahead (EP-BIG-WINDOW-NO-HOL-1209.x2) with `start_after=<epoch seconds>` (MCP) or
`cm-lease-client request --start-after 2026-12-09T14:45Z` (Phase 2 #20,
EP-BIG-WINDOW-NO-HOL-1209): until then the request is listed (`waiting_for`
"scheduled to start at …", `eta` = the start) but holds no box, does not block
extensions or idle reclaims, and is invisible to placement; from then on it
queues normally. Up to 7 days ahead; a time already past is an ordinary
request.

**Which box a request lands on (#118, EP e9bafc93, 12-17).** Among the boxes it is allowed on and fits, a request goes to the box with the fewest unfinished node actions (grants, extends, releases, cleanups), counting the grants decided earlier in the same scheduling pass; equal counts fall back to pool order (first fit). The executor runs one node action per box at a time, about 3–7 s per grant, so before this a burst queued behind one box: on 12-17, E143's eight grants put six on d6, 50 s first to last, while d9 and d10 sat idle. Ties stay first fit on purpose, so small leases pack instead of scattering over the big boxes, and a later whole-box request still finds room. An iteration request past its affinity wait still tries its warm box first, however busy; only if that box can't take it does the action count pick among the others. The queue summary still simulates first fit, so its `waiting_for` predictions ("grantable now on X", and the reasons of the requests behind it) can differ from the actual placement.

**A booking pinned to one box keeps that box (#79, CM 6c0dc9c0, EP 12-12).** If the request names exactly one box (`boxes=["d7"]`, `--box d7`), other leases are placed on that box before the start only if they end by `start_after`, or if the box would still have the booking's slots free at the start with them on it. Otherwise they wait for another box. On 12-12, TV's 6-slot d7 window booked for 19:18Z was delayed when normal leases granted at 19:11 and 19:16Z ran past its start. A booking that allows several boxes, or none, still holds nothing until it starts.

**Box-constrained requests** (Phase 2 #16, EP 12-09). `compute_request(boxes=["d7"])`
(`cm-lease-client request --box d7`) places the request only on the named pool
boxes: it waits for them even while other boxes are free, and `waiting_for`
names them (`(boxes: d7)`). Use it only when the work truly cannot run
elsewhere (a service that trusts one box's address, a box-local stage), since
it can wait much longer. Unknown names are refused, a request no named box
could ever fit is refused, and it cannot be combined with `iteration=true` (an
iteration lease follows its workspace).
Several boxes may be named (`--box d6 --box d7`); the request takes the first
that fits. Toolchains differ by box (Lease-Ops inventory 12-09 17:26Z, d8
corrected 12-14 17:47Z): `py312-full-343a9ea72e2c` is on d6, d7 **and d8**
(d8 since 12-09 18:49Z; the 12-07 `py312-full-6ae2b155a20b` build on d8 was
replaced, and its `uv.lock` is the same blob 3df39e37). jd has only
`py312-canonical` and `py312-x5-st1`, and no toolchain on jd carries
`pytest-xdist`. Ask Lease-Ops-bfa for the live set before relying on a name.
A test leg that needs the full environment names its boxes until requests can
state their needs (Phase 2 #24).

The run gets the cgroup CPU and memory caps,
the `cmlease` identity, the SSH scope and release cleanup. Bring lane code in
through the run's stdin (`tar -c … | <run_prefix> tar -x`) or a Lease-Ops
stage; lucas-owned lane directories are not readable from a lease. Lane grants
that run jobs as `lucas` are retired; a job that cannot run as a lease goes to
EP.

An invalid box entry (bad slots, ssh target, `run_argv`, `policy_overrides`,
`reserved_slots` or `reserved_note`) disables only that box: it is never
placed on, a lease already on it keeps its slots (when they parse) and
drains, and `compute_status` shows the reason as the box's `config_error`
(the API log names it once). Duplicate or missing box names and an invalid
global `policy` still make the whole pool invalid, and every compute call
fails until the file is fixed.

An ETA is the earliest known capacity change, not a promised start; it can be
unknown. A queued request's own `eta` (request, amend and the holder's
`compute_status` rows) counts only leases on the boxes it may use: its named
boxes, its iteration box until the affinity wait lets it go elsewhere,
enabled boxes only, and only an expiry after which it could start without
outliving the box's `stop_at` or missing a justification that box needs
(#97). It is `null` when no such expiry exists. A due booking gets this
capacity `eta`, and a booking still ahead shows its `start_after`
(`eta_basis: start_after`). The top-level `eta` in `compute_status` is the
pool-wide earliest end. A queue position of zero means a grant is being installed.
Requests too large for every configured box are rejected. If no enabled box
can fit a new request, the request is refused. Existing queued requests show
`waiting: no enabled box fits` until a suitable box is enabled; they do not
prevent smaller requests from their team from running or count as opposing
waiters for the team soft cap.

The planning API persists reservations and queues node actions. The separate
executor service on cm-sessions invokes the node script through configured
routes. New installations use a dedicated Unix account and `style: "ssh"`
with its own private key; legacy gcloud IAP routes remain supported for cutover.
Each pool box may specify `run_argv`, the command arguments before
gcloud's `--command`; this agent route must not use the executor key.
The returned prefix uses local Python 3 and quotes each appended job argument
for the remote command. Callers need Python 3, gcloud and the existing approved
IAP access. Without `run_argv`, the prefix uses the configured SSH alias.
This does not install keys or authorize a new route from cm-manager.
`cm-lease run` starts in the lease workdir.

**Never pass a shell string over ssh; pass one script** (EP 12-09, after the
PMUS-VenueLag escape). ssh joins its arguments with spaces and the box's login
shell parses the result, so `ssh lease-dX sudo -n … cm-lease run … -- bash -lc
'cd x; make'` runs only `bash -lc cd x` inside the lease and `make` in the
tenant's own shell, outside the cpuset, cgroup and network namespace. Put the
commands in a script and give the run either the script on stdin
(`run_prefix bash -s < job.sh`) or one script path as its argument, after
shipping it into the workdir through stdin (`run_prefix bash jobs/job.sh`).
`cm-lease run` creates `<workdir>/.tmp/<run_name>` (mode 0700, with a private
0700 `.tmp` parent) as the lease user before
the command starts. Inside the run's private mount namespace, that directory
is bound over both `/tmp` and `/var/tmp` before dropping privileges, and the
child gets `TMPDIR=/tmp`. Those mounts are private to the run; the host and
other runs keep their own `/tmp` views. Even tools with literal `/tmp/...`
paths write to the workdir's filesystem, while short socket paths fit within
Linux's 108-byte limit. The bind uses an open directory descriptor validated
for ownership, private permissions and no symlink components. The mounts
vanish with the run's namespace. Each run has a unique leaf, including runs
within one lease. Ordinary-lease temp leaves go with the workdir when an
operator purges it. Iteration leaves persist across leases until manually
cleaned or until the deferred cleanup tracked as #36d; `cm-lease purge`
refuses reusable iteration workdirs. If the bind is unavailable, the run warns and continues
with the host's temporary directories. The enforce-mode SSH
guard refuses the unquoted form (see "Lease SSH scope").

**Run tests with the checkout's own `.venv`**, built offline in the lease by
`UV_OFFLINE=1 uv sync --frozen --offline --extra dev` (the lease sheet runner
does this per S line); it carries the lock's pytest, pytest-xdist and mypy.
Never use a venv found under the shared `cmlease` home or another lease: those
are other tenants' scratch with the wrong versions (EP 12-09, after
`/home/cmlease/venv` on d6 sent a run to pytest without xdist). A missing wheel
offline means stop and post ENV (EP-LEASE-NO-NET-FETCH-1209), not a fetch.

`cm-lease run --lease-id ID [--junit relative/path.xml] [--network {none,host}]
[--network-reason TEXT] -- CMD...` accepts a network mode before `--`.
The node config key `run_network_default` accepts only `"host"` or `"none"`;
when missing it defaults to `"host"`. An invalid value refuses run admission.
`none` adds a private network namespace to the existing PID/mount isolation,
with only loopback, brought UP as root before dropping privileges. Local
127.0.0.1 services started within that run work; internet dependency fetches
and host/external databases are unavailable. Nodes need an executable
`/usr/sbin/ip` or `/usr/bin/ip`; setup failure stops the job.
`host` uses the host network. When the configured default is `none`, an
explicit `--network host` requires a non-empty `--network-reason TEXT`:
one line of printable text, at most 500 characters. The effective mode and
any reason are recorded in the run audit entry.

EP-LEASE-NO-NET-FETCH-1209 rolls out in two phases. Phase A ships with
`run_network_default: "host"` (also the missing-key behavior), preserving
existing execution. After notice, Lease-Ops sets `run_network_default: "none"`
per box in phase B so graded lease legs default to networking off. Prepare
dependencies before graded legs; host-network exceptions require the recorded
reason above. For an explicit isolated run:
`cm-lease run --lease-id ID --network none -- CMD...`.

`--delegate-memory` (EP-LEASE-DELEGATE-MEM-1209, opt-in per run) lets a job
create its own memory-capped sub-cgroups, for example to boot a service inside
a signed `memory.max` as production does. The run's scope gets
`Delegate=memory`; a root helper moves the run into a `supervisor` leaf,
enables `+memory` for the scope's children and hands the scope's
`cgroup.procs`, `cgroup.threads` and `cgroup.subtree_control` to the lease
user. The job finds the scope in `CM_LEASE_CGROUP` and works by direct
cgroupfs writes: `mkdir "$CM_LEASE_CGROUP/main"`, write its `memory.max`,
then write a pid into its `cgroup.procs`. The run receipt `runs/<run>/delegate` holds the same
path, and `compute_status` shows it as `last_run.delegate_cgroup`. The receipt is written
from inside the job, so it is the job's own report, not a root-verified fact. Every child stays inside the lease
slice's `MemoryMax`, which the job cannot change; a child `memory.max` above it
is accepted but never reached. Without the flag the scope is not delegated and
`mkdir` under it fails. `systemd-run --user` does not work inside a lease
(there is no user manager); use the cgroupfs writes. The flag is recorded in
the run audit entry. The job can also enable other controllers the slice offers (for example
`+pids` or `+cpu`) for its own children; that only restricts its own subtree and
cannot loosen the lease's limits. It cannot move a process out of its scope:
that needs write access to the slice's `cgroup.procs`, which stays root-owned.

Any run, with or without the flag, stays open until every process holding its
stdout or stderr exits. Start background helpers with `</dev/null >/dev/null 2>&1`
(or a log file) so the run ends with its main command; the run's PID namespace
then kills them at exit.

An iteration request (`iteration=true`) retains its owner directory and waits
for its previously assigned box. A `fresh=true` iteration request starts a new
directory and reports the old one. The pool policy `affinity_wait_max_seconds`
(600 since 2026-12-08, EP-LEASE-AFFINITY-WAIT-600-1208; 0 turns it off) limits
that wait: a pinned request queued longer than this is placed on any box that
fits, with a fresh directory there, and the old box and workdir are reported
as with `fresh=true`. The request records the fallback in `affinity_fallback`
(`from_box`, `waited_s`, `to_box`, `at`), and `queue_summary` counts the
last 24 hours in `affinity_fallbacks_24h`. `pin_strict=true` (iteration
requests without `fresh`) keeps waiting for the warm box.
The node checks `owner_dir_cap_gb` (default
20 GiB) before grant and run, and `min_free_gb` (default 15 GiB) before new
grants, on the filesystem the lease writes to (`workdir_root`, or `/home/cmlease/owners`
for an iteration lease), not on `/home`. These are checks at those boundaries, not filesystem quotas.

Runs retain combined output, command, exit status, and network mode under `runs/`; pass
`--junit relative/path.xml` before `--` to copy an existing JUnit file. **Every run
directory of the current lease is kept while the lease lives** (#116, 12-16: a
165-leg sheet longer than an hour lost its early leg records to the old pruning,
and the sheet runner's exit network audit failed on them). The bound is 256 of
them, the registry's limit, and it counts every `cm-lease run` of the lease
(staging and bookkeeping runs too, not only sheet legs): beyond it the
oldest-ended go, even ones that ended under an hour ago. Every other record (an
earlier lease's in a reused iteration workspace, or a legacy one without a
`lease_id` file) is pruned only when it is outside the **global** window of the 20
most recently *ended* records (all leases counted together) and ended at least an
hour ago. So when 20 or more of the current lease's records are newer, earlier
leases' records older than an hour all go. Ordering is by end time (since 12-09:
ordering by start pruned a long run minutes after it finished, before its owner
read it). A record whose end time or `lease_id` cannot be read or decoded is never
pruned, and pruning never changes a run's exit status. Status and release report the
last result for that lease and its final 40 output lines; active API status
updates on the executor sampling interval. `runs/<name>/network` is created
with exclusive, no-follow flags and mode 0600: the first line is `none` or
`host`, followed by the reason on a second line when supplied. Status/API
`last_run.network` reports the mode and `last_run.network_reason` the optional
reason. Older runs without this file keep their existing result fields.
Each run also records `runs/<run>/memory` from the lease slice:
`last_run.oom_kill` (OOM kills anywhere in the lease during this run; `null`
when there is no usable baseline), `oom_scope`, `memory_peak` (the slice's
lifetime peak, not this run's) and `memory_max` (bytes; `null` = unlimited).
`last_run` reads the newest run only, so a short run after a big one (a lock
refresh) can hide the real peak. It also carries `memory_peak_max` and
`memory_peak_max_run`, the highest `memory_peak` across this lease's retained
runs, and, when there are several, `runs_memory`: up to the last 10 runs with
`run`, `rc`, `memory_peak` and `oom_kill` (#94). Each `memory_peak` is the slice's
lifetime peak as observed when that run ended, not that run's own use, and
`memory_peak_max_run` names the run whose receipt recorded the highest one. The
max can come from a run older than the 10 shown. A missing, unreadable or
non-numeric receipt is skipped, never fatal.
A leg that hits a memory limit is killed by the kernel and the rest of its
scope is stopped, so it exits 137 or 143. The baseline is sampled before the
job's scope starts. `oom_scope` compares this run's deltas of the slice's
`memory.events` `oom_kill` and `oom` (hierarchical) and `memory.events.local`
`oom` (the slice's own limit), and prints one stderr line:

- `lease`: only the lease slice's own `memory.max` was hit (`cm-lease: this run
  hit the lease memory limit`). Request more `mem_gb` or run fewer workers.
- `nested`: a cgroup below the lease hit its own limit, for example a
  `--delegate-memory` job's signed per-process cap (`… a cgroup below this
  lease hit its own memory limit (… lease peak X of Y)`). More `mem_gb` does
  not help; read that cgroup's `memory.max` and `memory.peak`.
- `mixed`: both limits were hit in this run; the kills cannot be attributed one
  by one.
- `external`: processes were OOM-killed but no limit under the slice was hit (a
  box-wide or parent OOM); tell Lease-Ops.
- `lease_estimate`: the kernel has no `memory.events.local`, but the slice peak
  rose during this run to at least 99% of a finite max. An estimate, not proof.
- `unknown`: a counter is missing or went backwards, or the only peak evidence
  predates this run. Missing evidence is never read as zero.

See the kernel's cgroup v2 memory interface files for the counter definitions
(#81, T v7 2026-12-13).

Size parallelism from your own cgroup chain, not the host. Inside a lease,
`/proc/meminfo` `MemAvailable` is the whole box's. A run scope's own
`memory.max` often reads `max` while its parent lease slice is finite, and
`$CM_LEASE_CGROUP` is the delegation root, not a signed child process's own
cgroup. So take the smallest finite `memory.max` along the cgroup of the
process that does the work and all its ancestors
(`/sys/fs/cgroup/$(cut -d: -f3 /proc/self/cgroup)` and its parents), and leave
room for whatever else shares that budget. Where a run's files live:

- `/tmp`, `/var/tmp` and `$TMPDIR` are bound to `<workdir>/.tmp/<run>`, a new
  leaf for every `cm-lease run`, so the next run does not see them. If the bind
  is unavailable the run warns and falls back to the host's shared `/tmp`.
- `<workdir>`, including `$XDG_CACHE_HOME=<workdir>/.cache`, is shared by all
  runs of the lease. Release cleans selected parts (for example the disposable
  `repo/` checkouts); `runs/` and `.tmp` leaves can remain until an operator
  purge. An iteration workdir is kept across leases.
- `HOME=/home/cmlease` is the lease user's home on that box. It lasts across
  leases and is shared by every holder, so a cache there (for example
  `~/.local/share/...`) persists but is not isolated per holder.

Pin tool caches explicitly, for example
`NUMBA_CACHE_DIR=<workdir>/.cache/numba` (#82).
Reservations remain occupied until release is confirmed.
Status includes each box's unfinished executor `pending_actions` count and the caller's `pending_action` kind, age and box queue position (including pending extensions).
Only eligible `ready` actions get positions in poll order (first 50 per box; beyond that, `position=null, position_limit=50`). An expired claim (`claimed_until <= now`) with due `not_before` is ready again and exposes `prior_claim_until`; a future `not_before` stays delayed.
`claimed` actions have `position=null`, `claimed_until` and a diagnostic-only `last_result` (`retryable`, `error` or `none`); `delayed` actions have `position=null` and `eligible_at`.
A claim does not prove a worker is still executing, and a late receipt never proves that the current attempt finished.
The executor journal logs action starts and ends with identifiers, return code, elapsed seconds and outcome; payloads and command output are omitted.
An explicit node grant refusal is reported to the owner; except for the low-space
retry below, its lease becomes failed after the node confirms release, so a
transport error never frees capacity.
Set pool policy `quarantine_operator_pid` to the operator session's stable
`agent:<daemon_id>:<session_uid>` identity to receive native system notices on
new quarantines. A null or omitted value disables this optional recipient; the
lease owner still receives a notice and the executor logs quarantine changes.

Every successful node release, including `already_absent`, records a root-owned
grant fence for that UUID under `/var/lib/cm-lease/fences` (Phase 2 #45), so it
survives a reboot even when `/run/cm-lease` is cleared. A delayed
grant then refuses with `lease id fenced by an earlier release`, using exit 3,
the existing terminal refusal code; it does not quarantine the box. Release and
grant check the fence under the same node lock. Every release retry re-syncs the
fence file and its directory links before confirming, including an existing fence.
Fences are permanent node state, like the checkout-cleanup receipts; `reap`
never deletes them. Never delete them by hand while any lease from before the
fence could still be valid. Removing old fences is an operator decision.

`reap` also requests stops for orphan lease slices under `cmlease.slice`, including their
job scopes (Phase 2 #49). It verifies unit names and parents, re-checks node
state under the lock, and fences absent orphan IDs before stopping outside
the lock; live unfenced leases are untouched. A fenced ID is an orphan even
if an interrupted release left a record. Stops use `systemctl stop --no-block`,
with at most five seconds to enqueue each request and a shared 30-second budget
for the scan, active stop requests, then settled fencing. The deadline is checked
between IDs. After successful inventory, active work receives two thirds of
the time remaining before the global deadline; settled work uses the rest.
Each nonempty group gets at least one attempt even when inventory or bookkeeping
has exhausted the deadline. Systemd enqueue calls remain capped at five seconds;
the minimum attempts can extend the pass to about 40 seconds (30 + 2 × 5). The node takes
the lock separately for each ID so grants, releases and expiry can run between
them. State/fence durability still follows
the node's existing fsync-under-lock design; an individual storage stall cannot
be interrupted by the deadline and is tracked as #50.
The sweep records its own successful fence syncs in `.orphan-sweep`, reusing that
proof on later passes only while the fence still exists. A pre-existing release
fence gets one sweep sync before it is recorded as durable. Expiry runs first.
The next pass verifies the inventory and re-requests active, activating,
deactivating or unknown orphan slices, logging each once per pass. A retained
inactive/dead slice with no running or uncertain child scope is settled: its
request intent is dropped and its fence is kept once reached. Active orphans
are processed first; unreached settled IDs count as deferred, and newly found
unfenced IDs get no durability proof until a later pass fences them. If a settled
slice becomes active again, the next pass requests a stop again. Both groups
rotate through sorted lease IDs using independent cursors in `.orphan-sweep`
(`last_id` for active IDs, `settled_last_id` for settled IDs). Reap JSON reports
`orphans_stop_requested`, `orphans_still_present`,
`orphans_settled`, `orphans_deferred`, `orphans_failed` and `orphans_skipped`;
deferred targets are retried on later passes. A crashed grant that created a slice without a record is
also fenced: the executor's retry is refused with exit 3, the API fails the
request without quarantining the box, and the holder submits a new request.

### Low-space grant refusals (Phase 2 #28 / #38)

If a node refuses a grant with `insufficient free space…`, an ordinary request
is requeued after the node confirms release, with a **new lease id** and its
original queue time. The old row ends `failed` with an error ending
`requeued as <id>`, and the holder push names the new id. The old id keeps
working for `compute_status`, `compute_release` and `compute_extend`: each
follows the replacement chain within the same owner. Node samples still use
the literal id and never follow replacements.

The box is skipped for 10 minutes. Status shows `disk_low_until` and
`disk_low_reason`; a request waiting on that box shows a `waiting_for` reason
such as `disk low on d7 until 16:10Z` (UTC). Refusals count across the chain:
the third low-space refusal fails the request instead of requeueing it again.
Iteration requests are not requeued. A holder release, or an operator cancel
while the lease is `releasing`, blocks any pending requeue.

A node capacity refusal (`box capacity exceeded`), repeated transport failures,
or an unconfirmed expired node operation disables and quarantines the box persistently.
After investigating it, the quarantine operator (or a session in
`queue_cancel_pids`) clears it with `compute_clear_quarantine(box, reason)`.
The call is refused while any lease on the box is still granting, active or
releasing; confirm those releases first. A rebooted node can pass its
drain-check while a release is still pending in the API. The box stays disabled:
the executor enables it on its next pass, after its own node drain-check and the
verified node limit. The reason and the caller are kept in the box evidence
(`cleared_quarantines`), and the quarantine operator gets a notice. The executor
never clears a quarantine on its own, including on restart. Its enable endpoint
still accepts `clear_quarantine=true`, but that path needs the executor's
credential and is no longer the operator route (EP-REGEN1B-CLEAR-1208).

**Operator release.** The same operators (`queue_cancel_pids` and the quarantine
operator) may end another holder's lease with `compute_release(lease_id, reason)`
(`cm-lease-client release --lease-id … --reason …`). A queued request is
cancelled as before. A granted lease (granting or active) needs a reason of at
least 10 characters, is refused while an extension is in flight, and is then
released exactly as the holder's own release would be (a granting one is marked
`release_requested`). The reason goes into the lease's `error`, the API log and
a notice to the holder; `runs/` and `owners/` workspaces are kept as on any
release. Use it when the holder cannot act (its session is wedged or gone) and
the slots are idle; check the lease's job scopes first, since a session that
stopped answering may still own a running job (12-09, SL-C27 on 5a9837ea).
`compute_status` reports `quarantined` and
`quarantine_reason` and `quarantine_reasons` for recorded node failures and
reservations that no longer match the configured slots.

Before starting the updated API, apply SQL migrations through
`047_compute_checkout_cleanup.sql` and install the reviewed pool config,
including `reclaim_notice_grace_seconds`, `transport_failure_threshold`,
`transport_failure_window_seconds`, `action_claim_seconds` and each box's `run_argv`. Deploy the
updated API before starting the updated executor. Install the reviewed node
script before enabling a box: its drain check reports the duration limit required
by the updated API.

At cutover:

1. Compute-Manager makes `lq` refuse new `NAME.in` submissions.
2. Before the first box is enabled, inspect the read-only
   `/compute/executor/pre-enable` response. It counts and lists queued rows,
   including `missing_justification` for legacy requests above the slot cap.
   `compute_status` also marks such requests as waiting for justification.
   Review each old request with its owner; the check never cancels rows.
   The executor logs this inventory and keeps all boxes disabled while the
   first-enable queue is nonempty unless an operator explicitly sets
   `allow_queued_at_cutover=true` after review.
3. Let existing runs drain, then set `cutover_ready`. The executor confirms
   each box is drained and its node `max_slots` covers the configured pool
   slots and its node duration limit covers the API total-duration limit before
   enabling it.
4. Leave the pool and executor examples disabled until those checks and the
   deployment review pass. Retire `lq` separately after the agreed week.

With the executor's existing environment loaded, the inventory can be read
without changing any leases:

```sh
curl -fsS "$CM_API_URL/compute/executor/pre-enable" \
  -H "Authorization: Bearer $CM_API_TOKEN" -H 'Content-Type: application/json' \
  -d '{}'
```

This branch does not change `lq`.

Extensions are refused while another session has a queued request that can fit
the lease's box. The configured total-duration cap is strict in v1;
longer work must request a fresh lease. The `lucas` Unix account is shared: its
run permission can address any known active lease ID. The dedicated executor
identity holds management permissions after the separate install.
Agents must use the prefix for work to be accounted and protected by the slice.

Managed run commands require private PID/mount namespaces and a private proc
mount (`process_isolation: "pid"`, also the default). Root util-linux `unshare`
sets up the namespace, then `setpriv` drops to the non-root lease user, removes
all capabilities and sets no_new_privs. Each run has a reaping PID 1; background
services die when that run ends, so start test PostgreSQL inside the same run.
Iteration files remain reusable, but processes do not persist between runs.
Release/expiry still stop the outer lease slice, and host-side checkout cleanup
continues to see all processes. Namespace setup failure never falls back to
host execution. See [process isolation](compute-lease-process-isolation.md)
for the boundary, tests and future d7 activation requirements.

After the privilege drop and environment reset, every run sets
`XDG_CACHE_HOME=<workdir>/.cache`; tools create that directory as the lease
user. `UV_CACHE_DIR` is explicitly set to `<lease user's home>/.cache/uv`,
so uv keeps using the box's shared, prefilled cache even when networking is
off. Other XDG caches, including `select_tests`, stay within the lease workdir.

The `OWNER.md` at the root of a one-off lease workdir is the node's ownership
marker. Do not overwrite or replace it; write your own receipts and notes under
a subdirectory of your own such as `results/` (never `runs/`, see #114 below). If it was changed anyway, release keeps your
file as it is (never overwritten) and reports `owner_marker_preserved` with the
reason, but the `repo/` checkout cleanup still runs (EP-LEASE-PH2-ORDER-1209).
If the node removed its own marker but could not write it again, the receipt
says `owner_marker_refresh_failed` instead.
Only an operator purge of the whole workdir needs the original marker, so a
changed marker leaves that to the box operator. Every skipped cleanup is also
written to `/var/log/cm-lease.log` (`checkout-cleanup-skipped`,
`owner-marker-preserved`).

An iteration workspace (`/home/cmlease/owners/<slug>`) keeps the node's marker
in `.cm-lease-owner`; leave that file alone. `OWNER.md` there is yours to
label the directory. A workspace from before this change may still carry the
node's marker in `OWNER.md`. If that was overwritten and no `.cm-lease-owner`
exists, the next grant is accepted only when the box's release receipts all
name you; otherwise it is refused as ambiguous, and the box operator restores
the marker for the right owner. The receipts in
`/var/lib/cm-lease/checkout-cleanup` are therefore ownership state: never
prune them while retained iteration workspaces exist.

## Stop one run

List recorded runs, then stop the selected run without releasing its lease or
stopping sibling runs:

```sh
ssh lease-<box> sudo -n /usr/local/bin/cm-lease runs --lease-id <L>
ssh lease-<box> sudo -n /usr/local/bin/cm-lease run-stop --lease-id <L> --run <run_name>
```

The default is a normal systemd stop with TERM grace. Add `--signal KILL` to
kill the selected scope immediately, then stop it. `--signal INT` sends SIGINT
without a following stop, allowing tools such as pytest to write their failure
details and JUnit output before exiting. Delivery stays unconfirmed until the
job exits or the verified scope becomes inactive or absent. A finished run is a clean
no-op. These commands use the same holder access as `run` and `unit-stop`;
the recorded scope must belong to the specified lease's slice.
On a shared box, a lease UUID is bearer-equivalent: anyone with tenant access
who knows it can `run`, `runs` and `run-stop` in that lease; holder authentication
is tracked as #46. Expired or partially configured leases refuse these commands;
their cleanup belongs to reap and the operator.

`run` prints `CM_LEASE_RUN name=<run_name>` (the whole line) on stderr once the run is
registered and before its job starts (#110). Killing the local ssh does not stop the
remote scope, so a caller that loses its ssh session or hits a local timeout stops
**that run only**: `run-stop --run <run_name>`, then confirm in a `runs` reply whose
`lease_id` is this lease that the entry with that `run_name` reports
`finished: true`, or is absent (a run that never started is removed, see below).
`active` and `finished` appear only when the scope check succeeded; an entry without
them (for example with `capture_error`) is unproven, never inactive. Other runs on
the same lease (another holder's leg, a sibling job) are not part of this proof and
must not be stopped or released because of it. If the identified run cannot be
proven finished, or the run cannot be identified unambiguously (no line and more
than one candidate), stop and escalate to the operator; release the lease only on
the holder's or operator's decision, since that ends every run on it.
The line is written under the node lock as one non-blocking write, retried only
until a 5 s deadline (`RUN_ANNOUNCE_SECONDS`); the descriptor's mode is restored
before the job starts. A written line means the OS accepted it, not that the caller
read it. If the write fails or times out, `run` refuses with
`cannot announce the run name`, never starts the job, and deletes that run's
reservation, so `runs` shows nothing for it. Its capture directory
`runs/<run_name>/` normally holds only the root `scope` record; it is then
removed too (#110d-g), and an audit of `runs/` does not meet it. If anything
else is in it, or an identity check fails, nothing there is changed: the
directory stays, still without a `network` record, so a sheet audit that reads
`runs/` still fails on it (fail closed). The audit log line `run-not-started`
records `capture`: `removed`, `retained` (left untouched on purpose), `error` (a
removal step failed), `replaced` (the directory is not the registered one),
`absent` (confirmed missing) or `unverified` (could not be opened or checked). Only the time under the node lock is
bounded: printing that refusal happens after the lock is released and can itself
wait on the same full stderr, so the `run` process may not exit promptly.
Older nodes do not print the line; there, take the new name from a `runs` read.

`runs` returns JSON with `run_name`, `scope`, `started`, `active` and any
recorded exit code. The root-owned lease registry and systemd supply the
control fields; `capture` data is explicitly labelled `holder_written` and
does not authorize a stop. Holder stops carry `stopped_by=holder` and
`stopped_at` in the registry and audit log. Synchronous confirmations also write
an informational `stop.json` beside the capture's numeric `rc` file.
Matching confirmed stop statuses (143 TERM, 137 KILL, 130 INT) retain their rc
and report `exit_reason=holder_stop` without a supervisor-crash error.
For TERM/KILL these fields require a successful stop/kill call or confirmation
that the scope stopped after that call. INT requires the exit evidence described
above and successful signal delivery. The init and capture wrappers survive
scope-wide INT so the job can finish its handler and the wrapper can record rc/JUnit.
A job that finishes before any control call keeps its normal rc and an
`unconfirmed` request intent. A supervisor error with no proof of scope exit is
recorded as `uncertain`, so the run keeps its registry slot.
The root registry records each launcher's PID and `/proc` start time. A missing
scope counts as finished only after that launcher is proven gone; uncertain
launch cleanup kills and reaps the child before accepting absence. An abnormal
supervisor exit also needs scope-exit confirmation; an active scope stays
uncertain and remains available to `run-stop`. A `launch_pending` entry with
no launcher identity stays uncertain and cannot be pruned. The registry is
advisory: these entries do not block release, which drops the registry.

Only runs started with scope recording can be stopped this way; pre-upgrade
runs still need an operator. The registry retains at most 256 runs, pruning
finished entries first. Before enforcing the cap, admission reconciles unfinished
or uncertain records with one systemd batch and a 20-second overall deadline.
Confirmed absent or inactive scopes become finished; their exit code may be
unknown. Unresolved entries stay uncertain and are not pruned.
If all 256 remain unfinished, stop one before starting another. Release removes
the registry. MCP/client passthrough is a later item.

## Private PostgreSQL in a lease run

Use `cm-lease-pg` inside the same lease run as the test command. It creates a
fresh PostgreSQL 17 cluster by default; `--pg 16` selects PostgreSQL 16 and
`--timescaledb` preloads and creates the TimescaleDB extension. The selected
version's binaries and optional extension must already be installed on the box.
**Since #117 (12-16) TimescaleDB is preloaded by default** whenever its library is
installed for that version, without creating the extension, so a test or setup
file that runs `CREATE EXTENSION timescaledb` itself works without the flag. Before,
such a run got `FATAL: extension "timescaledb" must be preloaded`, which clients saw
only as a dropped connection (`ConnectionDoesNotExistError`). `--no-timescaledb-preload`,
a direct `cm-lease-pg` option (not a `# PRIVATE_PG` sheet token), starts a plain
server. The helper's first stderr line states the choice:
`timescaledb_preload=on|off (<reason>)`.
For example, append this command to the lease's returned SSH/run prefix:

```sh
cm-lease run --lease-id ID -- cm-lease-pg --pg 16 --timescaledb -- uv run --no-sync pytest ...
```

The server listens only on a private Unix socket. Data lives under the current
lease workdir at `.cm-lease-pg/<random>/data`; long socket paths fall back to a
mode-0700 `/tmp/cmpg.*` directory. Workdirs with shell metacharacters also use
that temporary directory for safe `pg_ctl` aliases. The helper exports
`POSTGRES_CONNECTION_STRING`, `LOCAL_POSTGRES_CONNECTION_STRING`, `PGHOST`,
`PGPORT`, `PGDATABASE` and `PGUSER`, and puts the selected version's binaries
first on `PATH`. It discards inherited `PG*` settings (including passwords,
services and `PGHOSTADDR`) plus `REPLICA_CONNECTION_STRING`,
`BT_ENV_CONNECTION_STRING` and `CAPTURE_REPLAY_TEST_DSN`.

Use `--db NAME` to change the default `lease` database and repeat
`--setup-sql FILE` to apply SQL files in order before the command. Setup uses
`psql -X -v ON_ERROR_STOP=1`. The command's exit status is preserved; setup
failures return 97 and print the final 40 server-log lines. INT, TERM and HUP
stop the command and cluster. Data and sockets are removed on exit;
`--keep-data` retains the marked data directory and log for review while still
stopping PostgreSQL and removing its socket directory. These disposable
clusters disable durability and trust local socket clients. If stopping fails,
the helper returns 97 and retains data, logs and sockets for recovery.

## Detached units inside a lease

A unit is a sandboxed systemd service that runs inside your lease's slice, as
the dedicated non-admin `cmunit` account, and can outlive your ssh session.
Use it for detached jobs and for jobs that need the read-only replica.
Units are enabled on boxes whose node config has a `unit` section (d6, d7, d8
and jd since 2026-12-07; regen2b at its next start). Operator setup is in
[compute-unit-lease-phase1_5-deploy.md](compute-unit-lease-phase1_5-deploy.md).

1. Hold a normal lease (`compute_request`).
2. Put the spec, the job script and any `stage` sources anywhere inside the
   lease workdir (subdirectories are fine; `..` components, symlinks and paths
   outside the workdir are refused). Boxes running cm-lease older than main
   f53d0080 still require the spec directly in the workdir. The script is
   executed directly, so it needs a shebang such as `#!/usr/bin/python3`;
   without one, systemd reports exit status 203.
3. Write the spec. Output paths live under `/var/lib/cm-lease-outputs/`, and
   each `mkdirs` entry is one new directory directly under that root (its parent
   must already exist):

   ```json
   {"name": "job1",
    "exec_script": {"path": "/home/cmlease/lease/<L>/job.py", "sha256": "<sha256 of job.py>"},
    "working_directory": "/var/lib/cm-lease-outputs/job1-<L8>",
    "mkdirs": ["/var/lib/cm-lease-outputs/job1-<L8>"],
    "stdout": "/var/lib/cm-lease-outputs/job1-<L8>/out.txt",
    "stderr": "/var/lib/cm-lease-outputs/job1-<L8>/err.txt",
    "runtime_max_seconds": 3600, "memory_max_mb": 4096,
    "allowed_cpus": "<your lease cpuset>",
    "credential": "replica_ro"}
   ```

   `credential` is optional. Two names exist (EP-LANE-RO-UNIT-1209, on all five
   boxes since 12-09 18:01Z):
   - `replica_ro` puts `REPLICA_RL_RO_DSN` in the unit's environment: the `rl_ro`
     login, which is RL's;
   - `lane_ro` puts `REPLICA_LANE_RO_DSN` there: the `lane_ro` login, for every
     other lane, so non-RL lanes stop borrowing RL's connections.
   Both are non-superuser, read-only replica logins. Use `lane_ro` unless RL owns
   the work.
   The credential file itself is root-only; neither `cmlease` nor `cmunit`
   can read it. Use the DSN only through the environment: never put it on a
   command line (`psql "$REPLICA_RL_RO_DSN"`), because process arguments are
   readable by every user on the box. Split it into `PGHOST`, `PGPORT`,
   `PGUSER`, `PGPASSWORD` and `PGDATABASE` for `psql`, or hand it to your
   database driver inside the process. The replica is a read-only standby:
   `pg_is_in_recovery()` is true and writes are refused.

   `"network": "none"` (optional, the only accepted value) runs the unit in
   its own network namespace with loopback only (`PrivateNetwork=yes`): every
   process in it, native code included, gets no route to any external IP.
   Unix sockets addressed by path still work, so a private PG reached through
   cm-lease-pg's socket directory is fine; abstract sockets and TCP to the
   replica are not, so it is refused together with `credential`. Unset keeps the
   host network. unit-status reports `network` and systemd's
   `PrivateNetwork` for each unit; unit-preflight reports
   `network_none_supported: true` on boxes that have it.
4. Start, then inspect:

   ```sh
   ssh lease-<box> sudo -n /usr/local/bin/cm-lease unit-start --lease-id <L> \
     --spec /home/cmlease/lease/<L>/spec.json --spec-sha256 <sha256 of spec.json>
   ssh lease-<box> sudo -n /usr/local/bin/cm-lease unit-status --lease-id <L>
   ssh lease-<box> sudo -n /usr/local/bin/cm-lease unit-read --lease-id <L> --path <stdout path>
   ssh lease-<box> sudo -n /usr/local/bin/cm-lease unit-stop --lease-id <L> --name job1
   ```

A unit cannot read the lease workdir: `/home/cmlease` is `cmlease` mode 750,
`cmunit` is not in that group, and home directories are hidden from the unit
anyway. So a unit can neither run nor read anything a plain `cm-lease run` left
in `<workdir>` (a built binary, the checkout, its `.venv`), and it cannot write
there either (put caches under the unit's own output path). Two things do cross
over, both read by `unit-start` as the lease user and checked against the
sha256 in the spec:
- `exec_script`, which is sealed into the unit's state at start;
- each `stage` entry, `{"src": "<path in workdir>", "sha256": "…", "dest":
  "<path under an output root>", "mode": "0755"}` (mode 0600, 0640, 0644, 0750
  or 0755), installed at `dest` owned by `cmunit`. Staged files total at most
  64 MiB per unit and 256 MiB per lease, in at most 32 `stage` entries per
  unit. For many small files (a source allowlist), stage one zip or tar and
  unpack it with the stdlib inside the unit.

Example (#480, 12-13): a Go tool built in a plain run, then run as a `lane_ro`
unit. Build with `<run_prefix> bash -c "'cd src/go && go build -o
../../tool ./cmd/<tool>'"` (the box's Go defaults keep it offline), note
`sha256sum tool`, and stage it with `"dest":
"/var/lib/cm-lease-outputs/job1-<L8>/bin/tool", "mode": "0755"`. The
`exec_script` is a two-line wrapper that maps the DSN in the environment and
runs the staged copy, never the workdir one:

```sh
#!/bin/sh
POSTGRES_CONNECTION_STRING="$REPLICA_LANE_RO_DSN" exec /var/lib/cm-lease-outputs/job1-<L8>/bin/tool --out /var/lib/cm-lease-outputs/job1-<L8>/out.json
```

Jobs that need large
dependencies use a read-only runtime the operator provisions under
`/opt/cm-toolchains/`, which units can read. For Python,
`/opt/cm-toolchains/py312-canonical/bin/python` (CPython 3.12 with the
canonical export's locked dependencies) is installed on d6, d7, d8 and jd
(and regen2b when it runs): give the entry script that shebang and stage only
your source tarball. `/opt/cm-toolchains/py312-x5-st1/bin/python` is the same
CPython 3.12 with the X5 scraper closure added (175 hashed uv.lock dists since 09:35Z 12-08, manifest
`MANIFEST.sha256` cde7e5f1bfe9b9a8, on d6/d7/d8/jd and regen1b); canonical stays
slim, so units pinned to it keep their identity.
For another dependency set, send the box operator a hashed requirements
export (`uv export --frozen --no-dev --no-emit-project --format
requirements-txt`).

For ordinary test legs (not units), each checkout builds its own environment;
the shared `/home/cmlease/venv` is not a test environment. Two ways to set one
up:
- **The runner (preferred):** predictionTrading's `scripts/bash/lease_run_sheet.sh`.
  An S line ships the pinned commit to `$W/repo/<sha12>` and runs
  `uv sync --frozen --extra dev` there (falling back to `--group dev`). C lines
  then run inside that checkout.
  **Preflight before filing (#115, predictionTrading 32948a02):** `LEASE_PREFLIGHT=1 M=<log dir> bash scripts/bash/lease_run_sheet.sh <lease_id|-> <sheet>`, run from the checkout that has the pins, executes the local sheet checks a real run makes (headers, the restricted list, each S pin present in this checkout, each U script in its pin, C/U after S) through the same code, then exits before any ssh, lock or lease call; the lease target and lock settings below are checked only by a live run. It prints `LEASE_PREFLIGHT_OK sheet=<sha256> runner=<sha256> list=<sha256> pins=<n> legs=<n>` (rc 0) or the first refusal with the real run's own line and rc, and names what it cannot check without the lease on `PREFLIGHT_SKIPPED` lines (network probe and audit, runner lock, mirror six-oid, uv sync). On 12-16 a sheet spent a whole lease on two refusals preflight catches (#5915: list file missing next to a runner copy; started outside a checkout).
  **Network (#103, #112, #6353):** with a requested mode (header `# NETWORK none|host` or env `LEASE_NETWORK`) the runner passes `--network` to every `cm-lease run`, proves the mode with a probe before its lock and an anchor run after it, checks each leg's own evidence, and at exit (once the anchor succeeded) audits the run-shaped `runs/` entries from the anchor on. With **neither**, it passes no `--network`: each run gets the node default (`none` on every pool box since 12-16), but the runner does **no** probe, anchor, per-leg check or exit audit, so cite the run records yourself or set `# NETWORK none`. In the audit, `runs/` entries without cm-lease's run-name form are counted in `foreign=` (at most 10 printed as `LEASE_NETWORK_AUDIT_FOREIGN`) and do not fail it; keep sheet outputs in `results/`, never `runs/` (#114).
  **Restricted paths (EP-SIXPATH-1211 #63; list file OWNER-ACCOUNTS-UNTRACK-1211 #64, predictionTrading 436a7676):** the runner reads the committed list `scripts/bash/lease_restricted_paths.txt` from its own directory and refuses a sheet (`LEASE_REFUSE_SPARSE_SIX_MISSING`, rc 3, before anything ships) unless its `# SPARSE_EXCLUDE` header plus `LEASE_SPARSE_EXCLUDE` names every path in that list. Today the list is the four `applications/traderApp/data{,_old}/…_account.json` files; `.env.template` and the OpenRouter `tokens.json` fixture were dropped from it (not restricted). A header that still names all six is accepted. The only exception is one `# SPARSE_EXCLUDE_OPTOUT <EP-ruling-id>` sheet header; an env var never opts out. Run the runner from a checkout at main: a copy taken out of its checkout has no list file beside it and refuses `LEASE_REFUSE_RESTRICTED_LIST` (fail closed); private copies made before d1c1cb90 still ship a full tree.
  **One runner per lease (#70, predictionTrading 0dbf66f1):** the runner takes `<workdir>/.runner.lock` before its first S line and holds it to exit, refreshing a deadline before every S / C / U step (S +3600 s, C +LEG_TIMEOUT+300 s, U +LEG_TIMEOUT+480 s). A second runner on the same lease refuses `LEASE_REFUSE_RUNNER_BUSY` (rc 7, naming the holder) or queues with `LEASE_LOCK_WAIT_S=<s>`; put parallel work in the holder's sheet as separate legs. A killed runner's lock is reclaimed after its deadline (logged `LOCK_RECLAIMED prev=… by=…`); every non-clean exit prints `SHEET_ABORTED rc=<n>`; the only bypass is a logged `LEASE_NO_LOCK="<who: why>"`. Older or extracted copies of the runner don't take the lock.
  **Lease target is required for a live run (#74, predictionTrading 570f8dbd; preflight skips it):** set `LEASE_SSH=<compute_status ssh_target>` and `LEASE_WORKDIR=<compute_status workdir>` for every run. If either is unset or empty, the runner refuses before any ssh call: `LEASE_REFUSE_NO_LEASE_SSH` / `LEASE_REFUSE_NO_LEASE_WORKDIR`, rc 3. It no longer defaults to `lease-d7` and `/home/cmlease/lease/<id>`. That old workdir default was wrong for every iteration lease (`/home/cmlease/owners/<slug>`) and split the `.runner.lock`.
  **Mirror pushes are six-checked (#73, predictionTrading c4a36cd6):** before it pushes a pin to the box mirror, the runner lists every object the push would send (`rev-list --objects <pin> --not <bases the mirror has>`). It refuses `LEASE_REFUSE_MIRROR_SIX_OID` (rc 8, nothing pushed) if any object is one of the four account blobs, sits at a restricted path in any version, or is the pin's blob at one. A rev-list or scan error, a timeout (`CM_REVLIST_TIMEOUT`, default 120 s), or no base on the mirror also refuses rc 8, fail-closed. A clean push logs `MIRROR_PUSH_SIX_OID_OK sha=<sha> new_objects=<n> bases=<…>` in the leg log. A pin already on the mirror (`MIRROR_HAS_PIN`) pushes nothing and is not re-checked. There is no bypass.
  **The guard covers pushes only.** Two other ways restricted blobs can reach a box: the mirror's seed, and anything fetched or read out of the mirror. On 12-13 all four account blobs were found in the mirror on d6, d7, d8 and jd. They came from the 12-06 full-history seed (OWNER-MIRROR-SEED-ONCE-1206), not from a push, and every main commit before the untrack (a9860f16, 12-11) carries them. Lease repos borrow the mirror through alternates, and `cmunit` reads it through group `cmmirror`. Until the purge (EP-MIRROR-RESTRICTED-PURGE-1213) has run on a box, any lease run or unit there could read them. **A fetch or clone out of a mirror must filter the restricted paths; an unfiltered fetch of a pre-12-11 commit is refused** (EP 831262c9), even box-local into a unit's outputs. After the purge, such a fetch fails on the missing objects, which is the intended result. A box restored from an older disk (regen2b, retained regen disks) carries the seed's copy too and needs the purge before it is re-enabled.
  **U legs survive a unit restart (predictionTrading fe7d2d57, EP-213-E2-GO-1212):** while it waits on a U leg, the runner watches the unit's systemd `ActiveEnterTimestamp`. If that changes (for example after a needrestart restart, see "Before enabling a box"), it prints `UNIT_RESTART_DETECTED leg=… prev=… new=… rearm=k/max deadline_in=…s` and moves the deadline to the new start + LEG_TIMEOUT + 180 s, extending the runner lock to match. After more than `LEASE_UNIT_REARM_MAX` restarts (default 2) it prints `UNIT_REARM_CAP`, stops the unit and fails the leg (`result=restart_cap`). The restart lines are copied into the leg's full log, whose header gains `restarts=<k>`. A restarted unit starts over and truncates its `stdout.txt` / `stderr.txt`, so the first run's output is lost. A restart that both happens and finishes within one 15 s poll is not seen. **Inactive gap (predictionTrading 4d405b13):** a poll can land between the stop and the start of a `systemctl restart` and read the unit as inactive. Before accepting a U leg's END, the runner re-reads unit-status once after 1 s and accepts END only if `ActiveEnterTimestamp` is unchanged and the unit is still not active. Otherwise it prints `UNIT_END_NOT_CONFIRMED` and takes the restart path (re-arm, counted toward `LEASE_UNIT_REARM_MAX`). If the re-read itself fails, it prints `UNIT_END_REREAD_FAILED` and keeps the first reading.
- **By hand:** run `/usr/local/bin/uv sync --frozen --extra dev` in the
  checkout, then `uv run --no-sync pytest ...`. The box's uv cache hardlinks
  the packages, so a first sync is quick.

Don't link another owner's `.venv`.

Go is on every pool box without a PATH change: `/usr/local/bin/go` and
`gofmt` are wrappers for `/opt/cm-toolchains/go1.26.10` (d6, d7, d8 and jd; regen2b
at its next pool start). They default `GOTOOLCHAIN` to `local`, so a `go.mod`
`toolchain` line never downloads another Go into the lease. A leg that sets
`GOTOOLCHAIN` itself or puts another toolchain first on `PATH` still wins.
When `/opt/cm-toolchains/gomodcache/current` is a directory, `cm-lease run`
sets `GOMODCACHE=/opt/cm-toolchains/gomodcache/current`, `GOPROXY=off`,
`GOSUMDB=off`, `GOFLAGS=-mod=mod` and `GOTOOLCHAIN=local`. These defaults use
the box's prefilled module cache without network or toolchain downloads;
explicit assignments in the job command override them. They are omitted when
that module cache is absent. Go's build cache stays under
`XDG_CACHE_HOME=<workdir>/.cache` (normally `.cache/go-build`), while the
prefilled module cache is shared by leases on the box.

Node is installed the same way: `/usr/local/bin/{node,npm,npx}` wrap
`/opt/cm-toolchains/node-v22.22.1` (node v22.22.1 and npm 10.9.4, matching the
portal's prod build host) on every pool box (d6, d7, d8, jd). Inside a lease workdir
the npm/npx wrappers default `npm_config_cache` to `<workdir>/.cm-npm-cache`, so
each lease gets its own npm cache and release removes it. Leases share the
`cmlease` user, so a shared `~/.npm` would let one lease seed packages for
another. An explicit `npm_config_cache` wins. The portal frontend gate is
`cd portal/frontend && npm ci && npx tsc -b && npm run build` on a normal lease.

Each lease may record up to `max_units_per_lease` units (8 on every box since 12-09), including failed
starts; use a fresh name for every start. `unit-read --path` returns the whole
file, up to `--max-bytes` (default and maximum 4 MiB). For a larger file it
writes the first `--max-bytes` bytes, then prints
`cm-lease: unit-read TRUNCATED: returned the first N bytes; …` on stderr and
exits with status **4**. Check the exit status before trusting or hashing the
output. Before 12-10 it cut the file at 4 MiB with exit status 0 and no
message. To read a big file, page it with `--offset N --max-bytes M`:
each call returns up to M bytes from byte N and prints
`cm-lease: unit-read offset=N bytes=K more=yes|no next_offset=N+K` on stderr,
so loop until `more=no`. Or use `--tar` (up to 64 MiB, refused above that),
which can't be combined with `--offset`. At most 2 readers per lease
and 8 per box run at once. Releasing the lease stops its units; `unit-read` works only while the
lease is held, so copy results out first.

The paths in a spec are what the unit sees. On disk, `unit-start` gives each
unit a private, root-owned directory and binds it onto those paths, so
`/var/lib/cm-lease-outputs/job1-<L8>/x` is stored at
`/var/lib/cm-lease-outputs/<lease id, 32 hex, no dashes>/<unit name>/job1-<L8>/x`
(the spec path relative to its output root, under the lease and unit names).

The hourly box sweep deletes a released lease's outputs
(`/var/lib/cm-lease-outputs/<lease id, no dashes>/`) six hours after the
lease's `release` audit entry. It never touches an active lease's outputs, and
it skips a directory a process still has open and retries it on the next run.
The low-disk rule that frees space early (under 30 GB) applies to workdirs
only, never to unit outputs. A `KEEP` file keeps them in either of two places:
- **the lease workdir** (`<workdir>/KEEP`): the self-serve route. Run
  `<run_prefix> touch KEEP` before release; it keeps both the workdir and its
  outputs;
- **the outputs top directory** (`/var/lib/cm-lease-outputs/<lease id, no
  dashes>/KEEP`): root-owned mode 0711, so the box operator places it, for
  example after release. The box operator can also place `<workdir>/KEEP`
  after release (the lease user's `touch` needs an active lease).
A `KEEP` or `OWNER.md` anywhere else, such as in a unit's own path, does not
count. Write who keeps it and until when **inside the `KEEP` file itself** (or
in a `KEEP.md` beside it). **Never write, overwrite or remove `<workdir>/OWNER.md`:**
cm-lease creates it at grant and records its device, inode and sha256 in the
release receipt, and `cm-lease purge` refuses once it has changed. On 12-14
(#5400) a hold note `tee`'d over it, then removed with the KEEP, left lease
`dda49894` sweepable but no longer purgeable. On 12-13 the #5616 cache was kept
after release as
`/var/lib/cm-lease-outputs/a9fbac52072044e4a2805e7da2004951/KEEP`.

### Cloud credentials

Plain lease jobs and units with host networking can both reach the VM
metadata server, so they act with the box's service account. Runs with
`--network none` and units with `"network": "none"` cannot reach it.

**OWNER-BROAD-DEFAULT-SA-1214:** every lease box moves to the project's
default compute service account (`3391082710-compute@…`, `roles/owner` plus
editor, `secretAccessor` and `aiplatform.user`) with scope `cloud-platform`.
The boxes switch one at a time, after a drain (see "Switching a box's service
account" below). Until a box has switched, it keeps its old account:
`lane-archive-reader` (read-only storage) on d6 and d8, none on d7 and jd, and
`rental-noroles` plus conditioned bucket grants on regen2b (stopped).

**Exposure, accepted by the Owner (EP 512c214f):** all leases on a box run as
the one `cmlease` user. Once a box carries the broad account, any
host-network lease job or unit there, from any holder, can mint a token that
reads Secret Manager values, changes project IAM or touches any project
resource. The box no longer enforces the "no reading `.env` / secret values"
rule; it is a rule of conduct only. There is no narrower variant:
`roles/owner` includes secret access. Never read secrets from a lease. A job
that must not hold these rights runs with `--network none`. A
replica-credential unit (`replica_ro`, `lane_ro`) holds the box account as
well as the replica login.

One standing exception (Owner rule OWNER-PGARCHIVE-READ-ALL-SA-1207): any
project service account, including lease boxes and rentals, may hold read-only
`roles/storage.objectViewer` on `gs://prediction-market-scalper-pg-archive`
without a per-box check. Never public, and never a write, delete or admin role.
Every other bucket or role still needs the check above.

## Lease SSH scope

The agent lease key (`ssh lease-<box>`, user `cmlease`) is for `cm-lease`
tenant commands only (EP-LEASE-SSH-SCOPE-1208). On the box, an sshd
`Match User cmlease` block forces `/usr/local/libexec/cm-lease-tenant-ssh`
for every `cmlease` login, and the root-owned file
`/etc/cm-lease-tenant-ssh.mode` selects the mode:

- **log**: every login writes one line to the journal
  (`journalctl -t cm-lease-tenant-ssh`) with the verdict it would get under
  enforce and only validated values: a known action, a canonical lease UUID
  (else `invalid`), a known program name (else `other`), simple first flags
  (else `?`) and the command length, never command text. Then the command runs
  as before, through the account's shell; `internal-sftp` is served by
  `/usr/lib/openssh/sftp-server`. Log mode is not perfectly transparent: the
  drop-in also turns off forwarding and `~/.ssh/rc`.
- **enforce**: only `sudo -n /usr/local/bin/cm-lease <run|runs|run-stop|unit-start|
  unit-status|unit-read|unit-stop> --lease-id <id> ...` runs, as an argument
  vector with no shell on the box. Refused with exit 3 and a message:
  interactive logins, scp/rsync/sftp, any other program, other cm-lease
  actions, an unquoted `; & | < > ( )`, newline or comment, and anything the
  box's shell would expand (`$`, backticks, globs, a leading `~`). A released
  lease has no node record, so `cm-lease run` itself refuses it; there is no
  way left to reach a released workdir with the agent key. A second
  `--lease-id` before the job's `--`, including an argparse abbreviation
  (`--lease`, `--lease=B`, `--l`), is refused, so the logged lease is the
  one cm-lease acts on.
- A **missing** mode file, or one that is not a root-owned regular file
  without group/other write access, counts as enforce: losing the file after
  cutover must not reopen direct SSH. The install writes `log` explicitly.

The lease sheet runner's mirror operations are the only other commands
enforce allows, each as one exact argv: `git-receive-pack
'/var/lib/cm-mirror/predictionTrading.git'` (the pin push) and `git
--git-dir=/var/lib/cm-mirror/predictionTrading.git cat-file --batch-check`
(the read-only probe; EP 923d0e1e). The wrapper runs them with command-line
`-c` overrides that switch off hooks, alternate-ref commands and auto-gc,
because the mirror is still writable by `cmlease` (M1: a separate push
identity and a root-owned mirror remain a follow-up). Any other git command,
another path, or an extra argument is refused.

What this means for jobs: pass a script, not a shell string (see the
`cm-lease run` section); if you must inline a command, quote it once for the
box, as the API's `run_prefix` examples do (`run_prefix bash -c "'cd x && pytest -q'"`).
Under enforce, a quoting slip is refused instead of running half of it on
the box outside the lease scope (the 12-09 ClockFix case). Bring files in
through the run's stdin (`git archive HEAD | run_prefix tar -x`) and take
results out through its stdout (`run_prefix tar -c results/x > x.tar`), not
scp/rsync.

Rollout, one step at a time: install the wrapper in log mode on every box,
collect at least 24 h of journal lines, publish the inventory of
would-refuse uses and the runner equivalent for each, then switch boxes to
enforce one at a time outside deploy windows, with a canary
`run --lease-id <live lease> -- true` and one refused `true` after each switch.
Rollback is writing `log` to the mode file; removing the drop-in and
reloading sshd removes the wrapper.

The force lives in sshd's configuration, not in `~cmlease/.ssh/authorized_keys`:
jobs run as `cmlease` and could rewrite a `command=` option in their own home.
Before installing, confirm (from the log-mode journal or `last`) that nothing
but agents logs in as `cmlease`; operators and the executor use other accounts.

`ForceCommand` overrides any `command=` option in `authorized_keys`. A key on
`cmlease` that was restricted that way (an rrsync staging key, say) gets the
wrapper instead: in log mode that is a plain shell. Before installing, list
`cmlease`'s keys and remove or move every restricted one; under enforce such a
key can only run cm-lease tenant commands. Mirror or staging pushes (for example
`git-receive-pack`) need their own account, not `cmlease`.

```sh
sudo install -D -o root -g root -m 0755 scripts/cm-lease-tenant-ssh /usr/local/libexec/cm-lease-tenant-ssh
echo log | sudo install -o root -g root -m 0644 /dev/stdin /etc/cm-lease-tenant-ssh.mode
sudo install -o root -g root -m 0644 deploy/cm-lease-tenant-ssh.sshd.conf /etc/ssh/sshd_config.d/50-cm-lease-tenant.conf
sudo sshd -t && sudo systemctl reload ssh
```

Check that the box's main `sshd_config` includes `sshd_config.d/*.conf`
before any other `Match` block, or the drop-in is ignored. Then check the
**effective** settings for this user, since an earlier matching block wins and
`sshd -t` does not show it:
`sudo sshd -T -C user=cmlease,host=cm-sessions,addr=35.245.98.146 | grep -Ei
'^(forcecommand|allowtcpforwarding|allowstreamlocalforwarding|allowagentforwarding|x11forwarding|permittunnel|permituserrc|permittty) '`
must show `forcecommand /usr/local/libexec/cm-lease-tenant-ssh` and every
forwarding control `no`.

sshd runs a `ForceCommand` through the account's login shell with `-c`. bash
started that way by sshd reads `~/.bashrc`, which jobs can write, before the
wrapper starts. So `cmlease` must have a root-controlled shell that reads no
startup file for `-c`: `sudo usermod -s /bin/sh cmlease` (dash), and check
`getent passwd cmlease` ends in `/bin/sh`. cm-lease itself never uses that
shell (`setpriv` and `runuser -u` run commands directly).

The wrapper runs `/usr/bin/python3 -I`: the `cmlease` home is writable by
jobs, so no user site directory or `PYTHON*` variable may load into it.

## Node installation

The planned installation surface is SQL/API, daemon and MCP, the standalone
executor service, and on each box the root-owned `/usr/local/bin/cm-lease`,
`/etc/cm-lease.json` (the filename expected by the script; the brief's
`.conf` name is not used), and the reap service/timer. Copy
`deploy/cm-lease.example.json` and set the capacity for each box, create the
workdir root and `/home/cmlease/owners` owned by the lease user, install the
root-owned script and config, and install/enable the
reap timer only as part of the separately coordinated deployment. Sudoers
must restrict access to this one script; review the shared-user trust boundary
before installing it. Configure the executor's environment and route file from
`deploy/cm-compute-executor.example.json`; keep credentials out of the repo.

The optional node `drain_ignore_datadirs` list names absolute PostgreSQL data
directories for long-lived services. The drain check reports each excluded PID and its exact data directory in
`ignored_pids`; other matching lane processes still prevent enablement.

For the deployer, after reviewing each box's limits and creating the parent
workdir, the node installation commands are:

```sh
sudo install -o root -g root -m 0755 scripts/cm-lease /usr/local/bin/cm-lease
sudo install -o root -g root -m 0755 scripts/cm-lease-pg /usr/local/bin/cm-lease-pg
sudo install -o root -g root -m 0644 /path/to/reviewed-node.json /etc/cm-lease.json
sudo install -o root -g root -m 0644 deploy/cm-lease-reap.service /etc/systemd/system/
sudo install -o root -g root -m 0644 deploy/cm-lease-reap.timer /etc/systemd/system/
sudo visudo -f /etc/sudoers.d/cm-lease
sudo systemctl daemon-reload
sudo systemctl enable --now cm-lease-reap.timer
```

Review `deploy/cm-lease.sudoers.example`: replace the unrestricted shared-user
entry with run and per-run control access for agents and enumerated management
access for the dedicated executor. The deployer must create the workdir root first and set
each node's `max_slots` to its reviewed pool limit. Install the executor using
`deploy/cm-compute-executor.system.service` and the
[key-install runbook](compute-lease-key-install.md). Its private environment
file supplies `CM_API_URL`, `CM_API_TOKEN`, and `CM_COMPUTE_EXECUTOR_CONFIG`.
The older user unit remains only for a coordinated rollback.
Install the pool JSON on the API host and set
`CM_COMPUTE_POOL_CONFIG`. Leave `cutover_ready` false and boxes disabled until
the freeze and drain checks above have been completed.
Install the updated node script before the executor: recovery from a lost
extension requires the node's `probe` command. An unreachable or uncertain
node never frees its reservation.

Idle, reclaim and expiry notices use the native board-push delivery channel.
The API counts an idle notice only after the recipient daemon reports that the
session observed it; failed or ambiguous delivery cannot authorize reclaim.
After the final reclaim notice is observed, at least ten more minutes must
pass before reclaim. The pool policy `reclaim_notice_grace_seconds` sets this
delay and the failed-delivery retry interval; it must be at least 600 seconds.
Release and expiry stop the slice even if the workdir cannot be safely cleaned;
`compute_status` includes the owner's 50 most recent released or failed leases,
and a specific older lease can still be requested by ID. Released leases show
`released_at`, `workdir_bytes` when measured, and `cleanup_skipped` when
cleanup was skipped; unavailable values are null.

`compute_status` lists only the caller's own queued requests under `queue`.
For the whole queue, read `queue_summary`: `depth`, `by_priority`,
`oldest_queued_at`, `oldest_wait_seconds` and `head`, the first ten queued
requests of any holder with holder, team, size, class, duration, `queued_at`
and `waiting_for`. `waiting_for` follows the scheduler's own order of checks:
`capacity on <boxes>` (with `held for an earlier request` when an earlier
request already holds those boxes), `no enabled box fits`, `session cap`,
`team soft cap`, `justification required`, or `grantable now on <box>`. A pinned
iteration request adds `(pinned to <box>)`, or `(unpinned from <box> after Ns)`
once `affinity_wait_max_seconds` has passed.
Purpose and justification are not shown. `compute_schedule` (the portal's
all-holder schedule) carries the same queue as `queued` bookings; its
`observed_at` says how current it is.

The schedule publisher sends each lease change to the portal as a full-table
snapshot. With `CM_COMPUTE_SCHEDULE_FOLD_DIR` set on the API (cm-manager sets
it), a backlog of at least `CM_COMPUTE_SCHEDULE_FOLD_MIN_PENDING` events
(default 10) is folded: every pending event but the newest is written, in
order, to `compute-schedule-fold-<first>-<last>.jsonl` in that directory and
marked `folded_at`, and only the newest is sent. Smaller backlogs are sent
event by event, `CM_COMPUTE_SCHEDULE_MIN_INTERVAL_S` apart.

With `CM_COMPUTE_SCHEDULE_BATCH=N` (2..50) the publisher sends pending events
oldest first as `{"events": [...]}` (each element the unchanged single-event
body), capped at 900 kB of request body, and marks delivered only the leading
run the portal acknowledges `appended` or `duplicate`; any error retries the
whole batch. Each batch logs `compute schedule batch: <n> events seq <a>-<b>,
<bytes> body bytes, acked <k> {status: count}`. cm-manager runs with batching
on (50) and folding off since 2026-12-08 07:29Z (#5251); the fold archives
from before stay under `~/.local/share/lease-owner/schedule-fold-1208/` until
their retention owner releases them.

Node slices use `cmlease-<32 hex digits>.slice` under `cmlease.slice`. Job
scopes use `CollectMode=inactive-or-failed`, and after a job exits the node
also resets any failed job scope. After `checkout_cleanup_grace_hours`
(default zero), one-off release removes the real directories `<workdir>/repo`,
`<workdir>/.cache`, and `<workdir>/<child>/repo` at exactly depth two. It does
not search deeper (`a/b/repo` stays). The workdir, child directories and their
other files, `OWNER.md`, `runs/`, logs and evidence remain. Iteration workspaces
remain for reuse. No cleanup directory may cross a filesystem boundary;
symlinked candidates are skipped and listed, never followed.

**A directory named `repo` at the workdir root or one level down is a
disposable checkout by contract (EP-LEASE-REPO-DISPOSABLE-1209): it is removed
at release whatever it holds. Never keep evidence under `repo/` or
`<child>/repo/`; put it in a `<child>/` of your own, e.g. `results/`.** The
generated `OWNER.md` and the grant notice repeat this rule.

**`runs/` is cm-lease's own record, not a holder directory (#114).** Each
`cm-lease run` creates `runs/<run_name>/` (`network`, `memory`, `rc`, `cmd`,
`lease_id`, `stdout.log`, and, only when `--junit` is given and names an existing
file inside the workdir when the job ends, `junit`, a copy of that file, e.g.
`--junit results/leg1.xml`). Read and copy from it, but never create entries
directly under `runs/`: tools that audit a lease's runs read the entries there
(the predictionTrading sheet runner's exit `LEASE_NETWORK_AUDIT`, when a network
mode was requested, checks the run-shaped entries from its anchor run onward). On
12-16 (#6353) a sheet that made `runs/Lv91` for JUnit, following the old "keep
evidence in runs/" advice, failed that audit; since predictionTrading 8a600ef7 such
a non-run-named entry is reported as FOREIGN instead.

Release records each candidate's device/inode and its parent's identity.
Cleanup stages it at the workdir root as `.cm-checkout-<lease-id>-<index>`
with a no-replace rename and verifies its identity before deletion. Each
candidate gets its own cwd busy check and durable retry progress; completed
candidates are not deleted or counted again when a sibling is busy or fails.
Existing single-checkout receipts keep their original staging names and scope.
`checkout_candidates` lists each relative `path`, `bytes_freed`, and `state`
(plus an `error` when applicable). `checkout_bytes_freed` and
`checkout_logical_bytes` remain totals across candidates; allocated bytes count
only last-link blocks unlinked, so hardlinks into the shared uv cache preserve
that cache. Cleanup state and accounting remain on the lease row and action
history. See
[checkout cleanup](compute-lease-checkout-cleanup.md) for the durable receipt,
cwd, inode and symlink guards, delayed retry and accounting semantics.

`sudo -n /usr/local/bin/cm-lease purge --lease-id UUID` is an explicit
management operation after owner review. It deletes the whole released
one-off workdir, including retained evidence, and requires the durable release
receipt plus the matching OWNER.md and directory inode. It accepts no path or
glob. Active leases, live process cwds, changed markers, symlink workdirs,
foreign-owned directories, filesystem boundaries and reusable iteration dirs
are refused. A stopped slice alone does not prove release. Old workdirs with
no durable release/marker receipt require separate operator review; purge
cannot infer ownership from their names. Traversal drops to the lease user
and uses directory descriptors without following symlinks. Receipts remain
under `/var/lib/cm-lease/checkout-cleanup` and in `/var/log/cm-lease.log`;
lost-completion retries report incomplete byte accounting rather than claiming
all freed space was measured. There is no agent sudo or compute MCP purge
surface, and release never automatically purges retained evidence.

An **iteration** workspace (`/home/cmlease/owners/<slug>`) is a reusable directory, so `purge` refuses it even after release and holder sign-off. Until purge accepts one (backlog #69), the operator clears a signed-off iteration workspace by hand, under the same guards: no active lease references it, no process has its cwd inside, and the holder (or its lead) has confirmed its evidence is copied off. Remove `repo/`, `runs/`, `.tmp/` and the run logs; keep `OWNER.md` and `.cm-lease-owner`, so a later `iteration=true` request still lands on a correctly owned directory. Post the freed bytes. (First used 12-11 for EF-Replay, 1,847,830,468 B.)

**When an iteration workspace is cleared (Lease-Owner rule, EP accepted 12-12, until #69 automates it):** an iteration holder's END says `keep until <time>` or `drop`. On `drop`, Lease-Ops clears the workspace as above; if the holder or its lead asks to keep run receipts, `runs/` stays. With no word, the workspace is dropped once no lease has used it for 24 hours: Lease-Ops mentions the holder 1 hour before, and a `keep` reply stops it. One-off leases are not affected; their checkouts are removed at release. File one-off checks without `iteration` so nothing is left behind.

### Before enabling a box

Enrolling a box takes three changes, and all three are needed:
- a pool entry in `compute-pool.json` (slots, `ssh_target`, overrides);
- an executor route in the executor's own config (it does not use the `lease-*` ssh aliases);
- the `lease-<box>` alias for operators.

The executor's enable loop then admits the box after its own drain check.

Before setting `enabled: true`, run these checks as the lease user. A box that lacks any of them accepts grants and fails them:
- `sudo -n cm-lease status` answers;
- `cm-lease-pg --pg 16` and `--pg 17` with `--timescaledb` run `select 1`;
- `go version` reports the wrapper's Go;
- `/usr/bin/python3.12` exists;
- the full `/opt/cm-toolchains` set is present: `py312-canonical` (its `bin/python` is 3.12), `uv-python`, `rust`, `cargo-vendor`, `protoc-25.3`, `gomodcache`, `go1.26.10`, `node-v22.22.1` and `typesense-27.1`. A system `python3.12` is not enough: on 12-07, jd was re-enabled with Go and Node only, and a `py312-canonical` lease landed there;
- `/etc/cm-lease.json` maps the `replica_ro` and `lane_ro` credentials (`unit-preflight` lists both under `credential_names`);
- the bare mirror `/var/lib/cm-mirror/predictionTrading.git` exists (without it the sheet runner falls back to cm-side packs and refuses uncached pins);
- the mirror resolves `main`;
- the mirror holds **none of the four restricted account blobs**: a presence-only `cat-file --batch-check` of their ids returns 0 of 4 (EP-MIRROR-RESTRICTED-PURGE-1213). A disk from before the purge still has them from the 12-06 seed; purge it first, with no promisor remote that could lazy-fetch the gap;
- the mirror **accepts a push**: one runner-shaped leg on a 2c smoke lease ships a commit the mirror does not have yet and logs `MIRROR_PUSH_OK`. Reading an existing pin is not enough: on 12-11, regen3 (a clone of regen2b's boot disk) passed a read-only smoke and then refused the first new pin push, so leases fell back to cm-side packs;
- `/home` has room for the first grants;
- `/home/cmlease/owners` exists as a real directory (owned by `cmlease`) with no symlink anywhere in its path, and one `iteration=true` smoke lease provisions its `owners/<slug>` workdir. One-off leases never touch it: on 12-11, regen3 (a fresh data disk bound at `/home/cmlease`) passed a one-off smoke and then refused the first iteration lease with `owners_root must be an existing absolute directory without symlinks`;
- every symlink under `/opt/cm-toolchains` and `/var/lib` resolves on the new box (`find /opt/cm-toolchains /var/lib -maxdepth 2 -xtype l` prints nothing). Targets on a separate data disk are not copied with a boot-disk clone: on 12-11, regen3's `py312-full-343a` pointed at a missing `/data/cm-toolchains-full`.
- the needrestart guard `/etc/needrestart/conf.d/50-cmlease.conf` is installed (sha256 `16687f1f…`, the same on every box), and `perl -c` passes on it. It sets `override_rc` to 0 for `^cmlease-`, `^cm-lease-` and `^postgresql`. Without it, an automatic Ubuntu security upgrade restarts any lease unit still linked to an upgraded library. On 12-12 at 06:43Z, a gcc-13 runtime upgrade on d8 restarted a unit 22/27 pairs into its run. The restart looked clean: `Result=success`, empty stderr, no END. It cost the holder about 100 minutes. Automatic upgrades stay on; lease units pick up new libraries at their next start.

On 12-07, regen1b was enabled without its private-PG step, and PRIVATE_PG legs failed with rc 127 for 13 minutes. Check `unit-preflight` (root) through the executor route.

A box enrolled for a fixed number of hours (regen3, 12-11) needs `stop_at` from the start (see below).

Record anything the box does differently from the d boxes, such as its OS release and its git and system-python versions. Lease owners need those facts to steer legs that depend on them.

### Draining a box before a scheduled stop

For a box whose VM stops at a fixed time, set `"stop_at": "<UTC>Z"` in its pool
entry. Since #59 the scheduler places no lease whose requested duration would
run past it, and `extend` refuses any extension past it (409 "box … stops at
…"). Live grants are never shortened, so the box is empty at the stop as long
as `stop_at` is no earlier than the latest live expiry. A malformed value
disables only that box. `long_max_seconds` and `enabled: false` (the 12-09
regen2b recipe) are no longer needed for a drain. `enabled: false` still works
as an immediate stop for new grants: `extend` on a disabled box is refused
("draining").

While a box drains, its `compute_status` pool row carries `stop_at`. A queued
request held off that box only by the stop says `<box> stops at <ts>
(draining, no grant that outlives it)` in `waiting_for`, and a request that
only that drain refuses is told so in its refusal (#95). File a shorter
duration, or file again once the box reopens.

### Switching a box's service account

A service-account or scope change needs the VM stopped (OWNER-BROAD-DEFAULT-SA-1214,
12-14). Do one box at a time, and never preempt a live grant:
1. The lease owner sets the box's `stop_at` (the drain gate above). If a live
   lease expires later than that, its holder keeps it to its expiry, and the
   stop moves to just after it.
2. The provider operator (CM) stops the box only once `compute_status` shows
   0 occupied slots and 0 pending actions on it and the release cleanup is
   done. Then it sets the account and scope and starts the box.
3. A box without a reserved static external IP gets a new IP on start. jd's
   was ephemeral on 12-14: promote the IP to static before the stop, or update
   the `lease-<box>` SSH alias and the pool `ssh_target`.
4. Lease-Ops runs the post-boot checks: the cm-lease sha and `unit-preflight`,
   the mirror and pins (restricted blobs still absent), the warm roots,
   toolchains, the sweep timer, SSH alias and host key, and the metadata
   account. It logs the box in RESOURCES.
5. After that readback, the lease owner clears `stop_at`.

Don't switch a box inside a compose or deploy window that needs it.

### Reserving a CPU pair for out-of-pool work

Some work runs outside a lease on specific CPUs of a pool box, such as a release row pinned to `6,14`. (A big agent window is not such work: request it as a justified lease, see above.) To hold the pair, add it to the box's `reserved_slots` in `compute-pool.json`, with a short `reserved_note` naming the row and its marker:

```json
{"name": "d6", "slots": ["0,8", "2,10", "5,13", "6,14"], "reserved_slots": ["6,14"], "reserved_note": "x12 row 14 LEASE_14 eb1d…"}
```

Leave the pair in `slots`. A reserved pair is never granted, and a lease already on it keeps running. That lease still matches the slot map, so the box is not quarantined and keeps placing on its other pairs. It can't extend, and `compute_status` lists it under `reserved_pending_drain` with its `expires_at`. Start the out-of-pool work only once that list is empty. To release the hold, remove the pair from `reserved_slots`. Caps keep validating against the full slot list, so neither step can invalidate the pool.

Don't hold a pair by deleting it from `slots`. On 12-07 and 12-08 that quarantined d6 and jd while a lease sat on the pair. A trimmed slot list can also fall below the box's caps; at 22:35Z that made the whole pool invalid and all API calls failed for about 2 minutes. Since 12-08 it disables only that box (`config_error`).

## Access decisions before widening

- **Separate executor identity:** Code and configuration are prepared; follow
  the [install runbook](compute-lease-key-install.md) in a separately approved
  deployment. Nothing has been installed. The d7 IAP/OS Login changes remain
  [a plan only](d7-lease-access-plan.md).
- **Separate executor API token:** Introduce a distinct executor credential,
  authenticate `/compute/executor/*` with it rather than the shared planning
  token, provision it only to the executor, and add authorization and rotation
  tests. Coordinate issuance and deployment after Owner's decision; the shared
  token remains the current implementation until then.
