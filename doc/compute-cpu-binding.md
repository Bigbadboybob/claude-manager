# Booking CPU binding and lq split

Compute-Manager explicitly agreed on 2026-12-03 at21:56:10Z that every booking,
including callers formerly requesting loose execution, must be confined to its
reserved CPU pair. Swarm-Coord chose the existing node pin mechanism, with no
new executor flag. EP approved the d7 pair map at21:58:56Z (relayed by
Swarm-Coord); full split starts23:00Z. Worker changes are staging only; the
coordinator runs the API restart. Running leases are unchanged.

## Behaviour

The API schedules every new grant with `pin=cpuset`, and marks its lease row
pinned. At executor poll it injects the current authoritative lease cpuset for
pending/reclaimed legacy grant actions, including payloads with pin=null or
JSON-encoded legacy payloads. A missing reserved cpuset fails closed. The
existing executor passes --pin; the existing node applies AllowedCPUs on the
lease slice and taskset for run commands. No node script, executor, daemon,
MCP schema or SQL deployment is required. This API-only change does not activate
the separately staged process-isolation code.

The caller's optional pinned=false remains accepted but no longer opts out of
CPU containment. Jobs that intentionally ran loose receive only their reserved
CPUs. Existing active leases, processes, cgroups and node records are not
modified by this API deployment. Pending grants that already partially reached
an old node with different parameters may be refused by the node's existing
idempotency check; the existing API then confirms their release before freeing
capacity. Never clear that reservation manually or reuse the terminal UUID.

## Pair ownership

| Box | Booking | lq / held |
| --- | --- | --- |
| d7 | 0,8; 1,9; 4,12; 5,13; 6,14; 7,15 | 2,10; 3,11 from23:00Z |
| d6 proposed, still HOLD | 0,8; 3,11; 4,12; 5,13; 6,14; 7,15 | 2,10 held to22:30Z; 1,9 outside current seven-slot node pool |

There is no automatic integration between PostgreSQL lease reservations and
lq's lane_grant registry. Compute-Manager stopped new lq placement on d7's six
booking pairs; existing lq grants end6,14@22:00Z,
0,8/1,9/4,12/5,13@22:30Z,7,15@23:00Z. Do not stop those runs. Do not claim full
disjointness before those grants end, or while a legacy active booking remains
unbound. EP-GO sheets needing more than two lq pairs route to df2 through CM.

D6 remains disabled: executor configuration lacks a d6 route; API configuration
still contains seven slots, including held2,10; its old node drain implementation
reports EP's live pgtest processes. Do not force node_drained=true. Never drain,
signal, clean or modify /home/lucas/ep-lanes/pgtest. Any proposed coexistence
rule or d6 plan must go to EP before Swarm-Coord. No d6 configuration is changed
by this patch.

## Existing unbound evidence

Read-only API and root node records at21:56:54Z agreed these six active d7
leases had pinned=false and node pin=null:

| Lease | Reserved CPUs |
| --- | --- |
| 1427fb65-fa04-47db-93fc-2d0cf4ee557d | 4,12 |
| 1773017d-b27e-4a86-85f5-d24effd1c34c | 7,15 |
| 786b91d4-67e2-481b-afe4-4802ac8fda05 | 1,9 |
| 96be8b0b-caef-46de-aa1f-c95b71196a48 | 5,13 |
| bcdd9b1e-ac57-497f-b398-b89eab389305 | 0,8 |
| c480f38b-497f-494c-9edd-86cdbebb658f | 6,14 |

Evidence snapshots are time-specific, not an execution manifest. Any future
runtime rebind needs a fresh API/node identity comparison and explicit approval;
this deployment performs none. Release/expiry continue through existing node
and API receipt handling.

## Validation

Booked CM-CMRES4-D6-1-1203 (pair1,9,16G scope,nice10) passed104 tests and16
subtests: real disposable PostgreSQL16 API, executor and MCP regressions, with
fatal ruff checks and py_compile. Tests cover default false requests receiving
binding, pending legacy null and reclaimed forged pins, missing-cpuset refusal,
and existing executor/node pin propagation. The database fixture uses a NEW
private /tmp data directory/socket, never EP's live pgtest. No Rust changed.
Source, venv and fixture scratch are removed at END.
