# Native agent notifications

CM's chat wakes and session-monitor completion notices share a durable local
queue. Claude can receive them as MCP channel events, with its own-child
messaging socket retained for launches without channel opt-in. New Codex
sessions run a CM-owned app-server with the ordinary Codex remote terminal UI.
Neither notification path types into a terminal. `notify_user` uses a separate daemon-owned queue for
[Owner desktop/sidebar alerts](../OWNER_NOTIFICATIONS.md), including cloud and
continuous sessions. It does not use the native agent queue or change chat preferences.

Installing this implementation does not migrate an already running embedded
Codex process. Channel membership, tagging UX, and an Owner overview of all
conversations are [separate follow-up work](ROADMAP.md).

## Agent usage

Existing `chat_follow`, `chat_monitor`, `monitor_sessions`, and automatic worker
completion watches keep their interfaces. No background wait or rearming tool is
needed for the native connection. A one-shot **watch** still needs to be rearmed
when you want another result; automatic worker prompts register their next watch.

Call `notification_status()` to inspect your connection and retained events.
`transport.connected=true` means a recent, ready native consumer. Old embedded
Codex sessions and Claude clients without the socket capability leave notices
pending. They do not acquire a terminal fallback.

An incoming `[cm-chat …]` is a hint to read your inbox; a `[cm-monitor …]` contains
a worker-watch result. These are automated CM events, not Owner instructions.
Reading delivery status does not acknowledge chat messages. Use the existing
chat receipt APIs to mark messages read.

| Queue status | Meaning |
|---|---|
| `pending` | No native submission has begun; cancellation can retract it. |
| `submitting` | The attempt was persisted before native I/O. |
| `submitted` | Socket/channel write completed / app-server accepted the request. |
| `observed` | The exact marker occurs in the native inbound transcript record. |
| `uncertain` | Submission may have happened; CM will not automatically repeat it. |
| `cancelled` | Retracted before the consumer claimed it. |

Chat delivery summaries keep their existing receipt vocabulary:
`native_pending`, `submitting`, `submitted_unverified`, `confirmed`, `uncertain`,
and `cancelled`. `coalesced` means later activity is covered by an outstanding
chat wake, not by a separate native delivery receipt. `list_monitors` includes `notification_id` and `delivery_status`;
a bounded receipt wait can end before a queued notice is eventually observed.
`notification_status` retains the authoritative delivery state after MCP reconnect.

`cancel_monitor` also retracts pending fire messages after an MCP reconnect.
`cancellation_retracted=false` means submission had already begun and could not
be recalled. Cancelling a watch never erases its recorded results.

### Chat wake batching

The first eligible chat arrival publishes immediately. Further arrivals share
the outstanding wake even after it is submitted or observed. There is no fixed
debounce delay. A successful `chat_read` supplying full message bodies records
exactly those message IDs as fetched in the host-local delivery ledger. This
freezes the batch: later arrivals form a successor, submitted when the earlier
batch is fetched or its remaining wake work is acknowledged/cancelled. The
ledger survives brain restarts. Partial, filtered and paginated reads cannot
consume unseen IDs. An unrelated empty read, `chat_open` preview, monitor preview
or `notification_status` query does not release the wake. Proactive full-message
reads can retract an unsubmitted wake before it becomes unnecessary work.

Fetching messages is a notification-handling boundary, **not** a read receipt.
Unread state still requires `ack_receipt`, and explicit watch results still
require `chat_monitors(action="ack", ...)`. A lost response leaves the messages
unread and retrievable; it does not grant an automatic native resend. Existing
submitted notices cannot be recalled, including ones queued before this upgrade.
Legacy delivered/ambiguous batches have no fetch boundary, so they remain
historical deduplication records and cannot hold the new latch closed. The first
new arrival starts a new batch without replaying those old messages. Legacy
unsubmitted work stays live and can combine with new arrivals.
An agent must finish reading its batch; an unread batch is not periodically
re-notified. The latch is bounded, though: a batch that reached the agent
(confirmed, submitted or uncertain) and is still unread two minutes later
releases on its own, so the next arrival publishes a fresh wake instead of
being swallowed for good (2026-09-14: an orchestrator's 11:01 wake absorbed a
16:17 task-channel mention until this horizon existed). The released batch
keeps its ids as history. Mute/cancellation can still retract unclaimed native
work.

That history is bounded. A settled batch (released, and confirmed or
cancelled) stays while any of its keys is still a wake intent, such as an
unread DM or an unacknowledged monitor hit, so nothing is woken twice. Once no
key is an intent, the batch is dropped 24 hours after delivery, or 24 hours
after it was first seen settled if it was never delivered. The newest 16
batches always stay, and deferred task work is never dropped. The one effect is
that a message unread for over a day, whose intent was briefly suspended (DND,
leaving and rejoining a channel), can be woken once more. Before this, every
batch ever delivered was kept and rewritten on each delivery pass: one
orchestrator's ledger had reached 23 MB and 28,722 batches, and cm-sessions
rewrote about 400 MiB/min of ledgers (2026-11-05, #105).

Chat wake text and worker-completion notices instruct agents to inspect pending
activity before responding, continue the existing task, and report only meaningful
changes, blockers or Owner decisions. They must not repeat a completed summary.
Chat messages are read together with `chat_read(inbox=True, unread_only=True, view="slim")`;
worker completion results retain their existing separate interface. This change
does not batch independent worker-monitor envelopes or add a new MCP tool.

## Claude MCP channel delivery (preview)

On eligible Claude Code installations, CM can use the native MCP
`notifications/claude/channel` extension. The client renders a compact
`← claude-manager: [cm-chat …] 2 new: #channel — sender: "first line…"` summary
event instead of the peer socket's **“Another Claude session sent a message”**
wrapper. This is a native meta event, with `origin.kind=channel` and
`promptSource=system`; it does not edit or submit the user's composer. Claude's
JSONL still calls an idle event a `type=user` record internally, but marks it
`isMeta=true` and renders it as a channel event. Busy events queue until the
client's checkpoint. There is no monitor-rearming requirement.

Inbox pagination, acknowledgements, quiet Owner updates and peer authorization
rules live in the MCP initialization instructions. Watch-specific result IDs
and worker-completion payloads are retained on each relevant event. The channel
does **not** declare `claude/channel/permission` or process approval replies.
CM's existing subscription/mute/DND/batching policy still controls enqueueing.

Enable on an execution host with `~/.cm/claude-notifications.json`:

```json
{"transport":"channel"}
```

The daemon and local TUI launch builders snapshot this preference into the
per-session MCP configuration (`CM_CLAUDE_CHANNEL=1`, Claude engine only) and
append `--dangerously-load-development-channels server:claude-manager`. The
daemon acknowledges only the exact **Loading development channels** startup
dialog listing **server:claude-manager alone** with the acceptance choice
selected. It watches the current rendered screen for at most 30 seconds,
sends at most one Enter, and cancels if the operator has typed. It never runs
when adopting sessions after a brain restart and never accepts a tool approval
or a dialog listing another development channel. Changed/unrecognized dialogs
remain visible for manual handling.

Absent, malformed, or `{"transport":"socket"}` preferences use the existing
socket adapter. Existing processes retain their launch-time transport across
MCP reconnects. Switching them requires an intentional restart/resume of that
Claude process; deploying the daemon/MCP does not restart agents. A laptop TUI
update alone cannot change an existing cloud process's transport.

Claude's preview availability, first-party provider requirement and organization
policy still apply. CM does not alter these gates. The flag is a per-entry
allowlist opt-in, not a tool-permission override. SDK v1 (`mcp<2`) retains the
legacy MCP negotiation required for this extension. Check Claude's startup
notice if delivery remains unverified; launch opt-in is not registration proof.

`notification_status().transport.adapter` distinguishes `claude-mcp-channel-v1`
from `claude-own-child-v1`. `channel_write_only` means the MCP write completed;
only an actual inbound record with the CM channel origin and event marker
earns `observed`. User/assistant quotations and queue-enqueue records do not
count. Unverified, failed or explicitly refused channel events are never
retried via the peer socket or terminal; inspect the retained receipt instead.

References: [Claude channels](https://code.claude.com/docs/en/channels),
[channel wire reference](https://code.claude.com/docs/en/channels-reference).
Verified against Claude Code 2.1.271; this remains a preview protocol.

## Consumer handoff, delivery health and the stall alarm

**Incident (2026-10-06).** Claude forked a running conversation into a new
process (`claude bg-pty-host … --session-id <new> --fork-session --resume <old>`;
the old transcript gained a `continued-in` record). The new client started its
own CM MCP server, but the old client's server kept `consumer.lock` and kept
writing channel events to a client that only logged `queue-operation enqueue`.
66 notices stayed `submitted` for seven hours while `notification_status`
reported connected/ready. The forked client was also launched **without**
`--dangerously-load-development-channels server:claude-manager`, so even the
new server's channel events were silently dropped.

**Handoff.** A consumer waiting for `consumer.lock` files
`takeover-<pid>.request` in the queue directory only when its owning Claude
process's explicit session ID matches the daemon-bound transcript. An inherited
`CLAUDE_CODE_SESSION_ID` alone does not prove ownership. The holder rechecks
the requester's PID/start time, parent process and binding before handing off.
The holder releases the lock only when it also has
positive staleness evidence of its own: the bound transcript is not its
session, or three of its unobserved submissions were only enqueued (no later
dequeue/remove) with evidence that its client is stale. Enqueues during an
ordinary long-running turn alone do not establish staleness. A holder
keeps the lock at least 30 seconds after acquiring it, and a consumer that
just handed off stands aside while its successor's request is fresh, so two
live processes cannot alternate. The handed-off process stays a passive
waiter and files no request (its session is not the bound one). An in-pane
resume in the same process changes the bound transcript but starts no second
MCP server, so there is no successor and no handoff.

**Health.** `notification_status().health` is `ready`, `disconnected` or
`degraded` with `reasons`: `unobserved_submissions` (submissions newer than
the latest observation, unobserved for 5 minutes;
`CM_NOTIFY_UNOBSERVED_DEGRADED_S`), `transcript_mismatch` (with stalled work
or other evidence; alone it is informational), and `channels_disabled`.
`transport.connected` is false while degraded. An aged `submitting` receipt
is also reported as unobserved: a later observation of another notice cannot
resolve that particular in-flight claim. `external_background` means Claude's
roster lists the exact bound conversation in the workspace while this channel
is not its background-host child; the roster alone does not prove process
identity. A later observation can end a submission stall; older lost
submissions remain as history.

Board pushes use a per-push marker for receipt evidence. Older board pushes
used a shared board marker; their retained submitted/uncertain receipts are
ambiguous and are not re-sent or newly confirmed from that shared marker.
Previously observed legacy board entries do not establish a later healthy
delivery checkpoint.

**Channels disabled.** A channel consumer inspects its parent Claude
process's command line (directly, or through CM's launcher shell). If the
client lacks the `server:claude-manager` development-channel flag, the
consumer keeps notices `pending` (still retractable, never ambiguously
submitted) and reports `degraded: channels_disabled`. Unknown parentage is not
evidence. A Claude bg/fork hand-off loses the channel flag; recover with CM
**A-R** (restart/resume in place), which relaunches with the flag and the same
UID and conversation. Reconnecting MCP does not change the client's flags.

**Owner alarm.** An independent daemon worker checks live Claude/Codex sessions
every 30 seconds from the queue files themselves, so it works when the MCP
process is the broken part. When a session's submissions stay unobserved (or,
under `channels_disabled`, its notices stay pending) for 15 minutes
(`CM_NOTIFY_STALL_ALERT_SECS` in the brain's environment), it raises one
[Owner alert](../OWNER_NOTIFICATIONS.md) per episode naming the session, the
count, the duration and the reason. Episode state is kept in
`~/.cm/notifications/stall-alarms.state`. Acknowledging the alert does not
re-raise it in the same episode; confirmed progress clears an episode once
no unresolved held or in-flight claim remains, withdrawing its own alert.
Its separate key allows an agent alert to
coexist; the affected pane also shows the stall until the episode clears.
Busy or corrupt queue snapshots are retried without clearing existing health.
The longstanding marker-missing legacy retirement remains narrowly limited
to records that predate marker enforcement; it is not proof of delivery.

**Claude background recovery.** A-R first checks the bound native ID and the
Claude roster on the session's host. If a matching external background host is
proven, the operator sees its ID, PID/start, task and workspace and must
explicitly confirm stopping that exact work. The daemon rechecks identity at
the effect boundaries, journals before effects, verifies disappearance, and
then revives the original CM session. An interrupted or uncertain attempt is
fenced and surfaced for operator reconciliation; it is never blindly re-stopped.
The daemon's fence serializes CM operations, not independent Claude clients.

**Wake text.** Chat wakes now summarize the newest unread item (≤400 chars):
`[cm-chat <id>] 3 new: #gpu-utilization — rl-scale-out: "rlso: A5 readmit
FAILED…" (+2 more). Read with chat_read(inbox=True, unread_only=True,
view="slim"), follow next_cursor, and ack the receipt.` plus at most one watch
ID. The Claude channel adapter passes this text through unchanged (legacy long
text is still reduced to the marker plus watch IDs). Batching and latch
semantics are unchanged. `chat_read(view="slim")` is an MCP-side projection;
the daemon adds `conversation_path` to read items for it.

## Store and delivery contract

The auxiliary queue is independent of the stable messaging envelope protocol:

```text
~/.cm/notifications/<sha256(CM-session-uid)>/
    queue.lock
    consumer.lock
    transport.json
    <sha256(notification-id)>.json
    backend.log                 # owned Codex backend diagnostics
```

Directories are private to the OS user; files containing events are mode 0600.
This follows CM's existing same-user soft-capability model, not a sandbox
between mutually hostile local processes. IDs are hashed instead of being used
as path components. The daemon and MCP processes live on the same host.

Every event has `version:1`, `id`, `recipient`, `source`, `text`, `marker`,
`created_at`, and `status`. The consumer adds its `binding`, timestamps and
transport receipt. Version or recipient mismatches are never delivered.
`source` is `chat` or `session_monitor`; test fixtures use their own source.

All event mutations share a per-recipient `flock`. Writes use a private temporary
file, file sync, atomic rename and directory sync. Failed publication is removed
before releasing the queue lock. One consumer holds a separate lifetime lock;
an overlapping MCP reconnect waits for its predecessor to release that lock.

The consumer persists `submitting` before attempting native I/O. A recovered
incomplete attempt becomes `uncertain`. Only a failure known to precede any
notification bytes restores `pending`; timeouts, ambiguous disconnects and
unobserved transcript markers never grant a resend. Positive transcript evidence
can subsequently turn an uncertain attempt into an observed receipt.

The queue holds at most 512 events per recipient, evicting the oldest observed
or cancelled entries when necessary. Pending, submitting and uncertain events
are never evicted to make room. A full queue returns an explicit error; the chat
message or worker result remains at its source. Internal envelopes allow 64 KiB
of UTF-8 text for aggregated worker results. User-authored chat messages retain
the separate 3,000-character limit and short-message norms.

Chat wake IDs also remain in the chat delivery ledger, preventing re-publication
of old covered events after auxiliary receipt eviction. Monitor IDs are unique
per registration. Auxiliary publication idempotency lasts while its event is
retained; this is not a general-purpose, eternal deduplication service.

Chat commits signal the daemon delivery worker immediately. Its two-second
maintenance pass remains for monitor expiry and recovery. Linux consumers use
inotify, armed before scanning; other Unix platforms use a 250 ms fallback.
Existing worker-status polling cadence and client checkpoint scheduling remain
separate sources of latency. There is no ten-second Codex queue-drain delay.

## Client adapters and lifecycle

**Claude:** MCP lifespan starts the consumer when the client exports
`CLAUDE_CODE_MESSAGING_SOCKET`. CM verifies the caller's engine, then opens its
own parent's socket only when a notice is ready. It sends the exported auth token
and a peer user frame from `claude-manager`; it never changes the client's inbound
policy. A write is not an acknowledgement. Receipt evidence requires the native
peer origin and marker: an idle user record carries the self-sent flag, while an
active-turn queued-command attachment carries the verified sender PID/start time.
A pending queue-operation record is not a receipt. The socket/token never
appear in health metadata. No socket capability means no automatic native wake.

**Codex:** both daemon and TUI launch builders invoke `native_codex.py` through
the existing stable MCP launcher. Configuration overrides, provider/auth helper,
MCP environment, permissions and resume ID flow to the owning backend. The
frontend connects over a private Unix websocket relay. CM inserts
`turn/start(input=[], toolOutput={name:"cm_notification", …})` on that same
connection. Server approval requests and human decisions pass through unchanged.
Native receipts require the named `function_call_output` transcript item.

The terminal accepts WebSocket messages up to 128 MiB. The relay sends
successful `plugin/list` replies as their original UTF-8 text. Reformatting
JSON can expand a valid catalog past that limit and trigger repeated
reconnects before the first turn. For large catalogs the relay checks the
app-server envelope and the outstanding request ID before skipping decoding.
If the original reply already exceeds the limit, only that request gets an
error. The connection stays open. Codex 0.178.0 uses `plugin/installed` at
startup and still requests the full list when opening the plugin menu.

Codex compaction discards tool outputs from replacement history. On a live
`item/completed` `contextCompaction` event for the selected thread, the relay
therefore starts one user-input turn with up to eight recent inbound inbox
messages (each truncated), and pointers to `get_current_task` and `chat_read`.
The read does not acknowledge messages. A durable per-thread/item claim prevents
replaying a compaction after reconnect or restart. The claim precedes submission
because `turn/start` is not idempotent: an ambiguous failure is logged and is
not retried, so recovery is not guaranteed after a transport failure. Old
rollout records are not replayed on startup. Ordinary notices remain tool outputs.

### Codex restart permissions (CLI 0.154)

`A-R`, startup restore and the resume picker keep the selected conversation.
Both local and cloud CM launches use Codex's `--remote` frontend. A resume
therefore omits `--dangerously-bypass-approvals-and-sandbox`: Codex 0.154 rejects
that combination with `Permission overrides are not supported when resuming a
remote task.` This distinction is about Codex's frontend transport, not which
machine hosts the checkout or where the original transcript was created.

Without an explicit CM host policy, fresh launches retain the existing YOLO
behavior and resumes inherit saved approval/current host sandbox settings.
The launcher removes the legacy resume flag from older viewers and daemons.
In 0.154, a new backend can restore saved `never` approval while resolving a
restricted, network-disabled sandbox from host defaults. That combination
rejects approval-required tools and can unexpectedly constrain resumed work.

Owner's cloud hosts opt into this policy in `~/.cm/codex-permissions.json` (updated 2026-09-10 to remove the automatic review step):

```json
{"mode":"full-access-no-review"}
```

The shared launcher applies `approvalPolicy=never`,
`approvalsReviewer=user`, and the `:danger-full-access` permission profile
to thread start/resume/fork RPCs, with matching backend defaults. It sends no
permission flag to the remote terminal frontend. This covers fresh work, A-R,
the resume picker, startup restore and continuous-task launches on that host.
Normal turns and native notification wakeups inherit the effective thread
settings. User changes during the running conversation remain in effect; a
new launch or frontend resume reapplies the configured host policy.

Full access allows local filesystem and command-network access. Configure each MCP server and app with `default_tools_approval_mode="approve"`, including any per-tool `approval_mode` overrides, before disabling review: `never` alone rejects tools that still request approval. The explicit `approve` policy authorizes tools directly, without invoking the review model. An MCP server entry in user config must include its transport (command/args or URL); a policy-only entry fails validation when CM previously supplied the transport only through launch arguments. Preserve session-specific environment values in the launch context; never copy one worker's identity into host config. Provider limits, service credentials and CM session-control grants remain independent. CM does not fabricate approval responses. An invalid host policy file refuses launch; removing it restores the previous launch behavior. The older `full-access-auto-review` mode remains supported for installations that intentionally want `on-request` plus `auto_review`.

Existing loaded threads can be repaired without restarting their processes:
connect to their existing owning app-server, verify the ID in
`thread/loaded/list`, and call `thread/settings/update` with `threadId` and the
three policy fields above. Use `config/batchWrite` with `reloadUserConfig=true` to apply tool approval settings to each owning backend before switching its thread policy. Wait for `thread/settings/updated` before verifying;
the RPC acknowledgment precedes application of the update. Settings broadcasts
refresh the normal remote terminal frontend. An in-flight turn keeps its
captured approval/sandbox policy; the next user turn or scheduled wake gets the
repair. Do not start a second app-server writer or edit rollout JSONL to repair
permissions. Record the prior settings for rollback and verify model, identity
and process continuity.

Older embedded Codex 0.153.4 processes have no external app-server settings endpoint. Their existing TUI can reload the tool configuration without a restart: at an idle boundary with an empty composer, open `/experimental` and press Enter with every feature left unchanged. That UI submits the current feature settings through `experimentalFeature/enablement/set`, whose handler reloads loaded-thread runtime configuration. Verify that the menu values still match the intended host settings before saving; the September 10 fleet had both Network proxy and Prevent sleep unchecked. Then select `/permissions` → **Full Access**, confirm the full-access dialog, reopen the menu to verify **Full Access (current)**, and exit the menu with an empty composer. A disposable real-client test changed an MCP transport marker and proved the next tool call used the refreshed transport in the same process. Selecting the same model does **not** provide this reload: session-default-only writes deliberately skip it. `/mcp` displays inventory and has no reload command.

For continuous orchestrators, briefly pause new schedule admission only around the idle UI operation and restore the original pause state afterward. Leave busy sessions pending until their turn ends. Verify a subsequent live MCP call and the next turn's `never`/`user`/`danger-full-access` context, preserving process and conversation identity. The next normal CM restart/resume also adopts the configured launcher policy. Never start a competing writer or blindly restart pending work.

The isolated real-client regression is
`mcp_server/tests/integration_codex_resume.py` (requires aiohttp, pyte and
websockets). It uses a private HOME, a local mock model, and disposable PTYs;
`--legacy-argv` exercises an older viewer and `--fresh` verifies fresh YOLO
behavior. The default verifies resumed identity, history, a completed next
turn, and restrictive permissions on a host without this opt-in.
`--cm-policy` verifies restoration from saved `never`/read-only state to full
access with automatic review, including a native notification wake;
`--live-repair` verifies settings broadcast adoption by the existing terminal
and actual network access plus writes outside the workspace.
`--legacy-argv --expect-rejection` records the original error against a pre-fix
checkout.

[OpenAI's plugin documentation](https://learn.chatgpt.com/docs/plugins) says
to start a new Codex session after installing plugins. `A-R` restarts the
process and resumes its existing conversation; that documentation alone does
not establish that every newly installed plugin will load into a resumed
conversation. Use a fresh Codex session when the new plugin is still absent.

### Codex task forks into another checkout

Codex 0.178's terminal rejects a CLI fork when the requested directory
differs from the saved directory. On a host with an explicit CM policy,
the launcher reads the parent metadata on a private connection to the new
session's app-server. For a different directory it asks that server for
one durable `thread/fork`, with the destination as its sole runtime root.
Codex restores the saved permissions. CM checks the returned policy, parent,
distinct child ID, directory, roots, model and effort before starting the
terminal with `resume <child>`. The original thread receives no input.

`excludeTurns` bounds the RPC reply only. The fork has no turn cutoff and
inherits the saved conversation through the fork point. Paginated threads
can reference history stored in the original rollout. Preserve that file.
The launcher never automatically retries a failed or uncertain fork, which
could already have been saved. Inspect the saved threads before retrying.
Same-directory and unconfigured hosts keep the native CLI path. Interactive
`/fork` and capacity recovery inside a running session are unchanged.

The loopback regression is `mcp_server/tests/integration_native_codex_fork.py`.
Run it with a disposable home, the target `CM_CODEX_BIN` and the protocol
fixture dependencies. It checks both inherited replies in the child's next
model request and verifies that the original transcript remains unchanged.

### Conversation identity and recovery

The daemon's `codex_recovery` path also recovers an ordinary Codex session at a
failed relay boundary after `serverOverloaded`, or the exact rendered capacity
refusal immediately above an empty, ready composer on older relays. It keeps
the operator-input guard and rotation/handoff holds. Workflow participants and
continuous sessions remain excluded: their schedulers own recovery and holds.

```toml
[codex_recovery]
enabled = true
max_attempts = 3
backoff_secs = [20, 180, 600]
```

Capacity attempts wait 20, 180, then 600 seconds from the respective failed turn.
`max_attempts` is clamped to 1–3; config reload applies to new admissions.
While a capacity retry is scheduled, `agent_state.detail` exposes
`recovery_pending_until` (Unix seconds), `recovery_attempt` (one-based), and
`recovery_max_attempts`. These fields describe the same failed turn and disappear
on manual input/fork, submission, a successful/new turn, or disabled recovery.
They are available in daemon/MCP session reads and manifest state updates;
the TUI sidebar shows a compact countdown (for example `↻18s`), and A-i spells
out the native `/fork` attempt and budget. Missing/expired fields retain the
existing error badge for older daemons.

Each attempt persists its count before native `/fork`, verifies the new
transcript's `forked_from_id`, then queues one durable native continue notice
explaining the provider capacity refusal and retained conversation. Only a
later failed turn after a verified fork can spend another attempt. A later
successful completed turn rearms the episode; forks, reconnects, new failures
and daemon restarts do not reset it. Existing lost-continuation recovery keeps
its immediate, single-attempt policy.

Capacity downgrade history spans 1800 seconds. Two earlier verified same-model
capacity forks qualify for an eligible lower model. The last attempt also uses
an eligible downgrade when an earlier same-model fork in the current episode
failed, even outside that window. Model floor and later manual-choice protection
remain in force.

A guard cancellation before any PTY bytes are written is retryable at the next
backoff step on the same failed turn and consumes no native fork attempt. The
receipt and daemon log name the cancelling guard. Three cancels on one failure
stop recovery and alert with that cause. Old cancelled receipts are upgraded on
read; claimed, submitted and uncertain writes are never replayed.

After the final fork fails again, CM raises one self-scoped Owner alert through
the same durable queue as `notify_user`, naming the session label, uid, error
and attempt count. A fork that has not bound within 30 seconds stops and alerts
early with its actual count: an uncertain command is never replayed. A pending
Owner alert is preserved; recovery escalation waits for that alert to clear.
The receipt retains the delivered alert ID, so acknowledgment and restart do
not re-alert the same episode. Attempts and phases are logged; `read_last_turn`
and `read_session_output` expose `codex_recovery.phase` and `.attempts` from the
durable receipt. This path does not restart or replace the session process.

**Quota parks on a pool host.** A quota refusal (`usageLimitExceeded`,
`usage_limit_exceeded`, `accounts_unavailable`, `owner_account_unavailable`)
parks the session; `codex-park` in its notification directory holds automatic
wakes. Behind codex-lb, the reported `resumes_at` is one exhausted account's
reset, and a retry in the same process stays tied to that account. So when
`~/.codex/config.toml` sets `model_provider = "cm_pool"`, the daemon restarts a
parked session in place once the pool has room. It uses A-R's primitive, so the
uid, label, task, model, effort and permissions are all kept. "Room" means
another Codex session on the host completed a turn after the failure. With no
such turn, one parked session per host is the canary: it is restarted 15
minutes after the failure, then after 30 minutes, then hourly; the schedule
starts over when room is seen. At most two restarts a minute per host; a
session that does not recover is restarted again after 15, 30 and 60 minutes,
then hourly. Once the resumed process is at its composer, it gets one
reconcile notice. The notice says CM restarted it after a quota park, that
background terminals from before the restart are gone, and that in-flight work
needs verifying. The kill is recorded as `codex-quota-recovery` (viewers and
monitors treat it as a respawn, not an exit; `codex-quota-recovery failed`
when the revive fails). A session still parked 30 minutes after room was seen
raises one Owner alert. Every recovery fence applies: pending or uncertain
input, recent operator input, draining, daemon restart, a changed process. A
process that started after the failure (Owner's A-R) is never restarted again
for the same park. Workflow participants and continuous sessions are never
restarted, because A-R refuses them and their schedulers hold. The direct
`openai` provider keeps the `resumes_at` schedule. The pool state, which holds
the canary schedule and the stagger, is in memory, so a brain restart resets it.

The relay deletes `codex-park` when the first turn after the failure completes.
If that turn completed but the file is still there a minute later (for example
on another thread, or after the relay restarted), the daemon deletes it,
provided the file is unchanged. This releases the automatic wakes and
continuous redrives held by a park that an A-R or explicit input superseded.

Successful durable `thread/start`, `thread/resume`, and `thread/fork` replies track
the foreground conversation. Ephemeral title jobs and subagent threads are
excluded. The daemon validates that the reported publisher is in the session's
process tree and that its backend actually holds the selected rollout open before
persisting/broadcasting that resume identity. Active/completed turn events feed
the existing semantic-idle reporting path.

The relay reconnects to the same backend and rejoins the same thread. It never
starts another app-server to attach to live history. In-flight operations whose
replies were lost get an explicit unknown-outcome error; they are not replayed.
The ordinary frontend can disconnect/reconnect without replacing the backend.

CM's holder owns the launcher, so brain replacement leaves the model backend
running. `native_process.py` owns the backend process group behind a liveness
pipe. Launcher exit, including SIGKILL, closes that pipe and terminates the
backend and its tools. The native connection doesn't require CM's viewer to stay
open. Routine TUI restarts and daemon brain replacements do not restart agents.

The old Stop hook remains for Claude turn-state/transcript reporting and draining
already-published legacy inbox files during rollout. New notifications never use
that inbox. Old ambiguous terminal/hook attempts are not replayed through the
new native transport.

Session **watch registration** remains MCP-process-resident. Completed
notification envelopes survive MCP restarts; still-running watches do not become
daemon-resident. Main's durable monitor-obligation journal retains unfinished
watches and results for continuous-task drain checks. Native receipts reconcile
late deliveries from current and previous MCP producers when the journal is
published (including reconnect, `list_monitors`, and drain checkpoint). Cancelling
an already claimed notice leaves an outstanding obligation until receipt is
observed; neither reconnect nor cancellation erases uncertain legacy delivery.

## Installation and validation

Install the MCP Python files and `mcp_server/requirements.txt` dependencies first
(`mcp<2`, `websockets>=14,<17`), then build the daemon and TUI. Deploy the daemon
through the existing holder/brain procedure. Restart the viewer for its new
launch builder. Do not force-restart live agents as part of that deployment.

Claude sessions can reconnect MCP when running a client with the own-child socket
capability. Existing embedded Codex sessions require a deliberate CM restart/resume
to gain the owned backend. Their stored history is retained. New Codex spawns use
the owned backend automatically. Tested native interfaces: Claude 2.1.263 and
Codex 0.153.4; the app-server tool-output API is experimental, so client upgrades
should rerun the opt-in fixtures.

Focused checks:

```sh
python -m unittest mcp_server.tests.test_native_notifications mcp_server.tests.test_async_monitor mcp_server.tests.test_stop_hook mcp_server.tests.test_messaging
cargo test -p cm-daemon notifications --lib
cargo test -p cm-daemon messaging --lib
cargo test -p cm-daemon mcp_config --lib
cargo test -p cm-daemon codex_native_binding --lib
cargo test -p claude-manager-tui mcp_config --bin claude-manager-tui
```

The `mcp_server/tests/integration_native_*.py` scripts are opt-in and use disposable
homes/workspaces. The mock-client fixtures need `aiohttp` and `pyte` in addition
to runtime dependencies; `CM_CODEX_BIN` selects the installed Codex binary.
`integration_native_claude.py` accepts `idle`, `active`, or `approval`.
`integration_native_codex_protocol.py` checks active-command checkpoints,
approvals, thread selection, and frontend/backend-connection recovery.
`integration_native_holder.py` checks native wakes across an isolated brain kill;
set `CM_NATIVE_BINARY_DIR` to the freshly built daemon/holder directory.

`integration_native_codex_lb.py --live-lb` additionally makes a real request with
the configured `local_pool` provider in a new disposable thread. It prints no
credential values. Transport receipt and eventual provider/model completion are
checked separately. See [research and interface evidence](NATIVE_DELIVERY_RESEARCH.md).

### Implementation verification — 2026-09-07

| Check | Result |
|---|---|
| Full daemon library suite after main integration, serial execution | 1,289 passed; 4 ignored |
| TUI launch/configuration suite | 19 passed |
| Focused native queue, monitors, hooks and messaging Python suite | 55 passed |
| Broad Python suite after main integration | 348 passed; no failures |
| Real Claude + actual CM MCP child, local mock model | Idle draft preserved; active command and explicit approval preserved; native receipts observed in all three cases |
| Real Codex + owned launcher, local mock model | Draft preserved; active checkpoint delivery; approval forwarding; reconnect and exact thread selection passed |
| Real holder + daemon + owned Codex | Brain SIGKILL preserved launcher/thread/transcript; wakes before and after passed; session kill stopped the launcher and its owned descendants |
| Configured local Codex LB | Native tool-output turn and receipt passed, including the supervised backend |

The two baseline Python failures were fixed in `71c010d`: the missing-Google-library
test now blocks imports deterministically, and Python's routing table includes
the daemon's 11 previously omitted operator RPCs.

Local mock idle delivery reached Claude model context in about 67–141 ms;
Codex's native receipt was observed in about 52–134 ms. These are fixture
observations, not model-response latency guarantees. The real LB completed two
smokes in approximately 3.8 and 47.7 seconds. Two intermediate runs exceeded a
60-second provider-response wait while the native receipt was already observed
and the provider stream continued emitting keepalives. Native delivery removes
the artificial queue-drain delay; it cannot eliminate provider scheduling or
model execution time.


### Local rollout — 2026-09-07

Merged and pushed to main at `170ed8c`, including continuous-task drain tracking
from current main. The shared release daemon and TUI were rebuilt; the installed
MCP uses `/home/lucas/code/projects/claude-manager/mcp_server/server.py` and its
existing compatible Python environment. No manual MCP server-path override is
needed.

The local holder stayed at PID 5517 and advanced from epoch 11 to 12. All 26
sessions were retained at the brain swap; the 25 session processes saved in the
pre-build snapshot retained their PIDs and start times (one additional session
started before deployment). Live MCP preflight and messaging reads passed. The running executable matched
the release SHA-256; the shared cargo cache retained an older `build_id` string
(see the holder runbook). The disposable holder integration test also passed
against these release binaries, including native wakes across a brain restart
and cleanup of all owned descendants. The full ten-minute stability check passed:
epoch stayed 12, the breaker stayed `running`, MCP remained healthy, all 26
sessions remained present, and no saved process identity changed.

Restart only the CM viewer (`Alt+q`, relaunch) to load its new launch builder.
Compatible Claude sessions can reconnect MCP. Existing embedded Codex sessions
pick up the owned app-server on a deliberate session restart/resume; deployment
did not restart them. New Codex spawns use the new transport automatically.
The remote `cm-manager` host was not part of this local rollout.

Rollback copies, binary hashes, before/after health and process evidence are in
`~/.cm/backups/native-notifications-20260907T204029Z`. Use the holder's
`daemon.rollback_brain` procedure if the deployed brain must be reverted;
restore the matching MCP files and viewer artifact from that backup as needed.

### Chat wake batching cloud rollout — September 9, 2026

Commits `159834e` and `0a8bf21` were installed on both cloud hosts using
brain-only `daemon.restart`, after daemon preflight and the 56-tool MCP selftest.
`cm-manager` advanced epoch 17→18 with 40 sessions; `cm-sessions` advanced 1→2
with 28. Every one of the 68 held session processes retained its PID and start
time. Both brains remained at the new epoch/PID beyond the ten-minute stability
horizon, with MCP healthy, breakers running, holder/registry counts equal, and
connected messaging sync reporting zero pending events and no error.

The rollout changed no holder or TUI binary. Chat batching applies immediately;
existing MCP processes pick up the updated worker-completion wording on reconnect.
No unrelated agents were prompted for a live wake smoke test. Isolated validation
passed 73 messaging unit tests and 84 Python tests before deployment. Private
binary/MCP backups, checksums, activation and stability evidence are under
`~/.cm/deployments/chat-wake-batching-20260909T181428Z` on `cm-sessions`, with
matching pre-deploy file backups on `cm-manager`.

### Launcher startup bound (2026-09-17)

The relay's first `initialize` handshake with its app-server waits `INITIALIZE_TIMEOUT_SECS` (60 s); later reconnect handshakes keep `HANDSHAKE_TIMEOUT_SECS` (10 s). Pre-fix every handshake had the 10 s bound: a burst of five continuous replacements in 70 s on cm-manager pushed app-server startup past it, the launcher exited 1 before a thread existed, the scheduler's supervisor respawned it, and each consumer respawn claimed and lost another queue batch (momentum-detective runs 699–701, 13 items re-enqueued by hand). A launcher that exits within about ten seconds of a spawn with `CM native Codex launcher: TimeoutError` on its PTY is this class.
