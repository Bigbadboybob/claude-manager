# Compute lease class `unit`: long-lived services inside a lease

Status: design, 2026-12-06. Owner rulings: OWNER-EVERYTHING-ON-LEASES-1206 and
OWNER-RUN4-NO-LEASE-EXCEPTION-1206. Work runs on leases only. A job that needs a
detached service and a database credential gets them from the lease system
itself, not from a wider `cmlease` sudo grant or a direct-path exception.
Operator: Swarm-Coord. Policy and capacity: Compute-Manager. Policy sign-off: EP.

## Problem

`cm-lease run` executes one command per call, inside a per-call scope in the
lease slice, as the job user `cmlease`, with no credentials. Run-4's START
(`start-full.t.sh`) needs three things that model cannot give:

1. two detached system units (the run and a memory sampler) that outlive the
   ssh call for ~4 h and are stopped or queried later;
2. the units run as a dedicated non-login box user (for example `cmunit`);
3. the run reads the replica through a `replica_ro` environment file.

Separately, `max_slots_per_lease` (4), `max_slots_per_session` (8) and
`max_slots_per_team` (12) are global. A single-purpose box such as regen2b
(44 slots) cannot be leased whole.

## Design

### 1. Per-box policy (API, `compute-pool.json`)

Status: per-box `policy_overrides` implemented for Phase 1; `unit_class` below
remains Phase 2 design. Deployment requires independent review.

A box entry may carry `policy_overrides` with any of `max_slots_per_lease`,
`max_slots_per_session`, `max_slots_per_team`, `long_max_seconds` and
`mem_gb_per_slot`. Each slot cap must be between 1 and the box's slot count;
`mem_gb_per_slot` must be a positive integer. Request sizing uses the target
box's memory value and the global `cpus_per_slot`. `long_max_seconds`
must not exceed `absolute_max_seconds` or the node's `max_duration_seconds`.
Run 4 needs about 18000 s. An override applies only to leases placed on that
box. A request whose size fits only under an override is placed only on boxes
that grant it. Unknown keys are refused at load (503 with a clear message, as
today).

A box entry may also carry `unit_class`:

```json
"unit_class": {"user": "cmunit", "credentials": ["replica_ro"]}
```

Only boxes with `unit_class` accept `class: "unit"` leases. Each credential
name is approved by EP/Owner and recorded with its ruling id in the pool-config
change note. The API never sees credential contents.

### 2. Lease request and grant

`compute_request` gains `lease_class` (`"job"` default, or `"unit"`) and
`credential` (optional, unit class only). The API refuses:

- `unit` on a box set where no enabled box has `unit_class`;
- a credential that is not in a candidate box's `unit_class.credentials`.

Placement filters candidates to boxes that allow the class and the credential.
The lease row stores both fields. Grant passes them to the node:

```
cm-lease grant ... --class unit [--credential replica_ro]
```

The node refuses unless its own `/etc/cm-lease.json` has a matching `unit`
section (below). The node and the API must both allow it: defence in depth,
and a pool-config mistake alone cannot grant a credential.

### 3. Node configuration

The earlier `lucas` user and home/output-root example is superseded. Use the
dedicated-account recipe in `doc/compute-unit-lease-phase1_5-deploy.md`.

`/etc/cm-lease.json` gains:

```json
"unit": {
  "user": "cmunit",
  "credentials": {"replica_ro": "/etc/cm-lease/credentials/replica_ro.env"},
  "output_roots": ["/var/lib/cm-lease-outputs"],
  "max_units_per_lease": 4
}
```

- Credential files: root-owned, mode 0600, under `/etc/cm-lease/credentials/`.
  They are installed by the operator from the existing lucas credential file
  on that box, by copy, never printed. `cm-lease` refuses a credential path
  outside that directory or one not owned by root with mode 0600.
- `output_roots`: the only prefixes a spec may name for
  StandardOutput/StandardError, WorkingDirectory, or created run dirs.

### 4. Node actions

All three are reachable through the agent route (`cmlease` sudoers gains
exactly these three verbs), and each is validated against the lease record:

```
cm-lease unit-start  --lease-id ID --spec PATH --spec-sha256 HEX
cm-lease unit-status --lease-id ID [--name NAME]
cm-lease unit-stop   --lease-id ID --name NAME
```

`unit-start`:

1. Load the lease record and refuse unless `class == "unit"`, the lease is
   configured, unexpired, and under `max_units_per_lease`.
2. Read PATH, which must be a regular file inside the lease workdir and not a
   symlink. Its sha256 must equal `--spec-sha256`, the GO'd hash, so what was
   reviewed is what runs.
3. Validate the spec (JSON). Allowed keys:
   - `name`: `[a-z0-9-]{1,40}`.
   - `argv`: the first element is an absolute path, not under the workdir
     unless it is a sealed copy, with no NUL.
   - `working_directory`: under `output_roots` or the workdir.
   - `environment`: a map of non-secret variables; names matching
     `(?i)token|secret|password|key|dsn` are refused.
   - `stdout` and `stderr`: `append:` paths under `output_roots`.
   - `credential`: must equal the lease's credential.
   - `runtime_max_seconds`.
   Any other key is refused. No free-form systemd properties.
4. Start the service:
   `systemd-run --unit=cmlease-unit-<lease8>-<name>.service --slice=<lease slice>
   --uid=<unit.user> --gid=<its group>`, with:
   - `--property=RuntimeMaxSec=min(spec, lease expiry − now − 60)`
   - `--property=KillMode=control-group`
   - `--property=MemorySwapMax=0`
   - `--property=EnvironmentFile=<credential file>` (systemd reads it as root;
     the caller never receives it)
   - the spec's WorkingDirectory, Environment and StandardOutput/StandardError

   CPU and memory limits come from the lease slice (AllowedCPUs, MemoryMax),
   which the service inherits and cannot widen.
5. Record unit name, spec sha and start time in the lease record. Audit
   `unit-start` with the spec sha.

`unit-status` returns these systemctl fields for each unit in the lease:
- LoadState, ActiveState, SubState, Result
- ExecMainStatus, MainPID
- MemoryCurrent, MemoryPeak
- ActiveEnterTimestamp and the exit timestamps

It also returns the unit cgroup's `memory.stat` and `memory.events`. It never
returns environment. `unit-stop` runs `systemctl stop` on a unit named in the
record.

### 4a. Run-4 requirements (RL-Lead 17:04Z; EP folded them in 17:08Z)

- **Sealed exec script.** A spec may give `exec_script: {path, sha256}`
  instead of argv[0]. The path is a regular file in the lease workdir.
  `unit-start` copies it to a root-owned, read-only staging path under the
  lease's state dir. It checks the sha on the copy, so the file can't be
  swapped between check and use, and execs that copy. RL's pre-START checks
  (pins, LoadState, free memory, checker, mkdirs) live in this one script,
  which then `exec`s the supervisor. A refusal is a fast non-zero unit exit.
- **Two units per lease** (run plus memory sampler). Covered by
  `max_units_per_lease` (default 4). Each unit may name a sub-cpuset of the
  lease (`allowed_cpus`, a subset of the lease pin) and a smaller `memory_max`
  and `nice`. It can never exceed the lease slice.
- **Staging sha-pinned files.** A spec may list
  `stage: [{src, sha256, dest, mode}]`:
  - `src` is a regular file in the workdir, not a symlink;
  - `dest` lies under `output_roots`;
  - the copy is written as `unit.user` with O_EXCL (never overwriting) and
    0600/0644 modes only;
  - the sha is verified after the copy.

  Directories named by `mkdirs` (under `output_roots`, created as
  `unit.user`) are created first. A spec whose run dir already exists is
  refused, matching START's own mkdir guard.
- **Named-file reads.** `cm-lease unit-read --lease-id ID --path P
  [--max-bytes N]` (agent route, read-only) returns a file under the paths
  that lease's started units declared in `stage`/`mkdirs`/`stdout`/`stderr`,
  capped at 4 MiB per call. `unit-read --tar DIR` returns a tar of such a dir
  (capped at 64 MiB). Paths are resolved with O_NOFOLLOW at each component;
  nothing outside those trees, nothing else under `output_roots`.
- **Long lease.** The per-box `long_max_seconds` override above, with the
  whole box via `max_slots_per_lease`.
- **No ssh from a lease to other hosts.** PRESTART's vmstat over ssh to the DB
  host is replaced by a DB-side read in the wrapper (EP 17:08Z), with ZS
  checking the guard. The class grants no outbound ssh keys.

### 5. Lifecycle

- **Release / reap / expiry:** stopping the lease slice stops every unit in it
  (control-group kill), so no unit outlives its lease. `probe` treats a unit as
  lease residue, as it already does for job scopes.
- **Extend:** an extend does not lengthen a running unit's RuntimeMaxSec.
  The spec should ask for its full need up front; the doc for agents says so.
- **Idle sampling:** unchanged. Units live in the lease slice, so the slice
  cgroup's CPU counts them.
- **Workdir purge on release:** unchanged. Unit outputs go under
  `output_roots`, not the workdir, and are never purged by the lease system.

### 6. Agent tools

- `compute_request(..., lease_class="unit", credential="replica_ro")`
- `compute_unit_start(lease_id, spec_path, spec_sha256)`: the spec is first
  copied into the lease workdir by the caller, the same as any input.
- `compute_unit_status(lease_id, name=None)` and `compute_unit_stop(lease_id, name)`

They route through the lease's `run_prefix` (`ssh lease-<box> sudo -n
/usr/local/bin/cm-lease unit-…`), so the executor does not change.

## Security notes (for the independent review)

- **New grant 1:** `cmlease` may ask root to start a service as `unit.user`
  with a credential. This is bounded by:
  - a unit-class lease, granted only on boxes whose API config *and* node
    config allow it;
  - a spec whose sha the caller must name, with an argv the spec fixes and no
    free-form properties;
  - CPU and memory capped by the lease slice;
  - runtime capped by lease expiry.
- **Residual risk:** whoever can write the spec can run arbitrary code as
  `unit.user` with that credential. The control is the GO on the spec hash.
  That makes unit-class leases suitable only for boxes where `unit.user`
  already holds that credential today (regen2b: lucas does).
- The credential file is never readable by `cmlease`; systemd injects it. A
  running unit can read its own environment, which is inherent.
- Refusals are fail-closed with a reason; every action is audited in
  `/var/log/cm-lease.log` with the spec sha.

## Tests (run on a lease, never on cm/f-sessions)

- **API:** override bounds and placement; unit class and credential
  allow/refuse; the request fields round-trip.
- **Node:** spec sha mismatch, symlink spec, path outside the workdir, refused
  keys and env names, output outside the roots, credential not in node config,
  a credential file with the wrong mode or owner, unit count cap, a job-class
  lease refused.
- **Lifecycle on a disposable lease** (`unit.user` = a throwaway user and a
  dummy credential file): start, status, stop; release kills a running unit;
  expiry kills it; RuntimeMaxSec is clipped to expiry; the slice's
  AllowedCPUs and MemoryMax are applied inside the unit; status never shows
  env.

## Phase 1: today's minimum (OWNER-RUN4-LATENTS-TODAY-1206)

Target: live on regen2b ~21:00–21:30Z. Phase 1 is the node gate plus per-box
caps. No API lease class yet.

- **API:** only the per-box `policy_overrides` (§1), including
  `long_max_seconds`. regen2b gets 44 slots per lease/session/team and
  18000 s.
- **Node:** `unit-start`, `unit-status`, `unit-stop` and `unit-read`, with a
  sealed `exec_script`, `stage`, `mkdirs`, `allowed_cpus`, `memory_max` and
  `nice` (§4, §4a). The gate is the node config's `unit` section, present on
  regen2b only. Any lease on that box may start units. Acceptable today
  because regen2b is single-purpose and whole-box leased; Phase 2 moves the
  gate to the lease record.
- **Agent route:** cmlease sudoers on regen2b gains the four `unit-*` verbs.
  Callers use `ssh lease-regen2b sudo -n /usr/local/bin/cm-lease unit-… `
  (no MCP tool yet).
- **Release and expiry** stop units through the slice, unchanged.
- **Base:** the node change is made on main's `cm-lease`. Before regen2b runs
  main's `cm-lease`, the implementer confirms it works with the deployed
  executor and API (167bc287 era).

**Deferred to phase 2:**
- `lease_class`/`credential` on the lease record and API, and the MCP tools;
- the class sampler;
- EP #5044's extras: rows' `systemd-run --user`, a GCS write credential for
  row 15, cmlease reads on `$BOX_KIT`.

## Rollout

1. Implement on a branch (Codex Sol). Run the tests on a lease. Independent
   security review.
2. Owner yes on the regen2b `replica_ro` unit_class entry (credential and user).
3. Deploy the API to cm-manager, then the node `cm-lease`, unit config and
   credential file on regen2b. Other boxes get the new `cm-lease` with no
   `unit` section, so unit class is refused there.
4. Smoke test on regen2b with a no-op spec, then run-4 START-t5 re-cut as a
   sealed unit spec.

Rollback: remove `unit_class` from the pool config (new unit leases refused at
once), release the unit leases, and reinstall the previous `cm-lease`.
