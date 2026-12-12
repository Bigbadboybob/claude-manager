# Transcript rotation (#24)

Claude Code rereads a session's whole transcript on every resume, and
compaction appends to the file without shrinking it. A transcript of 1–2 GB
therefore makes a session slow to start and laggy to drive. CM *rotates* such
a session: it restarts it at the same CM uid in a fresh transcript that holds
only the conversation after the latest compaction boundary.

## When it runs: at a turn end

An agent that is woken by messages and finished background jobs is idle for
only a moment after each turn, so a rotation cannot wait for minutes of idle.
CM starts a due rotation from the turn-end report itself (`session.turn_ended`
/ `session.agent_report`), about 300 ms after the turn ends. A session is
due when:
- its transcript is over `max_bytes` (the policy; a before-notice goes out on
  the first such turn end, and the rotation follows at the next one), or
- a rotation is armed for it: an agent's `rotate_transcript`, or an
  operator's forced one (Alt+T) that met a turn in progress. A forced
  request that is refused for a reason that clears by itself (the agent is
  mid-turn, a job is running, a wake is being delivered) returns
  `armed: true` and runs at the next turn end. A forced request while a
  rotation or handoff of that session is running is refused, not armed. Arms
  persist across a brain restart (`rotation-arms.json`); one that finds no
  usable turn end in 6 h is dropped, and so is one whose session exits.
  Alt+T, A-R or a revive while a rotation runs is answered with its phase
  and how long it can still take ("transcript rotation in progress:
  delivering the fork's first message (started 1m10s ago, at most 2m40s
  left)"), shown as progress, not as an error.

The 5-minute policy pass stays as a fallback.

**Wakes are held, not raced.** CM holds a session's native wakes (chat
messages, monitor fires) while it rotates or is handed off, and, for at most
10 minutes in all per due episode, while it is due and a turn-end attempt was
refused by something that clears in seconds: the agent was mid-turn, or a
wake was being delivered. Long-lived reasons (working-background, background
jobs, Owner around, a scheduled wakeup) never hold wakes. Held wakes stay
`pending` in the durable queue (`notifications/<uid>/hold`, shown as `hold` in
`notification_status`) and go to the new process once the rotation finishes,
after its after-notice. Rotation and handoff notices are exempt, and a hold
does not stall an MCP activation.

Each hold has one owner (a due rotation, a running rotation or a running
handoff) and only that owner lifts it; a due hold never replaces a running
one's. An exit lifts a due hold, and a brain start clears every hold left by
the previous brain (the recoveries below hold again if they run).

## How a rotation runs

`daemon/src/rotation.rs`:

1. Record an in-flight marker (`~/.cm/rotations-inflight.json`), then stop
   the process (`killed_by = "transcript-rotation"`). MCP monitors treat the
   stop as "still running" for up to 5 minutes. The TUI keeps the row (also
   a worker's section and placement) and reattaches it to the new process on
   its own: the stop's Exited diff (or the attach stream's End) marks the uid
   as respawning. Meanwhile a NotFound from the daemon is the gap, not a
   gone session, so the row never settles to exited. The gap ends when the
   reattach succeeds, on any other exit of the uid, or after 10 minutes. If
   the rotation (or handoff) fails and leaves the session down, the daemon
   says so with an Exited diff `killed_by = "transcript-rotation failed"`
   (`"handoff failed"`): the row shows exited and stays, and A-R revives it.
   A-R during the gap is a revive (never a kill) that the daemon decides:
   `session.revive` and `start_session` at that uid refuse while a rotation
   or handoff of it runs (the row keeps waiting), and a revive refused
   because the session already runs reattaches. After A-R's own kill,
   "still running" is shown as a failure (the kill did not land). A TUI from before #24 lacks all of this
   (Owner's laptop on 2026-10-26: frozen pane, then "revive failed"), so the
   daemon and the TUI ship together.
2. Respawn through the normal revive path as
   `claude --resume <old> --fork-session --session-id <new>`. The uid, chat
   name, org seat, task, workspace and global permissions are unchanged.
   For files over 5 MB, Claude copies only the chain after the last
   `compact_boundary` into the new file. A 1.7 GB transcript forked in 23 s
   (warm cache, 480 MB peak memory) to a 0.3 MB file on cm-sessions.
3. Deliver the after-notice. It tells the agent to re-read its board items
   and standing rules from CM, and its first message is what writes the new
   file. A `turn_end` monitor absorbs the turn this notice causes; it does
   not fire it as the worker's completion.
   For a Claude session (the fork, and the original on a fallback) the
   notice goes in once the new process's composer is drawn and its screen
   has been still for 1.5 s. A large transcript keeps loading after the
   process is up, and text typed meanwhile sat unsent (a 1.07 GB fork on
   2026-10-26). The wait ends early when the transcript already records a
   new turn (the process is up; Claude queues what is typed while it
   works), 10 s after the composer is first drawn (a busy footer never
   settles: both of EP's waits on 2026-11-07 ran their full 239 s, and the
   notice was then recorded within 5 s), or when Owner types in it: then
   nothing is typed into their draft, and the notice goes to the native
   notification queue instead. Until the transcript records the notice, CM
   presses Enter if it is visibly sitting in the composer (up to 3 times,
   10 s apart), or types it once more if it vanished while the agent sits
   idle. Human input stops this.

   **Session crons** (`CronCreate` wakeups) live only in the process. CM
   notes them before the stop (the Stop hook reports id, schedule and
   recurring), recovers each prompt from the last 64 MB of the old
   transcript (`CronList` results and `CronCreate` calls), saves them to
   `~/.cm/session-crons/<uid>.json`, and names them in the after-notice
   so the agent re-creates them. An A-R restart does the same in its
   `[cm-restart]` notice; crons no longer count as background work there.
4. Confirm the rotation from the new transcript, not from keystrokes, within
   180 s plus 60 s per GB of source (fractional; at most 20 min). The fork
   took if it recorded the after-notice's marker or any new turn: a Claude
   fork's file is only written when its first message is recorded, whatever
   that message was; a Codex fork needs a new user row after its copied
   history. A Claude fork is checked at the file the daemon pinned with
   `--session-id`, whatever the row's `transcript_path` says meanwhile, and
   the whole file is searched for a message row: a fork opens with metadata
   and `file-history-snapshot` rows, and EP's first message on 2026-11-07
   sat at byte 275,257, past the 256 KB the check used to read, so a fork
   holding Owner's turns was rolled back. While a fork starts or is
   verified, no hook report or detector push may bind the session back to
   the source transcript.
5. If it is not (an API error, a rate-limit menu, an early exit), resume the
   old id unchanged and tell the agent. **A fork with new turns is never
   rolled back:** if its file holds a message it is kept (and resumed on
   the fork if it exited). At the deadline it is also kept, with an alert to
   Owner, when Owner typed in it, its file exists, or it is mid-turn; only
   an empty, untouched fork is discarded. A fallback re-sends the restored
   binding to viewers (`manifest.watch` Updated), so the TUI row and its
   A-e picker follow the session back to the original transcript. The policy then leaves the session
   alone for 6 h, doubling with each consecutive failure (at most a week;
   the counts persist in `~/.cm/rotation-failures.json` across restarts).
   Owner is alerted at once when a failed rotation leaves the session not
   running, and from the second consecutive failure otherwise.

The restored session's own `--dangerously-load-development-channels`
startup confirmation is accepted by CM for up to 3 minutes after launch, until
Claude's composer footer appears; the banner alone does not stop the watch (a
large resume or fork draws it before the dialog). Before
this, a rotated fork could stop at that dialog until someone pressed Enter.

A brain restart between the stop and the confirmation leaves the marker. The
next brain resumes a session that is not live on its original transcript
(and tells it). A live session still on its original transcript is left as
it is. A live fork that has not confirmed gets the after-notice again and is
verified the same way (at the pinned file the marker records): on success
the lineage is recorded, otherwise it is rolled back to the original
transcript. A fork that is not live but holds turns is resumed on the fork.

CM never writes into Claude's files. The old transcript stays as it was, and
the lineage (old id → new id) is kept in `~/.cm/daemon-resume-identities.json`
(`rotated`). The A-s Resume / A-e Transcript picker labels the old file
`(rotated → <new>)`.

## Triggers

- **Automatic** (`[transcript_rotation]` in `daemon.toml`, on by default).
  The first release rotates on size only:
  ```toml
  [transcript_rotation]
  enabled = true
  max_bytes = 800000000      # 800 MB; to be lowered once big rotations are timed
  max_compactions = 0        # 0 = off; N rotates after N compact boundaries
  idle_secs = 300            # agent idle at least this long
  owner_quiet_secs = 600     # Owner has not viewed or typed in it for this long
  check_secs = 300
  loading_cap_secs = 600      # reconcile a still-loading fork after 10 minutes
  ```
  Each pass stats the transcripts and reads only files of at least a quarter
  of `max_bytes` for compactions (when counted), on a thread at nice 19 and
  idle I/O priority. One rotation runs at a time per host, with a 2-minute
  pause between them; each pass starts at most one. A before-notice is
  published once per transcript, and never to a session the boundary will
  refuse anyway (a workflow participant, a continuous session mid-run).
- **Operator:** `rotation.cancel {uid}` (or **Alt+t** in the TUI) removes an
  armed request and its due hold. A rotation already running continues.
  `session.rotate_transcript {uid, force?, reason?}`, or
  `{uid, status: true}` to read the latest record. In the TUI, **Alt+T** on a
  Claude row asks first, naming the session and its transcript size. It is
  forced: it skips the idle and Owner-quiet waits, but anything in flight
  still refuses.
- **Agent:** the MCP tool `rotate_transcript(reason=...)` queues a rotation
  of the caller's own session only. It runs at the next safe boundary,
  whatever the transcript's size.

## Safe boundary

At a turn end (or when forced) the agent need not have been idle for
`idle_secs`, and queued wakes do not block (they are held). A wake already
handed to the old process and not yet seen in its transcript
(`submitted`/`uncertain`, under 10 minutes old) does block: a kill could lose
it. Owner-quiet applies to the automatic policy only. The unsent-draft check
applies to everyone except an operator's (Owner's) forced request. Otherwise a rotation is refused or deferred unless all of
these hold:

- the session is live, Claude and not bash;
- it is idle (for `idle_secs` on the fallback pass), with no tool call or
  background job in flight. A job whose process is gone has exited and does
  not count, even if the agent's last snapshot still lists it;
- (a pending scheduled wakeup no longer blocks a rotation: it is carried
  over, see step 3; a handoff to another engine still waits for it);
- on the fallback pass, it has no queued native notices and no receipts
  under 10 minutes old (other than rotation's own). An unconfirmed receipt
  older than 10 minutes never blocks, and one older than 24 h is retired
  (`cancelled`, `retired: "stale_receipt"`);
- Owner has not viewed or typed in it for `owner_quiet_secs`, and has not
  typed in it since its last turn ended (an unsent draft may be in the
  composer; a forced rotation skips this);
- it is not a workflow participant;
- it is not a continuous task with a run in flight (and continuous
  supervision does not respawn a session while it is being rotated);
- no other rotation is running on the host (checked and claimed under one
  lock, so Alt+T and a policy pass cannot both start).

A continuous task's fires (scheduled, queue admission, run_now) skip as busy
while its orchestrator is being rotated, so the scheduler never mints a second
orchestrator in the gap.

## Resume paths follow `continued-in`

Separately, when Claude itself moves a conversation (a background-session
handoff appends `{"type":"continued-in", …}` to the old file), every CM
resume path follows the chain to the newest file and rebinds the row:
daemon restore, revive, `session.revive`, A-s Resume, brain-restart
adoption, and the TUI's startup restore and A-O
(`daemon/src/transcript_chain.rs`). The scan mirrors Claude's reader: a
record followed by more conversation means the old file was resumed anyway
and is no longer superseded.

## Visibility

`list_sessions` rows carry `transcript_bytes` and `rotation`. The sidebar
badge shows `⧉1.7G` past 800 MB, and the A-i peek shows the transcript size.

## Codex

Codex rollouts grow the same way: on cm-sessions, 1,817 rollouts take 17 GB
and the largest is 3.2 GB. `codex fork` is the equivalent of Claude's fork,
and already compacts: forks of a 257 MB rollout with 52 compactions came out
at 7–9 MB. An explicit rotation (Alt+T, the operator RPC, an agent's
`rotate_transcript`, or `session.handoff` with nothing to change) rotates
Codex too: the fork's new rollout is bound by the detector, and the
rotation confirms once it records the after-notice's marker. The automatic
policy stays Claude-only for now. See [session handoff](session-handoff.md).

## Retention: old Codex rollouts are compressed (Owner, 2026-12-12)

On cm-sessions and cm-manager, a weekly cron (Sundays 03:30 UTC, marked
`cm-codex-compress` in lucas's crontab) compresses `~/.codex/sessions/**/*.jsonl`
rollouts whose mtime is more than 14 days old into `<file>.jsonl.zst`. It
skips any file a process has open and any transcript CM still references
(`~/.cm/daemon-sessions.json` / `daemon-tombstones.json`). Each original is
removed only after `zstd -dc | cmp` verifies the copy, and a manifest records
the path, both sizes and the original's sha256. The script and the manifests
are in `~/.local/share/swarm-coord/codex-compress/`.

**To resume or fork a compressed session, decompress its rollout first:**
`zstd -d --rm <path>.jsonl.zst` restores `<path>.jsonl` byte-for-byte.
Then run `codex resume`, A-R or fork as usual. Pickers and resume paths that
scan for `*.jsonl` do not see a compressed rollout until it is restored.
