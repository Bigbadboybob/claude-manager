# Resuming a session without changing its identity

Use **Alt+s → Resume** in the workspace on the host that owns the conversation.
Both local and cloud viewers ask that daemon to resolve the selected transcript.
For a known conversation, CM reuses its original session UID, task, parent,
workspace, label, permissions, memory cap and saved session preferences. The
Codex/Claude transcript is resumed in place. Codex's saved/host permission policy
continues to apply; this path does not add a permission override to `codex resume`.
Fresh sessions keep their existing YOLO launch behavior.

Messaging identity is `agent:<daemon-id>:<session-uid>`. Keeping both components
preserves the person's name, channel memberships, DMs, receipts and personal
notification preferences. A resume does not create another messaging person.
The picker’s current task and default label cannot reparent or rename a known
session. An exited viewer row is replaced rather than duplicated.

Only **inactive** sessions can be resumed. If either the conversation or its
original CM UID is running, CM refuses and tells you to attach to it. Concurrent
resume requests reserve both the transcript and the UID until spawning completes.
Workflow and continuous-task identities remain owned by their controllers; use
the workflow or continuous-task controls to resume those sessions.

## Spawner and group

A revive keeps the recorded spawner, including Owner. A fork creates a new
identity and credits the same spawner as its source. The result records the
requester separately in `forked_by_uid`. The requester still has to be allowed
to read the source and use the destination. Forks do not inherit global access.

A task fork works for the source member as an assistant or worker. A new
workspace copies an explicit sidebar choice. An existing shared workspace
keeps its own choice. A source with no task defaults to a top-level task,
which requires global access. Callers can specify an authorized parent.
For an item fork the central workspace reservation selects the member.
When forking someone else's session, a conflicting reservation is refused.

## Closing a worker

Only Owner may close an Owner-created session, the main session of a direct
report, an X5 seat, or an immediate worker of any of those sessions. A worker
can itself be a direct report. The daemon checks each spawner, including
retained exit records. A session designated or revived by Owner stays protected
at any depth. The viewer still allows Owner to close it.

Before enabling this policy, put the stable UIDs of special seats on their
hosts in `daemon.toml`. Use `roots` for X5 seats and `sessions` for individually
protected sessions, including prior revivals and those performed by an agent
at Owner's request. The daemon records an explicit Operator `session.revive`
or picker Resume on the original UID before publishing the session. Automatic
recovery and handoff preserve existing marks without granting new ones.
Record each new UID when a fork replaces a protected session. Retain the previous entry for
resumes. Reload the config after changes. A spawner on a different daemon
whose ancestry cannot be resolved locally stays protected. The daemon also
protects sessions with recorded typing through the viewer attach stream.
Navigation and agent-sent keys do not set that marker. The marker cannot identify
past Owner conversations across every restart. The caller must check for
direct Owner work and designations before proposing a close.

```toml
[owner_close]
roots = ["ts-example-x5"]
sessions = ["ts-example-revived"]
```

For a deeper worker, verify there is no live duty, pending handoff or evidence
at risk. After a current `report_done` or two hours of idle time, DM the lead
the UIDs and proposed closing time. Allow ten minutes for objections. Stop if
anyone objects. The daemon checks the earliest eligible time and current idle
state. The caller is responsible for sending the notice and checking replies.
Only an already authorized caller can then deliberately close the worker.
Automatic task cleanup leaves this entire tree and its live checkouts alone.
CM-managed scheduler and workflow roots retain their own lifecycle.

A transient viewer attach failure leaves the resumed worker running and queues
another attach. Disconnecting the viewer does not stop the worker. For an explicit
resume, a missing transcript or ambiguous identity is an error; CM does not
silently launch a fresh conversation instead.

## Persistence and upgrade behavior

The daemon keeps `~/.cm/daemon-resume-identities.json`, an atomically written
metadata archive separate from the live registry and bounded exit cache. Closing
a row, evicting an old exit tombstone, or restarting the daemon does not discard
the archived identity. Current session data remains authoritative for transcript,
task and permissions. The viewer's background snapshot sends only an allow-listed
set of presentation preferences; it cannot change those authorization fields.
Full viewer entries also accompany new close tombstones so an immediate edit/close
cannot outrun the background preferences push.

Pre-upgrade workspace entries and exit tombstones are used as recovery sources.
CM can only restore metadata those older versions actually recorded. Settings
already discarded before this change cannot be reconstructed. A transcript with
no surviving CM ownership record receives its first known CM identity. Multiple
conflicting ownership records require an explicit repair rather than an arbitrary
choice. Resume is host-local; copying a transcript to another daemon does not
transfer its messaging identity.

Snapshot **seeding** remains separate: it deliberately creates a new session and
identity. Process-local state, such as an MCP-process-resident monitor, must be
rearmed after the agent process restarts; transcript and durable CM identity are
preserved, not arbitrary process memory.

New viewers call the operator-only `session.resume` method. An older daemon
rejects that method without spawning a replacement. Updated daemons also apply
identity recovery to an older viewer's `add_session(resume_id=...)`; install the
new viewer to hydrate all returned metadata correctly.

## Verification

Targeted isolated Rust coverage checks durable archive recovery, simultaneous
requests, live conversation and live UID rejection, ambiguity, scheduler ownership,
corruption handling, authorization, restore metadata and local/cloud viewer
hydration. Existing launch, revive, persistence and background-push tests cover
adjacent behavior.

`mcp_server/tests/integration_session_resume_identity.py --daemon-binary <binary>`
uses a private HOME, isolated daemon and installed Codex against a mock model. It
checks running-session rejection, closure and daemon restart, original UID/task/
permissions/preferences, history restoration and a completed subsequent turn.
It never connects to a live CM daemon or sends a real model request.
