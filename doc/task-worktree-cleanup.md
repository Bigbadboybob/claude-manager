# Closing tasks and reclaiming worktrees

In the work view, **Alt+D** opens the completion dialog for the selected task:
the task of the focused session, or of the focused workspace row (the sidebar
has no task subheaders since 2026-11-05; a workspace row stands for its task).
**Keep worktrees** is the default. Use Tab or the arrow keys to select
**Reap this task + descendants** and press Enter after the host previews arrive.
The dialog names live sessions in the cleanup family. Sessions on unfinished
descendant tasks stay open by default. Press **i** to include the listed
unfinished-task sessions in the close. Approval
covers those session IDs only; sessions appearing later stay open. Enter marks
the task done after a fresh host check of session identity and task status;
missing or unverifiable tasks keep their sessions. A failed check keeps local
sessions out of the reap too. The owning hosts reap in the background with the same safety
checks. The status bar shows progress (`⟲ cleanup:
scanning`, `reaping 2/5`), and you are notified only if a checkout was kept or a
host failed (a host that never accepts the request within 2 minutes counts as
failed); a clean finish is a status line. Paths and reasons that have arrived
are shown while the dialog is open; j/k scrolls them. Escape cancels before
submission. The Keep choice also waits for the preview so it can name the
sessions being closed and resolve any task that owns the workspace.
Cleanup never closes bash or shell sessions, even when they belong to the
selected task or workspace. A session kept at preview remains kept for this
operation even if its task finishes before cleanup runs.

**Alt+Shift+w** opens the same choice for closing a workspace. Its preview also
lists unfinished-task sessions, which stay open unless included. Closing a
workspace does not mark its associated planning tasks done: any nonterminal
task still protects its checkout. For task completion and cleanup, use Alt+D
on that task's workspace row or one of its sessions. Plain Alt+w retains its
existing close-session behavior (on a workspace row in the Workspaces sub-view
it closes that task's sessions and leaves shells). A workspace shared by
several tasks requires focusing a session of the task to complete before
Alt+D; cleanup never guesses which one to complete.
For an exited worker whose viewer binding is missing, Alt+D resolves a single
associated task from the host's checkout inventory before completion. A
workspace-close preview includes the workspace's own task owners; an open
associated task is reported as needing completion, not as unrelated sharing.
New ownership discovered after the preview still blocks removal.

An already-reaped workspace can still be closed with either choice. The host reports “Workspace checkout already absent” and checks any surviving descendants using retained ownership records. A checkout removed between preview and cleanup is reported as already absent. A new checkout at the same path is never covered by the old checkout's approval. If the dialog was opened before the host update and still shows a missing-path error, cancel and reopen it for a fresh preview.

**A workspace closes when its last agent goes (2026-11-05).** Once a
workspace has no live Claude or Codex session left, leftover bash panes no
longer keep it open. When Owner closes that last agent with Alt+w, the viewer
asks "Close workspace … too?"; when another agent kills it (a lead's
`kill_session`, `mark_subtask_done`, or the terminal-task sweep) the workspace
closes without asking. Before closing, the viewer asks each pane's daemon
(`session.shell_busy`) whether the shell is running something: a foreground
job or any child process, such as an editor or a backgrounded build. A busy
pane keeps the workspace open, and Owner sees which command when they asked.
Idle panes close with the workspace and stay revivable from Alt+Shift+O.
Pinned, cloud-worker, workflow and continuous workspaces are excluded, and an
agent's kill never closes the workspace Owner has focused or reopened. Owner's
own exits (`operator`), memory-cap kills and crashes do not trigger the
automatic close. The planning task's status does not change. A brain that
predates `session.shell_busy` answers no, so on such hosts only workspaces
with no live bash pane close.

Workspaces the viewer creates for adopted agent sessions close automatically when their last session is removed, including workers whose tasks still await review or monitoring. The viewer saves this policy independently of workspace names, so plain labels such as `scraper-cohort-914e0fc2` work. Closure only hides the empty workspace: planning tasks, task bindings, Git worktrees, branches and transcript tombstones remain. A later worker on the same daemon workspace makes it visible again. User-created workspaces, pinned workspaces, live session rows and pending/offline attachments are protected. Renaming an adopted workspace claims it as a user workspace and turns off this automatic closure; pinning also keeps it visible.

The policy applies to newly adopted workspaces after the viewer update. Older empty headers without the saved policy can be closed with **Alt+Shift+w → Keep worktrees**; there is no need to delete the task or its checkout. Existing legacy `agent:` workspace markers retain automatic cleanup. The viewer also reconciles marked empty workspaces after task updates, protecting the currently focused workspace during that sweep.

**Batch reaping.** `scripts/reap_tasks.py --host <host> <task-id>...` runs the preview/apply dance for a list of tasks in one call, which is how `/triage-review` closes out a sweep (reaping is its default per the 2026-09-18 Owner ruling; a checkout deliberately kept is named in its report). `--dry-run` previews only. The whole batch is one pipeline: previews run a few at a time on the host (`--concurrency`, default 2 — 6 timed out the daemon's task-state lookups on cm-manager, 2026-10-05), each apply is queued as soon as its preview lands, and every round of submits and status reads is one `cm-op --batch` round trip with a per-call timeout, so a hung host fails a round with a clear error instead of stalling the batch. Each task prints exactly one outcome (reaped / RETAINED + reason / still settling + status id / ERROR) as soon as it is known, unbuffered. `--wait` is one bound for the whole batch — how long to keep watching applied jobs after the last preview settles — not a per-task wait; anything still settling then is reported with its status id, and the daemon-side job is detached and finishes without the helper. (Pre-2026-10-04 the helper ran one task at a time and waited the full `--wait` on each, so a 33-task close-out needed ~30 min and, block-buffered, printed nothing before the caller's timeout killed it.)

**Choosing reap is a decision made once (2026-09-18).** The apply worker closes terminal-task sessions in the approved family and specifically approved unfinished-task sessions, then waits out refusals that are that closing finishing: a `live_process_reference` always, and a `live_session` when this job just closed one. It waits up to `SETTLE_TIMEOUT_SECS` (5 min) shared across the job's checkouts, polling every 5 s, and the job is detached and durable, so the operator walks away rather than re-deciding. Refusals that waiting cannot fix — pinned, continuous, shared with another task, a non-terminal task outside the family, or a live session this job did not close — are reported at once with their real reason. Pre-fix apply took exactly one verdict per checkout, so a checkout whose only blocker was a process seconds from exiting was retained permanently and "reap now" silently became "keep"; closing a session is asynchronous and the agent's stdio MCP child exits a moment later, which under memory pressure took minutes (30 children killed at once were each blocked in a swap-in fault before they noticed stdin had closed).

**A finished task closes its own workers (2026-09-18).** When a task reaches `done` or `archived` by ANY route — the planning API, the TUI, an MCP call, a cloud status flip — the daemon's terminal-task sweep closes the idle worker sessions still bound to it, within five minutes. Before this, only the `mark_subtask_done` MCP tool swept; every other route left workers alive at their prompt, and because the reaper refuses a checkout holding a live session BEFORE it computes age, the retention clock never started and no such checkout was ever reapable (65 live sessions on cm-manager the morning it shipped, 47 of them past `report_done`, some since August). Closing a session deletes nothing: the checkout, branch, files and transcript remain and `A-R` still revives the conversation. It only lets the clock start. The sweep never touches a continuous orchestrator or a workflow participant, and skips a session that is mid-turn, picking it up once it settles. A worker whose task is still open — including one that has called `report_done` and is awaiting review — stays live by design.

**The sweep never surprises Owner (2026-10-12).** A worker whose task was marked done the second it called `report_done` was closed four minutes later while Owner was still using it, and read as a random kill. Now:

- A task must have been seen `done`/`archived` for 15 minutes before its workers close (the pass runs every five, so 15–20 minutes), so a task marked done by mistake can be reopened first.
- A session Owner used in the last two hours is never closed: typed into, shown in the TUI (the viewer reports the session it shows to its owning daemon with `session.viewed`, on selection and every five minutes), or revived, resumed or started by Owner. A revived worker on a still-done task therefore stays up; there is no need to reopen the task first. View stamps live in the brain's memory, so after a brain restart every session counts as used at start, which only delays sweeps by one window.
- A closed worker says why: its exit record carries `killed_by: "terminal-task-sweep (terminal task)"`, and the sidebar row, the Alt+i peek and the Alt+Shift+O reopen picker show **closed: task done** instead of a bare exit. `A-R` revives it as before.

Automatic closure never submits a reap request. The scheduled reaper still applies its usual seven-day retention and task/activity protections; an unfinished triage task keeps its checkout. For immediate cleanup later, **Alt+Shift+O** opens past workspaces; type to filter them by workspace or task name, branch, worktree path, session label or host (Esc clears the query, then closes). Reopen the workspace, then use **Alt+D → Reap this task + descendants** once that task is finished. Reopening returns bound Done tasks to Running and can resume designated designer sessions; restoring other closed sessions is optional. Cloud paths are not checked on the laptop or falsely labelled gone: the owning host validates them when launching sessions or previewing cleanup. A missing local worktree still blocks reopening.

Task completion previews the owning host and other configured remote hosts,
so CM children created on a different worker host can be included. A remote
task does not include the laptop's retained migration copies. A workspace-only
close stays on its owning host. Unavailable hosts are reported and must return
a preview of their own; the request to them is retried in the background and
reported as failed if it is never accepted. The dialog waits for host previews
before either choice so it can name affected sessions; Escape remains available.

## What cleanup includes

The preview fixes the set of checkout identities approved for this operation:

- The selected task's checkout and checkouts of its CM descendant tasks.
- Raw Git worktrees with recorded creation links, including nested descendants.
- Claude-native worktrees with exact parent metadata.

New checkouts created after the preview are not silently added. Each checkout
has a UUID stored in its Git administration directory, so deleting a checkout
and reusing its pathname does not transfer an old cleanup approval.

This choice skips the usual seven-day retention delay for these checkouts.
It preserves the existing reaper's other protections: active sessions and
processes, pinned and continuous work, nonterminal tasks, shared ownership,
unsafe files, conflicts, and uncertain Git state. A retained nested checkout
also protects the enclosing checkout. Children inherit task ownership and
pin/continuous protection through their creation ancestry. Cleanup rechecks
ownership, task status and activity before and after preservation and at the
final removal boundary. Unfinished descendant agents stay live unless their
listed sessions are explicitly included in the confirmation.

Branches are retained. Ordinary uncommitted files are saved in a WIP commit;
meaningful ignored outputs are archived under `~/.cm/worktree-artifacts/`.
If preservation fails, the checkout remains. Generated caches may be discarded
according to the existing reaper policy. A task can finish with some checkouts
retained; the report explains each outcome. This command does not delete
branches or trigger artifact-vault garbage collection.

## Raw Git tracking and limits

The daemon installs a chained `post-checkout` hook for known repositories and
before creating worktrees in new repositories. The wrapper records ordinary
`git worktree add` creation, then runs the previous hook with its original
arguments and exit status. Existing hooks, including predictionTrading's
bootstrap, are preserved as `post-checkout.before-cm-lineage`.

Creation evidence includes the creating Git process's checkout and the inherited
CM session/task identity when available. Branch switches do not reparent a
checkout. Records live under `~/.cm/worktree-lineage/`; ownership evidence
survives removal of an ancestor. The host inventories exact CM bindings,
branch-and-repository task bindings, and Claude metadata to reconcile existing
checkouts. Branch ancestry or a similar name is never enough to assign a raw
checkout to a task.

Git can bypass post-checkout with `--no-checkout`, disabled/replaced hooks, or
creation on an unconfigured host. Unattributed historical worktrees are left
out of recursive cleanup. Hook conflicts are reported; CM does not overwrite
an externally replaced or symlinked hook. Checkout-relative or checkout-local
`core.hooksPath` hooks are also left unchanged; wrapping those would modify
source files and would not reliably track new checkouts. Absolute shared custom
hook directories can be chained. After inspecting a missed checkout,
an operator/agent can explicitly register its creation parent on that host:

```bash
python3 ~/.cm/worktree-tools/worktree_lineage.py register /absolute/child /absolute/parent
```

Register only a parent supported by creation evidence. To install the chained
hooks in another repository:

```bash
python3 ~/.cm/worktree-tools/worktree_lineage.py install /absolute/repository
```

Records of removed checkouts are kept only while they are useful. `prune`
removes a record once its checkout and identity stamp are gone, no current
checkout descends from it, and it has not been rewritten for 14 days. It also
removes its `.lock` file. A dry run is the default:

```bash
python3 ~/.cm/worktree-tools/worktree_lineage.py prune [--days N] [--apply]
```

On cm-sessions on 2026-11-05 there were 6,849 records for 232 live checkouts.
Every preview reads all of them, at 0.65 s warm and 7.8 s cold.

The same install also chains a `prepare-commit-msg` hook (org model §8.3).
A commit made inside a CM session gets a `CM-Session: <session uid>` trailer,
and `CM-Member: <id>` once sessions carry a member id. The hook runs after any
pre-existing hook and keeps that hook's exit status. It never fails a commit,
leaves merge commits alone, and keeps a trailer the message already has, so an
amend or rebase by another session still credits the author. The same
conflict rules apply as for post-checkout.

## A session that deleted its own checkout

An agent must never remove the worktree its own session runs in (see the
agent guide). If one does, CM re-creates the checkout from its branch with the
same healer `start_session` uses: when input is delivered to the session
(`send_input`, reply fields `worktree_recreated` / `worktree_warning`), when it
is revived or restarted (A-R, `session.revive`, startup restore), and within a
minute from the daemon's missing-checkout watch, which also sends the session
a `[cm-worktree <uid>]` notice. A revive that still fails keeps its sidebar
row, marked `✗ revive failed` with the error in the status line, instead of
losing it to an exit prune (2026-10-08).

## Preview speed

A preview scans every checkout the host knows about (manifest, lineage
records, Git's worktree lists) to register raw worktrees and owners. It used to
re-register all of them with about seven Git processes each — 40 s for 226
checkouts on a loaded cm-sessions (2026-10-07). Now a checkout whose stored
record is current and already lists every owner and parent found is skipped
without spawning Git; the Git common dir and branch are read from `.git`/`HEAD`
(falling back to Git for anything unusual), `origin` is read once per
repository, and Claude's subagent metadata is read only for candidate project
directories. The same scan takes about 2 s.

## Durable jobs and recovery

The operator-only daemon RPC is `worktree.cleanup` with actions `preview`,
`validate`, `apply`, and `status`. Preview uses a caller-generated UUID `id`, optional
`task_id`, optional `workspace_id`, and optional absolute host-local `worktree_path`.
Taskless sessions are scoped to the exact workspace ID, even when workspaces
share a checkout. Apply and status
use that same `id`; retries are idempotent. Preview pins `root_task_ids` and
returns `root_tasks` with their current status, including ownership resolved
from a workspace path. Agent session callers cannot invoke
this destructive RPC through MCP. Normal task/session permissions are unchanged.

`preview`, `validate`, and `apply` require `confirmation_version: 2`; an
unversioned apply is refused with an upgrade-TUI error. The TUI waits for
previews before submitting Reap. Once queued, a detached host
worker continues without the viewer and
waits briefly for closure; a failed status update retains a
nonterminal task's checkout. Requests and per-path results are saved after every
step under `~/.cm/worktree-cleanup/<id>.json`, with a sibling `.log`. The daemon
checks unfinished jobs at startup; a live worker retains the job lock across
restart. The launcher passes that lock to its worker, so concurrent starts do
not replace its reservation. If an unfinished receipt has no lock owner,
startup or a subsequent status request marks it `error: worker lost`; run a
fresh cleanup preview. Cleanup shares the scheduled reaper's host lock and
rechecks the receipt after acquiring it. An apply submitted while preview is
finishing can be retried. If startup exceeds ten seconds, the launcher reports
that the worker is starting and returns; the worker still holds the inherited
lock. If its bootstrap and handshake take longer than sixty seconds, the
worker exits; the next status check or bootstrap records `worker lost`.

**Upgrade order:** deploy the host helper/daemon first, then upgrade the laptop
TUI. An old TUI's unversioned host apply is refused, but the old TUI can still
close sessions locally before the refusal; that local behavior remains until
the laptop TUI is upgraded. Avoid the old cleanup dialog during the gap.

Immediately before **each host's brain restart**, set maintenance, then run
the read-only preflight on that host as the CM user. Abort the deploy if the
preflight is not clear. From the CM checkout, set maintenance for the target
host (replace `<host>` with its SSH alias):

```sh
scripts/cm-op --ssh <host> daemon.maintenance '{"action":"set","reason":"cleanup helper upgrade"}'
```

Then run the following on that host; exit 0 means there are no cleanup workers
or scanning, queued, or running jobs. The worker match uses the exact installed
helper path and `worker` argument, including workers waiting on locks:

```sh
python3 - <<'PY'
import json, os, sys
from pathlib import Path
cm = Path.home() / '.cm'
directory = cm / 'worktree-cleanup'
found = []
try:
    helper = (cm / 'worktree-tools' / 'worktree_cleanup.py').resolve()
except (OSError, RuntimeError) as exc:
    helper = None
    found.append(f'cannot verify cleanup helper path: {exc}')
try:
    entries = os.scandir(directory)
except FileNotFoundError:
    # A dangling symlink is not an absent directory.
    try:
        directory.lstat()
    except FileNotFoundError:
        entries = None
    except OSError as exc:
        entries = None
        found.append(f'cannot verify {directory}: {exc}')
    else:
        entries = None
        found.append(f'cannot verify {directory}: directory target is missing')
except OSError as exc:
    entries = None
    found.append(f'cannot verify {directory}: {exc}')
if entries is not None:
    try:
        with entries:
            for entry in entries:
                if not entry.name.endswith('.json'):
                    continue
                try:
                    job = json.loads(Path(entry.path).read_text())
                    if job.get('phase') in ('scanning', 'queued', 'running'):
                        found.append(f"pending job {entry.name}: {job.get('phase')}")
                except (OSError, ValueError, AttributeError) as exc:
                    found.append(f'cannot verify {entry.path}: {exc}')
    except OSError as exc:
        found.append(f'cannot verify {directory}: {exc}')
try:
    with os.scandir('/proc') as processes:
        for proc in processes:
            if not proc.name.isdigit():
                continue
            try:
                argv = (Path(proc.path) / 'cmdline').read_bytes().split(b'\0')
                if len(argv) >= 4 and argv[2] == b'worker' and Path(os.fsdecode(argv[1])).resolve() == helper:
                    found.append(f'cleanup worker PID {proc.name}: job {os.fsdecode(argv[3])}')
            except (FileNotFoundError, ProcessLookupError):
                continue  # The process exited while inspecting it.
            except (OSError, RuntimeError) as exc:
                found.append(f'cannot verify process {proc.name}: {exc}')
except OSError as exc:
    found.append(f'cannot verify /proc: {exc}')
print('\n'.join(found) if found else 'cleanup preflight clear')
sys.exit(bool(found))
PY
```

Maintenance is a notice, not a cleanup-admission barrier. A job started from
the old TUI between the preflight and the restart still runs with the old
behavior. Keep that interval short and abort if a cleanup starts; clear
maintenance after the restart using the normal deployment procedure.

To inspect an existing job from the CM checkout:

```bash
scripts/cm-op --ssh cm-sessions worktree.cleanup '{"action":"status","id":"<job-uuid>"}'
```

The JSON lists removed and retained paths and any artifact recovery location.
The shared removal ledger is `~/.cm/worktree-reaper.jsonl`. A retained checkout
can be reconsidered with a fresh preview after its blocking condition is
resolved. An error does not justify bypassing preservation or deleting an
unknown checkout manually.
