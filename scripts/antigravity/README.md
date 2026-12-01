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
  UUID. The ordering record survives the brain checkpoint.

Missing child markers confer no authority. Real Google subagent behavior still
needs a live check; unknown shapes fail closed.

Startup restore attaches live daemon agy PTYs only. Dead or failed attaches
preserve the manifest row and refuse spawning; they never become `/bin/bash`.
Resume/revive, fork, handoff, rotation, workflows, staffing, launch pickers,
transcript reads and programmatic control remain later slices. Monitor and wait
admission refuses unsupported engines before registering an obligation.

## Local verification on cm-sessions

Rust tests run only through `scripts/cm-test-isolated`, with the labelled private
`CARGO_TARGET_DIR=$HOME/.local/share/antigravity-slice1/target` and two test threads.
The Rust fixture compiles a small process that owns its generated UUID, presence
FD and loopback metadata server. Its child hooks report through Unix IPC with
real peer credentials. Invented UUIDs are refusal cases only.

```bash
CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p cm-daemon --lib antigravity -- --test-threads=2
CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" CARGO_BUILD_JOBS=2 scripts/cm-test-isolated cargo test -p claude-manager-tui antigravity -- --test-threads=2
```

Python on cm-sessions is limited to ruff and py_compile. The monitor regression
suite is prepared here and runs as part of the Python lane command below.
No local test uses the live daemon.

## Plain runtime lane sheet

Coordinator: Swarm-Coord. Requires a fresh Compute-Manager/EP grant. Do not run
this smoke on cm-sessions or reuse an expired grant. The exact full SHA is in
the handoff DM. Staging pushes a `git archive` of that commit over SSH; there is
no remote git fetch, GitHub host key, or remote GitHub credential requirement.
`STAGED_SHA` records the archive's commit (the archive has no `.git` directory).

Prerequisites still needed:

| Where | Prerequisites |
| --- | --- |
| cm-sessions, transfer only | Exact commit in local Git; SSH access to the full granted alias; Bash, Git, curl, jq, tar, sha256sum; labelled `~/.local/share/antigravity-slice1/`; HTTPS access to nodejs.org during staging |
| Lane, staging | Linux x86_64 with glibc >=2.28; writable stage and enough disk for a Cargo workspace build/cache; installed Rust/Cargo toolchain supporting Cargo.lock, C compiler/linker and pkg-config; Python >=3.10 and uv (searched in `~/.local/bin` and `~/.cargo/bin`); Bash, Git, curl, jq, tar/xz, sha256sum/sha512sum, timeout and taskset; HTTPS to the pinned Google archive, PyPI and Cargo registries during staging |
| Lane, runtime | Prepared binaries/cache, repo `.venv`, bundled Node, `/proc` process/FD inspection, PTYs, Unix sockets, loopback TCP, process creation/termination and writable private runtime directory; granted two CPUs; no external service or login |

Node does not need to be installed on the lane. `stage-lane.sh` downloads and
checks the pinned Node 22.14.0 tarball on cm-sessions, ships it into the stage,
and verifies it again before extraction. agy 1.5.21 is installed by the manifest
installer inside the stage. All installs, venv, Cargo/uv caches, builds and
runtime artifacts stay in the labelled stage. No bubblewrap, user namespaces,
root access, planning database or real CM daemon socket is required.

Set `SHA` to the full reviewed commit from the handoff, then stage from
cm-sessions (this performs no local compilation or Python execution):

```bash
scripts/antigravity/stage-lane.sh f-devbox1-20261029.us-east4-b.prediction-market-scalper "$SHA" /home/lucas/.local/share/ag-slice1-lane 2,10
```

Every staging build inherits `taskset -c 2,10` and uses two Cargo workers.
Respect the rebooked staging deadline; stop and report if staging cannot finish.
No Rust tests run during staging. Dependencies install here; runtime does no
build or dependency download.

ONE runtime command, on the lane, with `SHA` set to that same full commit:

```bash
taskset -c 2,10 timeout --kill-after=15s 6m env CM_AGY_RUNTIME_LANE=1 CM_AGY_STAGE=/home/lucas/.local/share/ag-slice1-lane CM_AGY_EXPECT_SHA="$SHA" /home/lucas/.local/share/ag-slice1-lane/repo/scripts/antigravity/offline-smoke.sh
```

DB off: empty environment, empty planning API URL/token, scheduler disabled.
Only two agy sessions run. The Node runtime has a 240-second timeout; the whole
command has six minutes. The Python monitor admission regressions run first.
The scratch daemon uses a fresh HOME, private CM_DAEMON_SOCKET and private
XDG_RUNTIME_DIR. No Google credential files exist in that HOME.

Runtime HTTP endpoints are loopback: fake Gemini provider and each CLI's local
metadata service. Auto-update is disabled; external proxy-aware requests fail
at a closed loopback proxy. This plain runner does not enforce a kernel network
namespace/firewall. A grant requiring enforced external egress denial must
provide it at the lane level. Do not describe this as OS network isolation.

The command checks disabled spawn, fresh spawn, attach/render, real CM MCP
`ping` returning each session's uid, `list_sessions` transcript bindings,
different same-worktree conversations and forged-path refusal. It logs individual
PASS lines, SMOKE_PASSED/SMOKE_FAILED, rc and END_UTC. Python unittest counts are
separate. On failure, report the result without changing code.

Copy only `ag-slice1-lane/evidence/runtime-smoke.log` back to
`~/.local/share/antigravity-slice1/evidence/` before removing the entire remote
stage. Scratch processes/HOME are cleaned on normal completion and timeout;
the stage's target, venv, tools and caches are disposable. Retain the copied log
through review. No lane has been rebooked or run by this portability change.

## Acceptance status

| Acceptance | Evidence / remaining check |
| --- | --- |
| Fresh spawn, attach transport, binding and distinct same-worktree UUIDs | Verified here with real process-owned Rust fixture; official CLI/MCP/render combination needs runtime smoke |
| Model calls CM ping and gets its uid | Needs Python runtime smoke |
| Forged path, unclaimed UUID, unverified child/nested process | Verified here by daemon regressions; Google subagents need live check |
| Disabled host switch | Verified here; included in runtime smoke |
| Startup restore, later-slice refusals | Rust regressions verified here; Python monitor admission static checks here, runtime suite prepared |
| Out-of-order report and incarnation | Verified here by delayed-hook regression and checkpoint roundtrip |
| Existing Rust suites / non-test workspace check | Exact latest counts and baseline dispositions in handoff/evidence |
| Google-login Neon/modelName, settings and subagents | Needs Owner login |

`fake-model.cjs` and `screen.cjs` derive from AG-Design's 2026-12-01 probe in
`~/.local/share/antigravity-probe/logs/harness/`. No broad environment/request
dumps are retained. The terminal renderer is diagnostic text, not a screenshot
of the CM viewer. Existing unrelated baseline failures are recorded separately;
the lane sheet does not claim unrun Python or Google-login acceptance passed.
