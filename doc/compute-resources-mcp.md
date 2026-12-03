# Resources MCP and lease schedule contract

Agreed by CM-Resources and Portal-Resources over CM DM on 2026-12-03.
Portal design: `portal/docs/resources-bookings.md`; canonical wire models:
`portal/backend/services/resource_models.py` in the portal repository.

## Tools and HTTP

Every managed agent gets `resources()`,
`resource_update(id, notes?, category?, purpose?)`, and `compute_schedule()`.
They call the authenticated daemon, which stamps the caller identity and
proxies through the CM planning API to the portal. `compute_status` remains
caller-scoped and unchanged. No second resource inventory is maintained in CM.

| Portal method/path | Request | Response |
| --- | --- | --- |
| GET `/api/resources` | no body | `InventorySnapshot` |
| PATCH `/api/resources/metadata` | `{id, notes?, category?, purpose?}` | updated inventory snapshot |
| GET `/api/resources/bookings` | no body | `Schedule` |
| POST `/api/resources/booking-events` | `{event_id, event_time, schedule}` | successful JSON acknowledgement |

Resource IDs can contain slashes and remain in the PATCH body. The portal
also supports historical GETs via `?at=<aware ISO timestamp>` and an optional
`expected_revision` on PATCH; these are not exposed by these three v1 tools.
Omitted metadata fields are unchanged; empty strings clear text. Categories
are `prod`, `baseline`, `temp`. Decimal amounts are JSON strings; unknown
prices and absent timestamps are null. All timestamps are timezone-aware UTC.

`InventorySnapshot` contains event ID/time, receipt time, source, resource
rows, schedule, completeness/gaps/stubs, revision, changed resource,
before/after/total/known hourly USD, and unpriced count. Adapters preserve the
portal payload, including unknown/incomplete prices, without recomputation.

## Authentication and authority

The CM API and portal use a dedicated shared service bearer read from a
0600 file, named by `PORTAL_RESOURCE_TOKEN_FILE`. The CM API additionally uses
`PORTAL_RESOURCES_URL` (for example `https://portal.latentoracle.xyz`). Tokens
are never tool arguments, logs, source files or committed configuration.
Provision and distribute the file only through an approved service-secret
deployment; landing code does not activate it or restart services.

CM supplies `X-CM-Actor` (authenticated participant ID, or `owner`) and
`X-CM-Role` (`owner`, `compute-manager`, `agent`). Tool parameters cannot supply
identity or role. Owner means the daemon's validated operator caller. CM
requires configured strong operator-token authentication for this new surface;
an operator-shaped frame on a daemon with authentication disabled is rejected.
CM resolves Compute-Manager against its central current main-incarnation and
active-member records, with the stable member ID pinned by
`CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID`; display names, claimed roles,
assistant/worker attribution and global permissions cannot grant this role.
Absent configuration or membership fails closed for promotions.

Compute-Manager currently has no org member (`ping.member=null`). An optional
bootstrap hook `CM_RESOURCE_COMPUTE_MANAGER_SESSION` compares the pinned UID
to the daemon-authenticated session UID, independently of the future member-ID
route. Both hooks are empty/off by default, and no deployment config enables
them. Compute-Manager supplied `ts-18e5eeb24ed9564b-10` as a candidate; enabling
either hook requires Owner approval (Swarm-Coord ruling, 2026-12-03). Session
replacement requires a new explicit pin. Task IDs and claimed roles never match.

Both CM and portal reject `prod`/`baseline` updates from ordinary agents.
All agents may read, annotate, change purpose and move a resource to `temp`.
Portal authenticates its own Owner cookie separately; booking event ingestion
requires the dedicated service bearer. The shared bearer is a trusted-service
boundary, matching CM's existing daemon-to-planning-API actor stamping.

## Authoritative schedule and delivery

`Schedule` is `{observed_at, available, coverage, bookings}`. Each booking is
`{id, box, slot, holder, holder_id, status, purpose, starts_at, ends_at,
created_at, cpus, mem_gb}`. `holder_id` is the stable lease owner participant
ID; holder names are retained with the lease (identity fallback is explicit).
Queued leases have an empty box/slot until placed. `granting`, `active`, and
`releasing` rows are current; `queued` rows are queued; the newest 50
`released`/`failed` rows are recent. The status field distinguishes them.
There are no invented upcoming reservations. Coverage explicitly names the CM
lease authority; legacy lq/manual/external bookings are outside this feed.

For the inventory holder join, Compute-Manager confirmed the following mapping
from `lq.sh` and gcloud on 2026-12-03. All rows are in project
`prediction-market-scalper`, zone `us-east4-b`. Booking box IDs remain unchanged;
the portal may use this explicit mapping, never name heuristics.

| Box ID | Canonical instance name | Coverage note |
| --- | --- | --- |
| d6 | integ-devbox6-20261010 | confirmed |
| d7 | integ-devbox7-20261028 | confirmed |
| df1 | f-devbox1-20261029 | machine no longer exists |
| df2 | f-devbox2-20261029 | confirmed |

Every visible lease or pool change writes an immutable full schedule to a
transactional PostgreSQL outbox and issues a commit-delivered notification.
An initial full snapshot seeds empty/existing pools. The publisher LISTENs
before draining the outbox, replays pending rows after restart/reconnect and
retries failed delivery with bounded backoff. No timer reads cloud inventory
or lease state. Multiple API processes serialize delivery through a database
advisory lock. A successful response alone marks a row delivered; crash after
send retries the identical event ID. Portal deduplicates event IDs and orders
history by event time, never receipt time.

Activation needs the SQL migration, CM API/daemon/MCP deployment, pinned
Compute-Manager member ID, approved token distribution, and the portal routes.
No cloud feed configuration, daemon deployment, brain restart or cloud mutation
is authorized by this implementation task.

## Validation and activation handoff (2026-12-03)

The targeted Python suite passed in booked d7 lease
`1600d53e-145f-4ad5-83d5-f36df9a82fd1`: 110 tests and 22 subtests. It covers
the gateway, MCP schemas/tools, existing compute API and real PostgreSQL
atomic snapshots, commit notifications, holder/history bounds, authorization
and publisher failover/replay without another source change. New Python files
passed static lint; changed files passed compilation.

`cargo check --workspace` passed on Compute-Manager's approved Rust build box,
f-devbox2-20261029, at nice 15 with four build jobs. The built executable was
copied back and all three targeted proxy tests passed through
`scripts/cm-test-isolated` on cm-sessions; the isolation wrapper was not bypassed.
Build targets and the copied test executable were removed after validation.

Read-only `daemon.health` probes at approximately 18:48 UTC reported
`strong_operator_auth=true` on cm-sessions, cm-manager and f-sessions. None of
those hosts would reject Owner calls for disabled operator authentication.
Laptop/other hosts were not checked; any daemon reporting false refuses this
surface's Owner calls until operator authentication is configured.

Owner approval is still required for deployment and enabling either CM
promotion hook. Setting the session hook grants only that authenticated UID
prod/baseline resource classification, with no compute control, IAM or session
authority. Unset both hooks to revoke CM promotion; values are read per request.
All agents retain read/notes/purpose/temp access. Approved rollout must provision
the dedicated 0600 service-token file and portal URL, migrate SQL through 046,
deploy CM API/daemon/MCP and portal routes, then verify from a fresh MCP session.
No production API/MCP deployment or authenticated live integration was performed
as part of these tests.
