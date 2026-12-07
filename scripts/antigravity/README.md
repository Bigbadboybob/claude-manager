# Antigravity slice 1

Only explicit fresh MCP `start_session(type="antigravity", label=..., prompt=...)`
launches are enabled. The host must opt in:

```toml
[antigravity]
enabled = true
binary = "/absolute/path/to/pinned/1.5.21/agy"
```

The default is off. CM checks the CLI version, Owner-completed onboarding,
sign-in/model availability through `agy models`, and installs its own shared
MCP entry and hook group before spawning. CM never accepts terms or reads,
copies, links or logs Google OAuth credentials. The installer changes only the
`claude-manager` entries in `~/.gemini/config/{mcp_config,hooks}.json`.
A hand-started agy has no CM tools without a CM uid. Launches disable CLI
updates. `install-pinned.sh /absolute/private/bin/1.5.21` verifies the official
archive's pinned sha512 and does not run `agy install`.

Default model/effort: `gemini-4-neon` / `xhigh`. Preflight accepts the listed
base model or its effort-qualified slug. Launch pins auto-approval, trusted
workspace, AI-credit overage off, artifact review policy and terminal sandbox
off. Google-login confirmation of those settings remains pending.

Initial prompts wait for this launch's CM MCP registry after the composer is
painted. CM authenticates the agy process and its loopback listener using the
same executable/ancestry/birth-time/log/CLI-local CSRF checks as binding, then
queries `GetMcpServerStates`. Exactly one `claude-manager` server must be
`READY` with `ping` and `list_sessions` loaded. Another session's schema cache
cannot release this gate. A 60-second readiness timeout leaves the prompt
untyped and records `antigravity_cm_mcp_not_ready` in its delivery receipt.
The wait occurs before acquiring the writer/restart gate. This prevents a
first model turn with no CM tools while MCP initialization is still pending.
The 60 s bound starts after the composer/paint wait, and is separate from
the later engine-turn confirmation deadline. Timeout leaves the agy process
available to attach, writes no prompt bytes and marks `prompt_delivery`
`unconfirmed`, with `submitted=false`, `attempts=0` and reason
`antigravity_cm_mcp_not_ready`; it does not retry delivery automatically.
`daemon.health.antigravity` exposes `mcp_readiness_timeout_seconds`,
`readiness_failure_total` and `readiness_failures` grouped by final reason
(including an unverified launch, session disappearance or replacement).
Counters last for this daemon brain's lifetime, survive session removal and
reset on brain restart. Pending polls and successful readiness waits do not
increment them.

## Hook provenance and restore

Hook binding requires all of the following:

- Own Session caller, exact full-transcript path, matching worktree, no symlink
  traversal and no competing live session's binding.
- Kernel Unix socket peer descended from the launched agy process, with the
  same kernel process birth time and CM holder incarnation. A nested independent
  agy process is refused. No client-supplied PID or timestamp authenticates it.
- The launched root holds the UUID's presence descriptor. Its own loopback
  ConversationService, authenticated with its CLI-local CSRF flag, identifies
  that UUID as the sole claimed root. Missing/ambiguous/child metadata fails
  closed. The CSRF flag is unrelated to the Google OAuth credential.
- Monotonic kernel hook-process birth ticks within that launch. Delayed older
  reports cannot roll back a newer binding. Equal ticks permit only the same
  UUID. The order and launch executable identity are captured/restored by the real
  `RestartRecord` sidecar. Device/inode and SHA-256 identity are pinned during
  preflight, so reloading the configured binary affects future launches only.

Preflight opens the configured native ELF once, copies it to an anonymous
sealed descriptor and runs both probes against that immutable image. Before
acknowledging either spawn backend, CM opens the actual `/proc/<pid>/exe` and
checks its source device/inode and the preflight image's SHA-256. A replacement
or overwrite is refused and the pending child is torn down before insertion
in the session registry. Cap wrappers get a bounded 5 s search for their agy
process; the wrapper itself cannot satisfy the check. Scripts are refused
because their interpreter image cannot establish this provenance. Old sidecars
without a hash restore without hook authority and need a fresh spawn.

Missing child markers confer no authority. Real Google subagent behavior still
needs a live check; unknown shapes fail closed.
An older sidecar without a trusted launch executable restores with no hook
authority; it needs a fresh supported spawn. Reloaded config cannot establish
authority for an already running process.

Startup restore attaches live daemon agy PTYs only. Dead or failed attaches
preserve the manifest row and refuse spawning; they never become `/bin/bash`.
Resume/revive, fork, handoff, rotation, workflows, staffing, launch pickers,
transcript reads and programmatic control remain later slices. Monitor and wait
admission refuses unsupported engines before registering an obligation.

## Local verification on cm-sessions

Rust tests run only through `scripts/cm-test-isolated`, with the labelled private
`CARGO_TARGET_DIR=$HOME/.local/share/antigravity-slice1/target`, two build jobs
and one test thread. Before selecting a filter on cm-sessions, grep its
fixtures for `python`, `python3` and `uv`, and exclude matching fixtures.
The Rust fixture compiles a small process that owns its generated UUID, presence
FD and loopback metadata server. Its child hooks report through Unix IPC with
real peer credentials. Invented UUIDs are refusal cases only.

```bash
CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p cm-daemon --lib antigravity -- --test-threads=1
CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p claude-manager-tui antigravity -- --test-threads=1
```

Python on cm-sessions is limited to ruff and py_compile. The monitor regression
suite is prepared here and runs as part of the Python lane command below.
No local test uses the live daemon.

## Fresh-HOME preflight regression

Official agy 1.5.21 creates a zero-byte ~/.gemini/config/mcp_config.json during
its first models command. The CM installer treats a missing or whitespace-only
MCP/hook config as an empty object. Malformed nonblank JSON is refused with the
file path and preserved byte-for-byte. The Rust fake CLI reproduces this real
models side effect, and a private Unix-RPC spawn test covers preflight through
installation and process-owned transcript binding without Python.

The Rust-only official-binary probe can be repeated on cm-sessions (no login,
no Python, isolated HOME/network):

```bash
CM_AGY_REAL_BINARY="$HOME/.local/share/antigravity-slice1/bin/1.5.21/agy" CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" scripts/cm-test-isolated bash -c 'set -euo pipefail; rustc --edition=2021 --test daemon/tests/fixtures/antigravity_preflight_probe.rs -o "$CARGO_TARGET_DIR/agy-preflight-probe"; timeout 30s "$CARGO_TARGET_DIR/agy-preflight-probe" --nocapture'
```

This only runs --version and models against a fake-key HOME. The runtime
MCP/terminal acceptance still runs on an authorized Python lane.

The Node-only MCP regression runs the official pinned agy with eager ping,
then feeds its real `Created At` / `Completed At` wrapped result through the
same `hasPong` function as the smoke runner, including a wrong-uid refusal:

```bash
CM_AGY_NODE="$(command -v node)" CM_AGY_REAL_BINARY="$HOME/.local/share/antigravity-slice1/bin/1.5.21/agy" CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p cm-daemon --test antigravity_fake_model -- --ignored --test-threads=1
node --test scripts/antigravity/*.test.cjs
```

The stub returns ordinary MCP JSON text; agy itself adds the wrapper. The
runner waits for owned process groups before removing scratch files, retries
concurrent-write cleanup failures, and retains cleanup diagnostics in the
single copied-back runtime log.
The real-agy suite also delays the stub's `tools/list`, waits on CM's actual
per-process readiness query, and checks that the first generated turn contains
the eager CM ping schema and returns the session's own uid.

The attach capture regression drives CM's real Rust attach stream with an
Antigravity-typed fake PTY that stays quiet for 11 seconds. It checks wire
delivery separately from the smoke client's consumption and screen rendering:

```bash
CM_AGY_NODE="$(command -v node)" CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p cm-daemon --test antigravity_attach_stream -- --ignored --nocapture --test-threads=1
```

Attach reads have no RPC idle deadline; EOF and errors end capture explicitly.
The final rendered reply is polled from the captured PTY, allowing repaint to
follow transcript persistence. Per-attach frame counts, bytes and errors are
kept in the copied-back diagnostic log.

## Plain runtime lane sheet

Coordinator: Swarm-Coord. A runtime attempt requires a fresh Compute-Manager/EP
grant. The full reviewed SHA is in the handoff DM. Build the runtime payload on
cm-sessions before requesting the lane; the lane never invokes Cargo, rustc,
cc or pkg-config and receives no target directory, toolchain or Cargo cache.

Prerequisites:

| Where | Required |
| --- | --- |
| cm-sessions, build | Clean checkout at the full reviewed SHA; Bash, Git, working Rust/Cargo and C linker, bubblewrap for scripts/cm-test-isolated, cached Cargo.lock dependencies, strip, readelf, ldd, sed, sort, tar/gzip and sha256sum; labelled private artifact root |
| cm-sessions, transfer | SSH to the full granted alias, curl, jq, awk, tar and GNU coreutils; HTTPS to nodejs.org during staging; the reviewed prebuilt bundle and its checksum |
| Lane, staging | Linux x86_64, system runtime libraries compatible with the shipped binary (listed in RUNTIME_ABI.txt; built on Ubuntu glibc 2.39), system Python >=3.10, uv at /home/lucas/.local/bin/uv or on PATH, Bash, Git, curl, jq, awk, tar/gzip/xz, GNU coreutils (including env, sha256sum/sha512sum and timeout) and taskset; HTTPS to the pinned Google archive and PyPI during staging; writable private stage |
| Lane, runtime | Prepared .venv and bundled cm-daemon/Node/agy; compatible dynamic runtime libraries; executable memfd with file sealing, /proc process/FD inspection, PTYs, Unix sockets, loopback TCP, process creation/termination; two granted CPUs |

No lane-side GitHub access, Cargo, Rust compiler, C compiler, pkg-config,
bubblewrap, user namespaces, root, Google login or real CM socket is needed.
Node 22.14.0 is shipped as a checksum-pinned tarball. The official agy 1.5.21
manifest installer runs inside the private stage without running agy install.

Set SHA to the full committed head from the handoff. On cm-sessions:

```bash
scripts/antigravity/build-bundle.sh "$SHA"
```

This uses CARGO_TARGET_DIR=$HOME/.local/share/antigravity-slice1/target and
CARGO_BUILD_JOBS=2, and builds only cm-daemon through scripts/cm-test-isolated.
The smoke uses the standalone daemon, so it needs no cm-holder or TUI binary.
The bundle contains the exact git archive, prebuilt stripped binary,
STAGED_SHA, runtime ABI record and payload.sha256. An outer archive sha256 is
also recorded. Keep this small deliverable for the lane and delete the private
build target after required checks. No Python runtime executes on cm-sessions.

After a new grant, stage from cm-sessions:

```bash
scripts/antigravity/stage-lane.sh f-devbox1-20261029.us-east4-b.prediction-market-scalper "$SHA" /home/lucas/.local/share/ag-slice1-lane 2,10
```

Staging verifies the bundle locally and remotely, verifies its payload, and
extracts the exact source archive. STAGED_SHA identifies the archive's commit;
there is no remote git fetch. Every remote command, including bootstrap,
transfer, agy extraction and uv venv/install, receives an empty inherited
environment with HOME, TMPDIR, XDG_RUNTIME_DIR, XDG_CACHE_HOME, XDG_CONFIG_HOME,
XDG_DATA_HOME and Python bytecode cache paths inside the stage. The uv binary
and system Python are read from their existing installed locations; caches,
venv, config and temporary writes go to the stage. Python installation accepts
binary wheels only, so it cannot start a source build. Staging inherits taskset
CPUs 2,10; it performs no build or Rust tests. Respect the granted staging
cutoff and stop/report failures without changing code.

ONE runtime command on the lane (SHA is that same full commit):

```bash
taskset -c 2,10 timeout --kill-after=15s 6m env -i PATH=/usr/bin:/bin \
  HOME=/home/lucas/.local/share/ag-slice1-lane/home \
  TMPDIR=/home/lucas/.local/share/ag-slice1-lane/tmp \
  XDG_RUNTIME_DIR=/home/lucas/.local/share/ag-slice1-lane/run \
  XDG_CACHE_HOME=/home/lucas/.local/share/ag-slice1-lane/cache \
  XDG_CONFIG_HOME=/home/lucas/.local/share/ag-slice1-lane/config \
  XDG_DATA_HOME=/home/lucas/.local/share/ag-slice1-lane/data \
  CM_AGY_RUNTIME_LANE=1 CM_AGY_STAGE=/home/lucas/.local/share/ag-slice1-lane CM_AGY_EXPECT_SHA="$SHA" \
  /home/lucas/.local/share/ag-slice1-lane/repo/scripts/antigravity/offline-smoke.sh
```

The runner verifies the prebuilt payload again. DB off: empty planning API
URL/token, scheduler disabled and no inherited credentials. Python monitor
regressions run first, then two agy sessions and one scratch daemon. The Node
smoke times out after 240 seconds; the whole command has six minutes. Each
process gets private HOME/temp/XDG paths. No Google credential files exist in
that HOME. No dependencies download or build occurs during runtime.

Only loopback HTTP endpoints are configured (fake Gemini and the CLI metadata
API). Auto-update is disabled and external proxy-aware requests fail locally.
The plain runner does not enforce a kernel network namespace/firewall; a grant
requiring enforced egress denial supplies that policy at the lane level.

The command verifies disabled spawn, spawn/attach/render, real CM MCP ping uid,
bound list_sessions rows, different same-worktree UUIDs and forged paths. It
logs individual PASS lines, SMOKE_PASSED/SMOKE_FAILED, SHA, affinity, rc and
END_UTC. Python unittest counts are separate. Copy back ONLY
ag-slice1-lane/evidence/runtime-smoke.log, then delete the entire remote stage
including binaries, venv and caches. Keep the copied log through review.

The 17:39Z and 18:24Z staging attempts never reached a build or runtime. Their
stages are removed. The follow-up metadata audit and uncertain paths left
alone are recorded in AG-Slice1's handoff and private evidence; no broad cache
cleanup is part of this sheet.

## Acceptance status

| Acceptance | Evidence / remaining check |
| --- | --- |
| Fresh spawn, attach transport, binding and distinct same-worktree UUIDs | Verified here with real process-owned Rust fixture; official CLI/MCP/render combination needs runtime smoke |
| Model calls CM ping and gets its uid | Needs Python runtime smoke |
| Forged path, unclaimed UUID, unverified child/nested process | Verified here by daemon regressions; Google subagents need live check |
| Disabled host switch | Verified here; included in runtime smoke |
| Startup restore, later-slice refusals | Rust regressions verified here; Python monitor admission static checks here, runtime suite prepared |
| Out-of-order report and incarnation | Verified here by checked sidecar save → fresh adopted cell → restore → delayed-hook refusal |
| Existing Rust suites / non-test workspace check | Exact latest counts and baseline dispositions in handoff/evidence |
| Google-login Neon/modelName, settings and subagents | Needs Owner login |

`fake-model.cjs` and `screen.cjs` derive from AG-Design's 2026-12-01 probe in
`~/.local/share/antigravity-probe/logs/harness/`. No broad environment/request
dumps are retained. The terminal renderer is diagnostic text, not a screenshot
of the CM viewer. Existing unrelated baseline failures are recorded separately;
the lane sheet does not claim unrun Python or Google-login acceptance passed.

## Restart smoke modes

`offline-smoke.cjs` also supports isolated restart checks when run on an
allocated compute lease with the private HOME, XDG paths, fake model, and
explicit binary paths used by the lane. With no extra flag it stops the two
sessions, stops and starts the monolith, and uses operator `session.revive`
from the durable archive. `CM_AGY_AUTO_RESTORE=1` instead stops the monolith
while its persisted manifest contains both active sessions, terminates only
its captured scratch descendants, and checks automatic startup restore without
revive RPCs. `CM_AGY_HOLDER_BINARY=/absolute/path/to/cm-holder` selects the
separate split case: the harness launches that holder with `--brain`, arms
monitors, and calls production `daemon.restart` while both agy processes live.
The modes save distinct PID, binding, and monitor receipts. These smoke tests
use fake credentials and a local model; they do not validate a live account.
