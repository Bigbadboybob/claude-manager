# Antigravity slice 1 and offline acceptance

Only explicit fresh MCP `start_session(type="antigravity", label=..., prompt=...)`
launches are enabled. The host must opt in:

```toml
[antigravity]
enabled = true
binary = "/absolute/path/to/pinned/1.5.21/agy"
```

The default is off. CM checks the CLI version, Owner-completed onboarding,
sign-in/model availability through `agy models`, and installs its own shared
MCP entry and hook group before spawning. CM does not accept terms or inspect,
copy, link or log OAuth credentials. The installer only changes the
`claude-manager` entries in `~/.gemini/config/{mcp_config,hooks}.json`.
A hand-started agy has no CM tools without a CM uid. All launches disable CLI
auto-update. `install-pinned.sh /absolute/private/bin/1.5.21` downloads the official
1.5.21 archive and checks its pinned sha512; it does not run `agy install`.

Default model/effort: `gemini-4-neon` / `xhigh`. Preflight accepts a listed base
model or its effort-qualified slug (the CLI lists `gemini-4-neon-xhigh`).
The launch explicitly pins auto-approval, trusted workspace, AI-credit overage
off, artifact review policy, and terminal sandbox off. Runtime confirmation
that every setting takes effect is still required; host opt-in is experimental.
Orchestrator model selection is refused in this slice.

Every hook event can bind the root conversation. A report must be self-scoped,
have the exact UUID-based full-transcript path, contain the session worktree,
and not claim another live session's conversation or traverse a symlink.
Explicit child/root markers are checked. Real subagent hook payloads remain a
live-login fact check: their shape is unknown, so the offline fixture cannot
prove child filtering for Google-login sessions.

Resume/revive/restore, fork, handoff, rotation, workflow binding, staffing
selection, picker launches, transcript reading, monitors, and programmatic
prompt/interrupt control are later slices. They refuse this engine; the initial
prompt uses CM's normal paste/Enter path. A raw attached terminal remains
interactive. The TUI can attach and render existing agy PTYs without offering
agy as a launch choice.

## Local checks (cm-sessions)

Rust tests must run via `scripts/cm-test-isolated`, with a private
`CARGO_TARGET_DIR` under `~/.local/share/antigravity-slice1/`. The new Rust tests
use a deterministic shell PTY executable to verify spawn/attach output,
shared-worktree separation, exact binding, generation changes, off-by-default,
preflight failures and preservation of unrelated config entries. They do not
execute the Python MCP server or hook. Python checks here are only ruff and
py_compile. The real agy `models` probe also runs with a throwaway HOME, fake API
key and no network; its effort-qualified model list informed preflight.

## Runtime lane sheet

Coordinator: Swarm-Coord. Runtime routing: Compute-Manager / EP's lq lane.
**Do not run the runtime smoke on cm-sessions.** Check out the exact CM SHA in
AG-Slice1's handoff DM; `git rev-parse HEAD` must equal that SHA before running.

Pre-stage, outside the offline run:

- The official checksum-verified agy 1.5.21 binary at
  `$HOME/.local/share/antigravity-slice1/bin/1.5.21/agy` (use `install-pinned.sh`).
- A repository `.venv` with `mcp_server/requirements.txt` and the Cargo registry
  cache for `Cargo.lock`. The runtime command does not install dependencies.
- Node, Rust/Cargo, git and bubblewrap. No Google account or login.

One command from the checkout:

```bash
timeout 20m env CM_AGY_RUNTIME_LANE=1 CM_AGY_BINARY="$HOME/.local/share/antigravity-slice1/bin/1.5.21/agy" CARGO_BUILD_JOBS=2 scripts/antigravity/offline-smoke.sh
```

DB off: no planning API URL/token, scheduler off, no database connection.
Network off: the whole build and runtime command runs through
`cm-test-isolated` in a new network namespace; only the fake HTTP server on
loopback is available. Maximum Cargo workers: 2. Runtime timeout: 240 seconds;
whole command timeout: 20 minutes. No real CM daemon socket is needed: the
harness starts its own daemon and caller in a throwaway HOME, launches two
sessions in one scratch git worktree, attaches to both, exercises real CM MCP
`ping`, and checks each uid in the fake model's tool result. It also checks
bound paths, rendered reply text, forged-path rejection and the disabled host
switch. No Google OAuth files are present in its HOME.

Evidence is copied to `~/.local/share/antigravity-slice1/evidence/`: runtime log,
MCP tool-result JSONL, session rows, raw PTY output and text renderings.
The script labels its artifact root and removes its private `lane-target/` on
exit. It terminates the scratch sessions, daemon and fake model and removes
its throwaway HOME. Retain the evidence through review.

`fake-model.cjs` and `screen.cjs` are adapted from AG-Design's 2026-12-01 probe
harness in `~/.local/share/antigravity-probe/logs/harness/`; the unsafe broad
environment/request dumps and host-specific paths from that exploratory
harness are deliberately absent. The terminal renderer is a small diagnostic
VT renderer, not a pixel screenshot of the CM viewer. A live Google-login
smoke remains necessary for Neon/modelName, real subagents, and first-run
permission/settings behavior.

The inherited Rust suite currently contains unrelated failures. The handoff
records the exact counts and baseline comparison; the runtime sheet does not
claim that unrun Python or Google-login checks passed.

Validation on 2026-12-01 (exact implementation SHA is in the handoff):

| Check | Result |
| --- | --- |
| New isolated Antigravity daemon Rust tests | 5 passed |
| TUI refuses Antigravity A-R before stopping it | 1 passed |
| Daemon suite, including integration targets | 2,292 passed, 9 failed, 10 ignored |
| Daemon integration tests alone | All 58 passed |
| Unchanged 35c2ab69 comparison | All 9 daemon failures reproduced; all 6 persistent TUI failures reproduced |
| TUI rerun with those 6 baseline failures excluded | 1,348 passed, 3 ignored; the earlier intermittent terminal-probe failure passed |
| Non-test `cargo check --workspace` | Passed |
| New Python files: full ruff; changed Python: E9/F; py_compile | Passed |
| Node and shell harness syntax checks | Passed |
| Official agy, fake-key/no-network `models` probe | Passed; lists effort-qualified Neon slugs |
| Real agy → Python CM MCP/hook runtime | Pending authorized lq lane; no Python runtime smoke on cm-sessions |
| Google-login/Neon and real subagent payloads | Pending Owner login |

Local focused Rust command:

```bash
CARGO_TARGET_DIR="$HOME/.local/share/antigravity-slice1/target" scripts/cm-test-isolated cargo test -p cm-daemon --lib antigravity -- --test-threads=2
```

Baseline failures and the explicit rerun exclusions are retained in the
handoff evidence. The initial full TUI run was also
retained (1,347 passed, 7 failed, 3 ignored) before the comparison/rerun.
