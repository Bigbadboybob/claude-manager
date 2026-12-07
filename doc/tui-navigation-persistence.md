# TUI navigation and manifest persistence

`tui-sessions.json` contains viewer metadata, not terminal buffers or
transcript contents. During normal operation the viewer snapshots it on a
dirty mark at most once per second, then canonicalizes and compares the JSON
on a background thread before an atomic write. Normal shutdown flushes the
latest dirty state. Object keys and set-derived arrays have stable ordering.

The navigation paths are:

| Path | Persistence behavior |
| --- | --- |
| A-j/A-k, A-h/A-l, A-;/MRU, focus events, scrollback, redraw | No dirty mark. MRU is in memory. |
| A-v sidebar view | No immediate dirty mark; the current view is saved on normal quit or with another actual metadata change. |
| Revealing a filtered/folded cursor target | Unfolding caused by navigation or drawing is saved on normal quit or with another actual metadata change. Explicit fold/section edits still mark dirty. |
| Org tick and anchor migration | An actual change to the derived anchors or translated legacy fold keys marks dirty; an unchanged plan does not. |
| Remote member/workspace assignments | A new request writes its assignment and receipt together; publication waits for durable completion. Replayed receipt IDs do not mark dirty. |
| `manifest.watch` updates | Activity and attention alone do not mark dirty. A changed name, engine/model/effort, org, permissions or transcript binding does; adopting or removing a session also can. |
| PTY/render tick | A new transcript binding or session lifecycle change can mark dirty; ordinary output and scrollback do not. |

Independent remote updates can of course arrive during navigation. A pending
real metadata change is not attributed to the key the user happened to press.

For a laptop-specific trace, start the viewer with `CM_TUI_PERSIST_DEBUG=1`.
Once a minute stderr reports dirty-call counts by source file and line,
completed physical writes, writes attributed to each dirty call site in that
write's coalesced batch, and serialized byte sizes of top-level values. A
single write may have multiple causes; their counts need not sum to the total.
The size sample initially comes from the saved file, then from the most recent
serialized snapshot. It excludes JSON object keys and separators, and prints
no manifest values. The diagnostic is disabled by default.

Current main already archives eligible long-closed workspaces and caps
tombstones per workspace at restore (`app/archive.rs`). Archived workspaces
are read lazily on reopen. Skipped remote entries are deliberately retained
and sidebar receipts protect request replay; removing either without a
recovery protocol would lose information. Existing saved display anchors and
receipts can outlive a workspace. An orphaned implicit anchor containing no
placement information is discarded on the next save; meaningful and explicit
anchors are retained. A laptop composition sample is needed to
attribute its reported 2.4 MB before claiming an actual size reduction.
