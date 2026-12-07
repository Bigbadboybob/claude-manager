# Tasks become board items only (S8)

Status: design draft, 2026-11-25 (Swarm-Coord); re-checked against main
81133284 on 2026-12-06 (S8-Lead, who owns it from now). Follows
[one-session-hierarchy.md §9](one-session-hierarchy.md#9-after-this-tasks-become-board-items-only)
and closes org-model close-out piece 5 (S7–S8,
[org-model.md](org-model.md) §13). Step 1 is built (edc64458; lifecycle fixes
in 53d0fcb7), step 2 is built (22db8e5c), and step 4 is implemented in shadow
(see below). Step 3 is built in the laptop TUI; step 5 is not built yet; §7 has the remaining plan and
its owner.

## 1. Where we are

The one-session hierarchy shipped (98e77d55, then reassign in fa72f402 on
2026-11-25). Sessions are placed, grouped, sectioned and controlled by the
org chart: member, manager, spawner. `session_scope = "manager_chain"` is the
default on every host, and `task_tree` is the rollback.

What still ties a session to a task is plumbing (re-checked 2026-12-06):

| Link | Used for today | Code |
|---|---|---|
| Task row → worktree | `start_session(task_id=…)`, `create_subtask` branch mode, `fork_session(task_name=…)` and `item_resolve(action="launch", task_id=…)` mint `cm-sub/<slug>-<task7>`. No `cm-ws/` branch exists yet | `daemon/src/worktree.rs::mint_task_worktree*` (:565–611) |
| Task row → brief | Prompt auto-delivery when `task_id` is explicit and `prompt` is empty | `mcp_start_session` (`prompt_source="task"`) |
| `agent_task_edges` | Lets a proposer spawn on the task it filed, and keeps a just-made subtask authorized before the TUI's tree push lands. The rollback scope's descendant check | `daemon/src/state.rs`, `control/auth.rs:123` (`task_in_scope`), `control/methods.rs:4527–4648`, `:12106–12266` |
| Task-bound workspace | Reaped-worktree self-heal and Alt+d cleanup. The terminal-task sweep closes sessions only under the `task_tree` rollback; under `manager_chain` it logs the sessions it keeps (`terminal_sweep.rs:223`), and `mark_subtask_done` returns `left_running` | `worktree::ensure_worktree_materialized` (:1196), `terminal_sweep.rs`, `methods.rs::sweep_task_sessions_scoped` |
| Task sub-view | **Changed since the draft.** Since 2026-12-04 (328b9ff7) the "Task" value of Alt+v is the Workspaces tree, placed by workspace anchors (member, then spawner); task parentage no longer places blocks (doc/sidebar-sections.md). Two task-tree readers remain: leader marks and Owner's ♔ fall back to `OrgIndex` (`parent_task_id` depth and live reports) when the org isn't live, and F6 task/worker nodes use `OrgIndex::has_reports` | `tui/src/app/tree.rs:105–135, 836–949`, `draw.rs:2042–2051`, `orgchart.rs:919–923`, `sidebar_plan.rs` |
| Task-object auth | `update_task`, `create_subtask`, `list_subtasks`, `set_subtask_status` and `mark_subtask_done` stay task-scoped in both modes | `control/auth.rs` |

Already in place that the steps build on:

- **Item launch.** `item_resolve(action="launch")` spawns a worker with the
  item as its prompt and makes it the holder, in the caller's checkout or in a
  named task's minted worktree (`daemon/src/items/rpc.rs::launch`, :665).
- **Spawn-time setup (#28).** `start_session(name=, channels=, board=,
  group=, epic=, items=, poc_of=, hire=)` runs with the caller's authority
  before the child's first message (`daemon/src/spawn_setup.rs`).
- **Workspace kinds.** Workspaces carry `org.workspace_kind`
  (`home` / `stream` / `ephemeral`, else unclassified) and the lifecycle guard
  honours it (`daemon/src/lifecycle_guard.rs:36`).
- **Org stamps.** `assistants::stamp_spawn` and `fork_org` stamp member and
  `acting_as` at spawn (`daemon/src/assistants.rs:233, 251`).

## 2. End state

- **Work is an item.** It has a brief, a holder (member or team), status,
  blockers and a board. A Planning task is the same row seen as backlog (O6,
  O7).
- **A checkout belongs to a member.** New checkouts are
  `cm-ws/<handle>-<ws7>` (org-model §5). `home` is the office, `stream` is a
  writing assistant's own checkout, and `ephemeral` closes with its work. The
  `cm-sub/` and `cm/` parsers stay forever, so old branches keep resolving.
- **A spawn names its work by item, not task.** Calls look like
  `start_session(item=N, …)`, `fork_session(item=N, …)` and
  `create_subtask(…)`. The last one becomes "create an item, optionally with a
  worker".
- **Control is the manager chain only.** Task-object checks become item
  checks: holder, manager chain, board admin.
- **The Task sub-view is a filter, not a layout.** Selecting a task or item
  highlights the sessions that hold or worked on it inside the org tree.

## 3. Steps

Each step ships and rolls back on its own. Only step 5 is irreversible.

1. **Item-first spawn (additive).** `start_session(item=N)` and
   `fork_session(item=N)` mint a member checkout. The member is the caller's,
   or the item holder's for a lead acting on its own board. The branch is
   `cm-ws/<handle>-<ws7>`, cut from the repo the item's project names. The
   brief comes from the item description. `task_id=` keeps working unchanged.
   The result reports `workspace_kind` and `item`. `item_resolve(action=
   "launch")` uses the same path instead of a task worktree. This is also
   org-model S6's "member workspace records and `cm-ws/` branches;
   `start_session(item=…)`" (close-out 4), and it reads the member at spawn
   time (§5, mid-operation spawns).

   **Built in edc64458 (2026-12-06).** Item spawns and item launch without
   `task_id` reserve a central `member_workspaces` row before filesystem work,
   persist the matching local manifest record, and move `creating → ready |
   failed`. These assistant checkouts are `stream`: closing an item does not
   close the assistant or reap its checkout. The API resolves caller/holder
   membership again immediately before spawn; a changed member refuses the
   spawn. Stored branch/base/path/daemon identity survive retries and handle
   changes, and recovery uses the workspace record before naming inference.
   Native items currently have no project field: a linked task's project wins,
   otherwise the board's root/coordinator project supplies the repo. Missing
   project/repo is an error. Item forks always cut at that repo's trunk;
   legacy task forks retain their source/base and attribution behavior.
   Holder changes remain solely in existing `items=[…]` setup/item launch.
   A reservation stays `creating` through argument preparation and spawn,
   then settles `ready` only after a successful spawn. Failure retains the
   checkout/branch for an explicit retry. Same-ID operations serialize in the
   brain; startup reconciliation retries each minute, failing reservations
   older than 10 minutes without an active mint or completing a restored live
   spawn. It also adopts current central states for local `creating` records,
   so a lost settle or reconciliation reply converges on the next check.
   An old brain keeps the existing taskless item-launch behavior; the new MCP
   payload attaches a legacy-checkout warning to both accepted launches and
   errors reporting a running child whose holder transfer failed.
   Rollout needs SQL 048 + API first, then brain and complete MCP payload;
   `item_spawn_v1` probing refuses old brains before any item spawn mutation.
2. **`create_subtask` → item.** All existing worktree modes still create
   the same task row and checkout. By default, a child whose actual task
   parent has a live item is placed active on that board in the same
   group/epic. Its “part of” link is the existing `parent_task_id`, exposed
   in board and exact-item reads; there is no second hierarchy. The caller
   itself holds the item as owner, with its centrally resolved `member_id`
   also recorded (S8-Lead, 2026-12-06). Holds remain session-keyed until S6;
   the member's main session does not receive the assignment instead.

   **Built in 22db8e5c (2026-12-06).**

   `place=False` opts out. No live parent item returns `item:null` without
   resolving or guessing a board. Missing descriptions and existing
   placement refusals retain the task and return `placement_warning`; no
   brief is invented. Placement runs under the adapter's task-write lock
   and unique live-link constraint, so retry/concurrent placement of one
   task returns one item. This does not deduplicate separate task-creation
   calls. The task status adapter (§7.1 of org-model.md) still translates
   `set_subtask_status` / `mark_subtask_done` into item transitions.

   A live parent item has an unarchived link, `archived_at:null`, and status
   other than `done` or `dropped`. Closed/archived parents return `item:null`
   with `placement_note:"parent item is closed"`, including when closure
   races the placement request. Non-launch TUI registration allows 75 seconds
   for the six sequential API budgets plus margin, under MCP's outer 180-second
   timeout. An unconfirmed result tells the caller to inspect `get_task`'s
   placement and `item_read` before retrying. Consolidating the authorization
   and placement call chain is follow-up work.

   `launch=True` uses step 1's item spawn path: an assistant gets the item's
   brief in a member `stream` checkout, and the caller retains its owner
   hold. Results gain `item:{board,n}`, `session_uid` and `worker`; the
   existing task/worktree/base fields keep describing the legacy task
   checkout, which is separate from the worker's checkout. The worker uses
   the caller's engine and the new task's inherited model/effort defaults.
   Without launch, `launched:false`. Launch refusal keeps task and item and
   returns `launch_warning`. Legacy TUI-owned callers can place but are
   refused launch; current sessions are daemon-owned (slice 10f).

   Daemon creation and TUI `task.register_agent_subtask` share one
   post-create helper. Old brain + new MCP retains legacy creation with a
   warning. Rollout: API first (no new SQL), then brain + complete MCP
   payload, and laptop TUI for TUI-served creation. No parameters are
   removed or made required. Legacy task forks keep their existing behavior.
3. **Task sub-view as filter (built).** The task layout itself is already gone (the
   Workspaces tree, 328b9ff7). What is left: a filter in the Workspaces and
   Team views, where `/` or a picker selects an item or task and dims every
   row that doesn't hold it or didn't work on it; the Alt+v label reads
   "Workspaces" instead of "Task" (the persisted `"task"` value stays, so old
   settings load); leader marks, Owner's ♔ and F6 leads read only org facts,
   and the `OrgIndex` task-depth fallback is removed (§1). The filter matches
   task bindings plus cached board item identity/title/links and holder
   session/member records, keeps rows in place and dims unrelated rows; Esc
   clears it. This is a laptop TUI release only.
4. **Item-scoped auth.** `update_task`, `mark_subtask_done` and
   `set_subtask_status` authorize on item holder, manager chain or board admin,
   and log where the old task check would have answered differently (shadow).
   It turns authoritative after a week of clean logs and Owner's go.

   Implementation: `9c355bb8` (plus headless compatibility tests in
   `89d6d888`; review fixes in `7b9a1c1d` and `3c347667`). The independent top-level `task_object_scope` setting in
   `~/.cm/daemon.toml` accepts `"task_tree"` (legacy only, no observation),
   `"shadow"` (default: legacy result, including exact errors, decides), and
   `"item"` (item result decides). Change it with `daemon.reload_config` or
   SIGHUP to the brain. Keep `shadow` throughout the observation week; only
   after the log review and Owner's go set `task_object_scope = "item"` and
   reload. Roll back to `shadow` or `task_tree` the same way. `session_scope`
   remains independent.

   Item authority reads live placement links, every holder role's member,
   that member's manager chain, and the board's explicit or inferred
   orchestrator/steward. A member's assistant has the same work authority;
   this grants no approval or session-control authority. Global permissions
   bypass in item mode; trusted Owner routes retain their existing bypass.
   A task with **no live item** falls back to that surface's old rule
   (`no_item_fallback`, S8-Lead decision 2026-12-06); an unavailable cold
   item cache is distinct (`item_cache_unavailable`). Reparenting checks
   both the task and its new parent. Unplaced/archived links grant nothing.

   Request threads build disagreement rows and enqueue them on a bounded
   1,024-row channel; a dedicated writer appends and syncs them outside the
   daemon state lock. The file is `~/.cm/task-object-scope.jsonl` (mode 0600),
   rotating before 10 MiB with three files total (active, `.1`, `.2`). Each
   disagreement names the caller, caller member, method, task/new parent,
   board/item IDs and numbers, old/new answers, reasons, mode and path
   (`native`, `TUI`, `direct`). Read all retained disagreements with:

   ```sh
   jq -c 'select(.old_answer != .new_answer)' ~/.cm/task-object-scope.jsonl*
   ```

   Agreements produce no per-call rows. Counters by method/path, including
   `no_item_fallback_agreements`, flush as one `type="summary"` row per hour.
   `daemon.health.task_object_scope_audit` exposes cumulative counts,
   `dropped` (lost/unconfirmed observations), `undurable`, `written` and
   `write_errors`. A nonzero drop or
   write-error count means audit coverage is incomplete and needs review
   before cutover. Preserve/export the rotated generations throughout the
   observation week. Writer failures also emit the complete row to stderr.
   Planned brain restart, re-exec/migration and holder-mode SIGTERM pause observation
   admission and drain for up to two seconds outside the state lock, including
   a `partial=true` summary for the current hour. An aborted restart resumes
   admission. On timeout, outstanding observations increment `dropped` and a
   stderr diagnostic records the unconfirmed count. A monolithic daemon
   retains its original default SIGTERM stop behavior and may lose queued
   audit rows or partial-hour counters on stop; it is the rollback path only.
   Every checkpoint row records `checkpoint_at`. A writer startup emits
   `type="coverage_resumed"`, `previous_checkpoint_at` (from the last row,
   when available) and `started_at`; an aborted restart also emits a resume
   marker when admission reopens. Observations between the checkpoint and
   resume timestamps are not recorded. Include every such gap in the week's
   review; a null previous checkpoint means its boundary is unknown.

   Deploy the API's read-only `GET /items/task-object-scope`, then the brain,
   MCP payload and laptop TUI. Item facts share the existing org-cache
   refresh gate, five-minute/org-event cadence and identity-bound
   `~/.cm/session-scope-cache.json` persistence. Failed/partial refreshes keep
   prior facts, including across brain restarts; shadow never adds an API
   dependency to authorization. The MCP direct-API path's new auth-only RPC
   (`task.object_scope_check`) and the TUI mirror cache the last advertised
   mode by daemon ID. An explicit unknown-method response identifies an old
   brain and retains legacy behavior. Transport failures and structured RPC
   errors (including a caller not yet in the registry) retain legacy behavior
   only if the last mode was not `item`; a known item-mode brain
   instead returns retryable `authorization check unavailable` (`conflict`).
   The TUI uses HostPool's Unix/SSH or authenticated TLS RPC route. Complete
   observation/enforcement requires the full client/brain rollout.
   The direct path's existing reparent guard remains fail-closed on rollback.
   `create_subtask`, `list_subtasks` and generic `task.scope_check` retain task
   scope and are follow-up work for steps 2/5.
5. **Retire task scope (irreversible, announced in #cm-general first).**
   - Remove `session_scope = "task_tree"`, `agent_task_edges` and the
     task→workspace binding as an auth input.
   - Keep the binding only as a display hint for old rows.
   - Drop the terminal-task sweep; Alt+d cleanup already keys on workspace.

   Existing task-bound sessions keep running; nothing is rebound.

## 4. What does not change

- Board items, groups, epics, holders and `place`. Holds still key on
  participant/session; member-keyed lifetime is S6 follow-up work.
- Planning stays a backlog view over the same rows.
- Reaped-worktree self-heal keeps working. It resolves the branch from the
  workspace record first, then from the old task naming.
- Backtests and cloud workers are neither members nor items (org-model §17).

## 5. Risks

- **Old clients that write tasks.** A Codex session started before step 1
  keeps its tool list. The adapter must accept `task_id` calls until those
  sessions are gone; it never removes a tool or adds a required parameter
  (`mcp_version.py` compatibility rule).
- **Rollback window.** Steps 1–4 roll back by config or by redeploy. Step 5
  is the boundary, so it needs a week on step 4 with no unexpected shadow
  differences, plus Owner's go.
- **Mid-operation spawns.** A child spawned while a reassign or promote runs
  can keep its old attribution. This was seen in fa72f402. Item-first spawn
  should read the member at spawn time rather than from the parent's stamp.

## 6. Open questions for Owner

1. Should a lead's `start_session(item=N)` on an item held by one of its
   reports spawn under the report (holder) or under the lead (caller)? The
   draft says holder, because work lands in the office that owns it.
2. Should the Task sub-view go away at step 3, or stay one more release as a
   fallback beside the filter?
3. Is "a week of clean shadow logs, then Owner's go" the right gate for
   step 5, the same as S7?

Swarm-Coord put these to Owner on 2026-12-06. Until Owner answers, the work
proceeds on these defaults, each cheap to change before its step merges:
(1) holder; (2) the Workspaces tree stays one more release beside the filter
(nothing to remove now that the task layout is gone, §3 step 3); (3) yes.

## 7. Plan (2026-12-06)

Owner restarted this work on 2026-12-06 with a dedicated owner, S8-Lead
(report to Swarm-Coord). Org-model close-out 3 (S5 profiles and `who`, board
item #97) and close-out 4 (S6 members survive replacement, #98) ride with it:
step 1 is S6's `cm-ws/` and `start_session(item=…)`, and step 4's holder
check reads S6's member holds once they land.

What close-out 3 and 4 still need (audit of main 55729fad):

- **S5 (#97).** Profiles are hand-set only (`title`, `mandate`,
  `focus_pinned`, `focus_note`; `dispatch/org_db.py:285` leaves `focus`
  "derived from S5"). Missing: the derived profile (focus, past work from
  items, epics, receipts, `report_done`, commits and tags), staleness
  display, `who` and `org(view="directory")`, and F6's `/topic` highlight
  (F6 `/` matches labels and handles only).
- **S6 (#98).** C1 occupancy is merged (`6e42aa82`) and C1b admission
  hardening is merged (`d3fe13c6`), with admission off by default. C2
  (`ce214275`, `b3076c05`) captures durable main-seat bindings behind
  `CM_MEMBER_CONSUMERS=off` (the API default). When enabled after every daemon
  advertises `occupancy_v1`, occupancy/rebind atomically retarget holds,
  board/gate authority, existing launch scope and pending pushes; all existing
  consumers keep using the committed PID assignments. Assistant delegation is
  preserved. SQL 051 has a marker-gated metadata backfill. Off-mode board and
  item-detail responses are tested byte for byte through a capable replacement;
  old clients need no new parameters. Re-review fixes (`5d8d536f`, `68eddb54`)
  resolve reopened holders, launch grants and pushes from durable member
  identity, and accept current-incarnation receipts independently of exit
  observations. Every API schema start, including with consumers off, has a
  configurable `CM_SCHEMA_INIT_TIMEOUT_S` deadline (default 120 seconds);
  timeout fails startup and releases the schema guard.
  C3 (`51f7e6eb`, `b66e2f88`, `7836b2e9`, pending review) adds API-authored
  cached handle routes, qualified body mentions, member channel/public follows
  and durable per-entry handover. `CM_MEMBER_CONTINUITY=off` is the API default;
  enabling needs C2 on plus `member_continuity_v1` on every daemon, including
  the messaging coordinator and each rollback pin. SQL 053 is additive and
  idempotent. Deploy API/SQL, brains and MCP together before enabling; no TUI
  payload or required tool parameter changes. `org(action="handover", member=...)`
  reads pending responsibility; optional `decision`, `entry_id`, `reason` and
  `request_id` accept it or hand it back. Pending pushes pause, affected items
  show `handover`, and board alerts reach the manager. Private DM history stays
  with its PID audience. Monitor/job/workspace decisions never stop or delete
  anything. OFF parity and ON/OFF mutations cover the real routing/checklist
  paths; same-UID recovery, continuous Persistent/Fresh, API/brain restarts and
  replacement during unfinished handover retain their distinct identities.
  Review fixes (`cde94919`, `2b7b0f56`) preserve v2 checkpoint bytes while OFF,
  gate v3 on rollback support, keep assistant-targeted checklists intact during
  main replacement, derive first-activation channels from incarnation history,
  and route third-party `owner_blocked` transition alerts to the manager too.
  `cm-ws/` workspaces and `start_session(hire=…)` are built.

Lanes. Every lane is a Codex Sol worker in its own worktree; tests run on a
compute lease; S8-Lead reviews and merges to main. Start times depend on
Codex capacity on cm-sessions, which is thin until 2026-12-10 07:30Z.

| Lane | Work | Start | Merged by |
|---|---|---|---|
| A | Step 1: `start_session(item=N)`, `fork_session(item=N)`, `item_resolve` launch on the same path; member workspace records and `cm-ws/<handle>-<ws7>` | 12-06 evening | 12-07 12:00Z |
| B | Step 4: item-scoped auth for `update_task`, `mark_subtask_done`, `set_subtask_status`, in shadow, with a difference log | 12-06 evening | 12-07 06:00Z |
| C | S6 (#98): incarnations and fencing, member-keyed holds with all consumers, push retargeting, `@handle`, handover checklist | 12-07 morning | 12-08 18:00Z |
| D | S5 (#97), agent side: derived profiles, staleness, `who`, `org(view="directory")` | 12-07 morning | 12-08 12:00Z |
| A (again) | Step 2: `create_subtask` → item, optional assistant with a `stream` checkout | after step 1 | 12-08 06:00Z |
| E | Step 3 and S5's F6 part, one laptop TUI change: item/task filter, "Workspaces" label, org-only leader marks, F6 `/topic` via `who` | 12-08 | 12-09 06:00Z |

Then one consolidated deploy with Owner's OK, hub first: cm-manager (API and
brain), cm-sessions, f-sessions, then the laptop daemon and a TUI installer
that Owner runs (doc/TUI_RELEASES.md). Target 12-09 18:00Z; it slips to 12-10
if capacity does. Step 4's shadow week runs from that deploy; step 5 is
2026-12-16 at the earliest, after Owner's go and a #cm-general notice.
