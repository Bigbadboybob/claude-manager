# Bounded compute status

Agreed with Compute-Manager and assigned by Swarm-Coord on 2026-12-03 after
a 5,307,617-byte status response exceeded the daemon's 4 MiB frame cap.

`compute_status(lease_id="", history=False, limit=20, cursor="")` keeps existing
no-argument and lease-ID calls valid. No arguments return only the caller's
live/queued leases. A lease ID returns exactly that owned lease (404 otherwise)
and retains the idle-notice acknowledgement. `history=True` returns terminal
history only, ordered by `(COALESCE(released_at,created_at),id)` descending.
History pages accept 1–50 rows, default 20; pass `next_cursor` as `cursor` until
it is null. A cursor is validated against the caller's terminal lease and its
ordering timestamp. Cursor needs history; history/cursor cannot accompany a
lease ID. Neither pagination nor default status acknowledges idle notices.

The queue includes only owned leases, retaining their global queue positions;
an exact lease call includes only that lease's queue entry. Pool occupancy and
earliest-capacity-change ETA retain their existing meaning.

Run, checkout-cleanup, cleanup-skipped and error details above 16 KiB are
shortened with `<field>_truncated: true`. Small receipts remain unchanged;
complete log/JUnit artifacts remain on disk under the returned run path.
Large strings retain their end; deeply nested/wide receipts may lose fields,
but their rc/path/tail/error scalar fields are preferred. Status never silently
drops live leases to fit: a final encoded API response above 1 MiB returns HTTP
413 directing the caller to one lease or a smaller history page. The daemon
independently rejects status results above 1 MiB, including from an old API,
before constructing its control response.

Deployment requires the API file, daemon binary and MCP server/schema together;
no migration, node script or box configuration change is needed. This branch
does not deploy or restart services. Existing agents can use their old calls;
fresh tool discovery exposes history/limit/cursor.

Validation: booked CM-CMRES-D6-1-1203 (d6 pair 1,9, transient scope16G,
nice10) passed 77 real disposable PostgreSQL16 API tests +16 subtests and
108 MCP/schema/node/executor tests +6 subtests, with no skips. The fixture's
CM_TEST_PG_BIN selects existing test binaries (default remains PostgreSQL17),
and initializes UTF8 for the multi-megabyte Unicode regression. Workspace
cargo check passed on the approved df2 build slot; two daemon proxy tests
passed through scripts/cm-test-isolated with a private target. All Rust build
scratch/executables were removed immediately after validation.
