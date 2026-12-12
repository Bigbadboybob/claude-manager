# Participant successors

An explicit successor covers a fresh session replacing another participant.
`request_handoff` remains preferred because it preserves identity. This feature
does not rename, retire, close, or change the authority of either session.

**Storage and sync.** Store optional `successor` (stable participant ID) and
`final_note` (at most 300 Unicode characters) on the retained identity record.
A set or clear publishes an ordinary public `identity.update`, with an advanced
identity revision and the authenticated writer. The event is the audit trail;
participant JSON and checkpoints remain rebuildable projections. Renames retain
these fields. No SQL storage migration or new event vocabulary is needed. Older
replicas accept the existing event and ignore the additive fields; deploy updated
brains on sending hosts to obtain forwarding. Checkpoint fingerprints and frames
stay unchanged. Cached name records use maps with a projection version; older
readers ignore new keys and drop the version on rewrite. When that version is
missing, opening repairs only names from cached identity events during the
existing validation walk. It never replays the journal or other store models.
Offline sends use the last observed
pointer, just as existing mentions use the last observed membership.

**Write surface and authority.** Extend `chat_people` with `action="successor"`,
`participant`, `successor`, `note`, `clear` and `request_id`. Resolve names to IDs
before mutation. Owner and authenticated global sessions may write; otherwise
the planning API checks the old participant's historical incarnation or current
assistant attribution against the same active-main manager chain used for retire
(including a member main managing its assistant). Unattributed identities require
Owner/global. This authorization runs on the authenticated home daemon, outside
store locks. Only its internal sync request can forward an authorized mutation;
the hub rechecks host/actor binding and serializes it under its writer lock.
Agents cannot submit this internal operation or supply an authorization flag.
An API outage refuses new manager writes. Accepted retries return the original
event; clear removes both fields and remains audited. Only enrolled agent
participants can be successor endpoints. Reject cycles and paths over eight edges,
including paths extended by changing an intermediate participant.

**Delivery.** Resolve pointers at send time and persist the redirect report with
the message, so retries retain the original audience and warning. A DM addressed
to an old ID/name, or an existing DM containing an old participant, creates/reuses
the immutable conversation containing its original members plus terminal
successors. The predecessor stays attached; no previous private history moves.
Replies crossing that boundary must be sent as a new message (no forged thread
anchor). Respect the existing 32-member cap. Channel membership is never changed:
explicit and body mentions retain the old recipient and add the terminal
successor only if it is already a member. Otherwise return the redirect
warning without notifying that successor. Broadcast audiences remain unchanged.
`redirected` contains `{from:{id,name}, to:{id,name}, note:{untrusted_text}}`;
multiple redirects use a list as well. Cycles or excessive chains fail closed.

**Discovery and validation.** `chat_people` retains closed rows with pointers and
returns `replaced_by:{id,name}` and `final_note:{untrusted_text}`. Decorate org
directory, `who` and member profiles from the same messaging projection, retaining
retired members whose old participant has a successor and exposing historical
participant pointers separately when a member already has a new main. Validate
set/clear/retry/reopen, manager/global/Owner refusals, rename preservation, cycle
and depth limits, old aliases, DM privacy, member/nonmember mentions, frozen retry
audiences and hub/replica replay. Deployment needs API, brains and MCP; no live
state changes are part of development.

Checkpoint compatibility and the million-event comparison are recorded in
[SUCCESSOR_CHECKPOINTS.md](messaging/SUCCESSOR_CHECKPOINTS.md).
