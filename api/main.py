import asyncio
import glob
import json
import logging
import os
import re
from contextlib import asynccontextmanager
from datetime import datetime, timezone

import asyncpg

from fastapi import FastAPI, Depends, HTTPException, Query, Request
from fastapi.exception_handlers import request_validation_exception_handler
from fastapi.exceptions import RequestValidationError, ResponseValidationError
from fastapi.middleware.gzip import GZipMiddleware
from fastapi.responses import JSONResponse

from api.auth import verify_token
from api.models import (
    TaskCreate, TaskUpdate, TaskResponse, ArtifactCreate, ArtifactResponse,
    BacktestPhaseUpdate, TaskLeadUpdate, TaskModelUpdate, TaskModelResolution,
    InitiativeCreate, InitiativeUpdate,
    InitiativeProjectCreate, InitiativeProjectUpdate, InitiativeResponse,
    TaskChangesResponse,
)
from api.dispatch_daemon import dispatch_loop, warm_pool_loop
from api.board_engine import board_loop
from api.items import router as items_router
from api.staffing import router as staffing_router
from api.continuous_registration import router as continuous_registration_router
from api.org import router as org_router
from api.compute_leases import router as compute_leases_router
from api.resources import router as resources_router
from api.compute_schedule import publish_schedule
from api.task_changes import ChangeBroker, change_log_maintenance_loop
from dispatch import db, org_db, task_text
from dispatch.config import DB_DSN, REPOS

logging.basicConfig(level=logging.INFO)
logger = logging.getLogger("cm.api")


def _vm_location(task: dict) -> tuple[str | None, str | None]:
    """(project, zone) for a task's worker VM.

    Backtest tasks carry the RESOLVED values in metadata.vm (stamped by the
    dispatcher at launch); everything else returns (None, None) so deletion
    falls back to the process-global config defaults.
    """
    vm_meta = (task.get("metadata") or {}).get("vm") or {}
    return vm_meta.get("project"), vm_meta.get("zone") or task.get("worker_zone")


async def _delete_vm_bg(vm_name: str, project: str | None = None,
                        zone: str | None = None) -> None:
    """Delete a worker VM via gcloud, swallowing failures with a logged exception.

    Fire-and-forget helper used by request handlers that want VM teardown to
    happen out of band. Callers should schedule this with
    ``_spawn_vm_deletion(vm_name, ...)`` so the task handle is tracked on
    ``app.state.pending_vm_deletions`` and awaited at shutdown.

    ``project``/``zone`` of None fall back to delete_worker's config
    defaults (claude-manager-prod); backtest VMs live elsewhere and pass
    their metadata.vm location through.
    """
    try:
        from dispatch.vm import delete_worker
        kwargs = {}
        if project:
            kwargs["project"] = project
        if zone:
            kwargs["zone"] = zone
        await asyncio.to_thread(delete_worker, vm_name, **kwargs)
        logger.info(f"Deleted VM {vm_name}")
    except Exception:
        logger.exception(f"Failed to delete VM {vm_name}")


def _spawn_vm_deletion(vm_name: str, project: str | None = None,
                       zone: str | None = None) -> asyncio.Task:
    """Schedule a background VM deletion and track the handle for shutdown."""
    pending = app.state.pending_vm_deletions
    task = asyncio.create_task(_delete_vm_bg(vm_name, project, zone))
    pending.add(task)
    task.add_done_callback(pending.discard)
    return task


@asynccontextmanager
async def lifespan(app: FastAPI):
    # Startup
    app.state.pool = await db.get_pool()
    try:
        await db.init_db(app.state.pool)
    except BaseException:
        await app.state.pool.close()
        raise
    # A previous API version may have written samples without interval-level
    # activity tracking. Re-establish a fresh window after every API start.
    async with app.state.pool.acquire() as conn:
        await conn.execute('DELETE FROM compute_lease_sampling_epochs')
    app.state.pending_vm_deletions: set[asyncio.Task] = set()
    # Two independent loops so a slow warm-pool maintenance pass (serial
    # gcloud probes, gcloud instances create) doesn't drift the dispatch
    # cadence past its 10s target.
    app.state.dispatch_task = asyncio.create_task(dispatch_loop(app.state.pool))
    app.state.warm_pool_task = asyncio.create_task(warm_pool_loop(app.state.pool))
    # Incremental task feed: LISTEN-driven wake-ups for /tasks/changes long
    # polls + retention pruning of the change log.
    app.state.change_broker = ChangeBroker(DB_DSN)
    app.state.change_broker.start()
    app.state.change_prune_task = asyncio.create_task(
        change_log_maintenance_loop(app.state.pool)
    )
    # Work-item flags, orchestrator pushes, escalation, close-out.
    app.state.board_task = asyncio.create_task(board_loop(app.state.pool))
    app.state.compute_schedule_task = asyncio.create_task(publish_schedule(DB_DSN))
    logger.info("API server started")
    yield
    # Shutdown
    for task in (app.state.dispatch_task, app.state.warm_pool_task,
                 app.state.change_prune_task, app.state.board_task, app.state.compute_schedule_task):
        task.cancel()
    for task in (app.state.dispatch_task, app.state.warm_pool_task,
                 app.state.change_prune_task, app.state.board_task, app.state.compute_schedule_task):
        try:
            await task
        except asyncio.CancelledError:
            pass
    await app.state.change_broker.stop()
    if app.state.pending_vm_deletions:
        await asyncio.gather(
            *app.state.pending_vm_deletions, return_exceptions=True
        )
    await app.state.pool.close()
    logger.info("API server stopped")


app = FastAPI(title="Claude Manager", lifespan=lifespan)
# Compress large JSON bodies for clients that advertise gzip (the TUI's ureq,
# httpx, requests all do): the full task list is ~5 MB raw / ~1.6 MB gzipped.
# Level 5 keeps the (event-loop-blocking) compression of a full snapshot in
# the tens of milliseconds; the incremental feed makes snapshots rare anyway.
app.add_middleware(GZipMiddleware, minimum_size=1024, compresslevel=5)
app.include_router(items_router)
app.include_router(staffing_router)
app.include_router(continuous_registration_router)
app.include_router(org_router)
app.include_router(compute_leases_router)
app.include_router(resources_router)


@app.exception_handler(RequestValidationError)
async def _log_request_validation_error(request: Request, exc: RequestValidationError):
    """Log WHY a 422 happened, then answer exactly as FastAPI would.

    Access logs record only `422 Unprocessable Entity`, so a malformed worker
    callback looks identical to a server fault from the caller's side. That
    cost a month of misdiagnosis on the backtest artifact POST: workers were
    sending an EMPTY body (a broken body builder), the API dutifully answered
    422 {"type":"missing","loc":["body"]}, and with `curl -sf` swallowing it on
    the worker and nothing on the server, it read as "intermittent API 500s".
    Behaviour is unchanged — this only adds the log line.
    """
    body = exc.body
    if isinstance(body, (bytes, bytearray)):
        body = body.decode("utf-8", errors="replace")
    shown = body if isinstance(body, str) else repr(body)
    logger.warning(
        "422 %s %s: errors=%s body[:1000]=%s",
        request.method, request.url.path, exc.errors(), shown[:1000],
    )
    return await request_validation_exception_handler(request, exc)


@app.exception_handler(ResponseValidationError)
async def _structured_response_validation_error(
    request: Request, exc: ResponseValidationError
):
    """Never turn a bad task row into a bare/truncated HTTP 500.

    Response-model validation happens after the endpoint returns, so without an
    explicit handler Starlette emits a generic ``Internal Server Error`` body.
    Log the row-level diagnostics server-side and give clients a stable JSON
    error with a useful message.
    """
    logger.exception(
        "Response serialization failed for %s %s: %s",
        request.method, request.url.path, exc.errors(),
    )
    return JSONResponse(
        status_code=500,
        content={
            "error": "response_serialization_failed",
            "detail": "Planning API could not serialize its response; see server logs",
        },
    )


@app.exception_handler(Exception)
async def _structured_unhandled_error(request: Request, exc: Exception):
    """Last-resort JSON envelope for unexpected planning API failures."""
    logger.exception("Unhandled error for %s %s", request.method, request.url.path)
    return JSONResponse(
        status_code=500,
        content={
            "error": "internal_error",
            "detail": "Planning API request failed unexpectedly; see server logs",
        },
    )


def get_pool():
    return app.state.pool


def _slugify(text: str) -> str:
    """Convert text to a URL-friendly slug."""
    slug = re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
    return slug[:50]


async def _initiative_or_404(pool, ref: str) -> dict:
    initiative = await db.get_initiative(pool, ref)
    if not initiative:
        raise HTTPException(status_code=404, detail="Initiative not found")
    return initiative


async def _validate_task_initiative(
    pool, *, initiative_id: str | None, project: str | None,
    parent_task_id: str | None, task_id: str | None = None,
) -> str | None:
    """Validate initiative/project/parent invariants before a task write."""
    if not initiative_id:
        if parent_task_id:
            parent = await db.get_task(pool, parent_task_id)
            if parent and parent.get("initiative_id"):
                raise HTTPException(
                    status_code=400,
                    detail="a standalone task cannot be a child of an initiative task",
                )
        return None
    initiative = await db.get_initiative(pool, initiative_id)
    if not initiative:
        raise HTTPException(status_code=400, detail="initiative does not exist")
    if initiative["status"] in {"archived", "cancelled"}:
        raise HTTPException(status_code=400, detail="initiative is not accepting tasks")
    if not project:
        raise HTTPException(status_code=400, detail="initiative tasks require a project")
    if parent_task_id:
        parent = await db.get_task(pool, parent_task_id)
        if not parent:
            raise HTTPException(status_code=400, detail="parent task does not exist")
        if parent.get("initiative_id") != initiative["id"]:
            raise HTTPException(
                status_code=400,
                detail="a subtask must use the same initiative as its parent",
            )
    approved = {
        row["project"] for row in initiative.get("projects", [])
        if row.get("status") == "approved"
    }
    # The coordinator task is allowed to establish the first project side in
    # the setup transaction; ordinary tasks require an approved membership.
    if project not in approved and str(initiative["coordinator_task_id"]) != str(task_id):
        raise HTTPException(
            status_code=400,
            detail=f"project '{project}' is not an approved initiative project",
        )
    return initiative["id"]


# ---------------------------------------------------------------------------
# Tasks
# ---------------------------------------------------------------------------

# Columns where NULL is a legal value in the DB. PATCH callers are allowed
# to send explicit JSON null for these to clear the column. Everything
# else in TaskUpdate maps to a NOT NULL column; an explicit null there is
# a client bug and we reject it with 400 rather than letting Postgres
# raise a generic 500.
# ``prompt`` is deprecated (doc/org-model.md §13.2): a PATCH prompt is
# ignored or refused before it reaches the column, never written as null.
NULLABLE_TASK_FIELDS = frozenset({
    "name",
    "worker_vm", "worker_zone", "ttyd_url",
    "blocked_at", "session_id", "wip_branch",
    "project", "slug", "description", "difficulty", "depends",
    "parent_task_id",
    "initiative_id",
    "metadata",
})

BACKTEST_DEFAULT_SCRIPT = "analysis.backtests.backtest_actrader_grid"


@app.post("/tasks", response_model=TaskResponse, dependencies=[Depends(verify_token)])
async def create_task(body: TaskCreate, pool=Depends(get_pool)):
    # One brief per task (doc/org-model.md §13.2): an old client's prompt is
    # folded into the description unless the description already says it.
    # The column still records what was sent. Like the 027 backfill, not for
    # continuous rows (their contract lives on the continuous record and must
    # never become an auto-delivered brief) or backtests (a synthesized
    # prompt nothing delivers).
    prompt = body.prompt or ""
    description = body.description
    if body.kind not in task_text.UNFOLDED_KINDS:
        description = task_text.fold_prompt(body.description, prompt, body.name)
    initiative_id = body.initiative_id
    project = body.project
    if body.parent_task_id and "initiative_id" not in body.model_fields_set:
        parent = await db.get_task(pool, body.parent_task_id)
        if parent:
            initiative_id = parent.get("initiative_id")
            if project is None:
                project = parent.get("project")

    # Auto-generate slug from name if not provided
    slug = body.slug
    if not slug and body.name:
        slug = _slugify(body.name)

    is_cloud = body.is_cloud
    metadata = body.metadata
    if body.kind == "backtest":
        bt = (metadata or {}).get("backtest")
        if not isinstance(bt, dict):
            raise HTTPException(
                status_code=400, detail="backtest tasks require metadata.backtest"
            )
        if not bt.get("branch"):
            raise HTTPException(
                status_code=400, detail="metadata.backtest.branch is required"
            )
        if not bt.get("config"):
            raise HTTPException(
                status_code=400, detail="metadata.backtest.config is required"
            )
        bt.setdefault("script", BACKTEST_DEFAULT_SCRIPT)
        is_cloud = True  # backtests are cloud-dispatched by definition

    initiative_id = await _validate_task_initiative(
        pool, initiative_id=initiative_id, project=project,
        parent_task_id=body.parent_task_id,
    )

    task = await db.add_task(
        pool, body.repo_url, body.repo_branch, prompt, body.priority,
        status=body.status, project=project, slug=slug, name=body.name,
        description=description, difficulty=body.difficulty,
        depends=body.depends, source=body.source, is_cloud=is_cloud,
        kind=body.kind,
        parent_task_id=body.parent_task_id, worktree_mode=body.worktree_mode,
        initiative_id=initiative_id,
        wip_branch=body.wip_branch, metadata=metadata,
    )

    # Mint run_key server-side (needs the task id): <utcYYYYMMDD>-<label>-<task8>.
    # Done here rather than by clients so every submit path (MCP laptop,
    # daemon Rust proxy, PT-twin server) gets it from one implementation.
    if body.kind == "backtest" and not task["metadata"]["backtest"].get("run_key"):
        meta = task["metadata"]
        label = meta["backtest"].get("label") or task.get("slug") or "backtest"
        run_key = (
            f"{datetime.now(timezone.utc):%Y%m%d}-"
            f"{_slugify(label)[:24] or 'run'}-{str(task['id'])[:8]}"
        )
        meta["backtest"]["run_key"] = run_key
        task = await db.update_task(pool, str(task["id"]), metadata=meta)

    return task


@app.get("/tasks", response_model=list[TaskResponse], dependencies=[Depends(verify_token)])
async def list_tasks(
    status: str | None = Query(None),
    project: str | None = Query(None),
    initiative_id: str | None = Query(None),
    include_archived: bool = Query(False),
    pool=Depends(get_pool),
):
    return await db.list_tasks(
        pool, status=status, project=project, initiative_id=initiative_id,
        include_archived=include_archived
    )


# Bounds for the long-poll parameters. `wait` must stay under the TUI client's
# 30 s global request timeout; `limit` caps the log rows folded into one page.
CHANGES_MAX_WAIT_SECS = 25.0
CHANGES_DEFAULT_LIMIT = 500
CHANGES_MAX_LIMIT = 2000


@app.get("/tasks/changes", response_model=TaskChangesResponse,
         dependencies=[Depends(verify_token)])
async def list_task_changes(
    request: Request,
    since: int | None = Query(None, ge=0),
    epoch: str | None = Query(None),
    wait: float = Query(0.0, ge=0.0, le=CHANGES_MAX_WAIT_SECS),
    limit: int = Query(CHANGES_DEFAULT_LIMIT, ge=1, le=CHANGES_MAX_LIMIT),
    project: str | None = Query(None),
    include_archived: bool = Query(False),
    pool=Depends(get_pool),
):
    """Incremental task feed (see ``doc/task-change-feed.md``).

    Without ``since``/``epoch`` — or when the cursor is expired, unknown, or
    from another log lineage — returns ``reset=true`` with a consistent full
    snapshot in ``tasks`` and the matching ``cursor``. Otherwise returns the
    changes after ``since`` (``op`` = ``upsert`` with the current row, or
    ``remove``), collapsed to one per task, ``cursor`` to resume from, and
    ``more`` when the page was cut at ``limit``. With ``wait > 0`` and nothing
    to deliver, the request parks until a change commits or the budget
    elapses; an empty ``changes`` list with the same cursor is the idle reply.
    """
    broker: ChangeBroker = request.app.state.change_broker

    async def snapshot():
        snap = await db.task_snapshot(pool, project=project,
                                      include_archived=include_archived)
        return {"epoch": snap["epoch"], "cursor": snap["cursor"], "reset": True,
                "tasks": snap["tasks"], "changes": [], "more": False}

    if since is None or not epoch:
        return await snapshot()

    loop = asyncio.get_running_loop()
    deadline = loop.time() + wait
    while True:
        page = await db.list_task_changes(pool, since, limit, project=project,
                                          include_archived=include_archived)
        if page["expired"] or page["epoch"] != epoch:
            return await snapshot()
        if page["changes"] or page["more"]:
            return {"epoch": page["epoch"], "cursor": page["cursor"], "reset": False,
                    "tasks": None, "changes": page["changes"], "more": page["more"]}
        remaining = deadline - loop.time()
        if remaining <= 0:
            return {"epoch": page["epoch"], "cursor": since, "reset": False,
                    "tasks": None, "changes": [], "more": False}
        # Park until a seq beyond what we have already re-queried is
        # announced (not merely beyond `since`: an announcement whose row the
        # query did not return, e.g. one pruned meanwhile, must not spin).
        await broker.wait_beyond(max(since, broker.latest_seq), remaining)


@app.get("/tasks/{task_id}", response_model=TaskResponse, dependencies=[Depends(verify_token)])
async def get_task(task_id: str, pool=Depends(get_pool)):
    task = await _get_task_or_error(pool, task_id)
    # Org facts (team, lead member, members working on it) for get_task and
    # A-i. Best-effort: a failure here never hides the task.
    try:
        task["org"] = await org_db.task_org(pool, task)
    except Exception:  # noqa: BLE001
        logger.exception("task org facts failed for %s", task_id)
    return task


# ---------------------------------------------------------------------------
# Continuous tasks (read-only view)
# ---------------------------------------------------------------------------
#
# The daemon persists each continuous orchestrator's state under
# ~/.cm/continuous-tasks/<id>/state.json (co-located with this API on
# cm-manager). We read those files directly for a read-only view rather than
# opening the daemon control socket — no daemon-up dependency, and there is no
# write path here (create/update/pause/delete stay operator-only on the daemon
# socket). Any token-holder may read, so agents on either MCP copy can see it.
CONTINUOUS_TASKS_DIR = os.path.expanduser(
    os.environ.get("CM_CONTINUOUS_TASKS_DIR", "~/.cm/continuous-tasks")
)


def _cadence(schedule: dict) -> str:
    kind = (schedule or {}).get("kind", "on_demand")
    if kind == "periodic":
        secs = schedule.get("every_secs") or 0
        if secs and secs % 3600 == 0:
            return f"every {secs // 3600}h"
        if secs and secs % 60 == 0:
            return f"every {secs // 60}m"
        return f"every {secs}s" if secs else "periodic"
    return kind


def _read_continuous_states() -> list[dict]:
    states = []
    for sf in sorted(glob.glob(os.path.join(CONTINUOUS_TASKS_DIR, "*", "state.json"))):
        try:
            with open(sf) as f:
                states.append(json.load(f))
        except (OSError, ValueError):
            # Missing dir / half-written file — skip; the view is best-effort.
            continue
    return states


# The org roster reads continuous records too (api/org.py).
app.state.read_continuous_states = _read_continuous_states


def _shape_subtask(t: dict) -> dict:
    status = t.get("status")
    return {
        "task_id": t.get("id"),
        "label": t.get("name") or t.get("slug"),
        "status": status,
        # `blocked` is the orchestrators' convention for "the operator must
        # act" — a fix-ready subtask awaiting review, or an explicit human
        # decision. Everything the orchestrator drives itself stays `running`.
        "needs_human": status == "blocked",
        "branch": t.get("wip_branch"),
    }


@app.get("/continuous", dependencies=[Depends(verify_token)])
async def list_continuous(pool=Depends(get_pool)):
    """Read-only view of the daemon's continuous orchestrators + their subtasks.

    Any token-holder may read; there is no write path here.
    """
    states = await asyncio.to_thread(_read_continuous_states)
    out = []
    for st in states:
        ptid = st.get("planning_task_id")
        subs = await db.list_subtasks(pool, ptid) if ptid else []
        shaped = [_shape_subtask(s) for s in subs]
        out.append({
            "task_id": st.get("task_id"),
            "label": st.get("label"),
            "planning_task_id": ptid,
            "cadence": _cadence(st.get("schedule") or {}),
            "schedule": st.get("schedule"),
            "paused": st.get("paused", False),
            "running_now": bool(st.get("in_flight")),
            "run_count": st.get("run_count"),
            "next_fire_at": st.get("next_fire_at"),
            "last_run": st.get("last_run"),
            "orchestrator_session": st.get("current_session_uid"),
            "worktree_path": st.get("worktree_path"),
            "subtask_count": len(shaped),
            "needs_human_count": sum(1 for s in shaped if s["needs_human"]),
            "subtasks": shaped,
        })
    return {"continuous_tasks": out}


# ---------------------------------------------------------------------------
# Named queues (Continuous Tasks Phase 4 — sql/012_queue_items.sql)
# ---------------------------------------------------------------------------
#
# Generic transport for queue-fed Consumer continuous tasks
# (DESIGN_SCRAPER_MIGRATION.md §3). The API owns the table; external producers
# (e.g. the aux scraperGeneration app) POST items over HTTPS with the bearer
# token, and the daemon's scheduler claims/acks batches through these same
# endpoints using its daemon.toml api_url/api_token.

_QUEUE_NAME_RE = re.compile(r"^[A-Za-z0-9_-]{1,128}$")

# Soft payload cap — a queue item is a proposal/pointer, not a blob store.
# Serialized-JSON bytes; 64 KiB is ~10x the largest expected AttributionBatch.
_QUEUE_PAYLOAD_MAX_BYTES = 64 * 1024


def _validate_queue_name(queue: str) -> None:
    if not _QUEUE_NAME_RE.match(queue):
        raise HTTPException(
            status_code=400,
            detail="queue name must match [A-Za-z0-9_-]{1,128}",
        )


@app.post("/queues/{queue}/items", dependencies=[Depends(verify_token)])
@app.post("/queues/{queue}/enqueue", dependencies=[Depends(verify_token)])
async def enqueue_queue_item(queue: str, body: dict, pool=Depends(get_pool)):
    """Enqueue one item: {payload, dedupe_key?, source?} ->
    {enqueued, deduped, id, depth}. A dedupe_key that collides with a
    not-yet-consumed item in the same queue coalesces (deduped: true)."""
    _validate_queue_name(queue)
    if "payload" not in body:
        raise HTTPException(status_code=400, detail="missing required field: payload")
    payload = body["payload"]
    if not isinstance(payload, (dict, list)):
        raise HTTPException(status_code=400, detail="payload must be a JSON object or array")
    if len(json.dumps(payload)) > _QUEUE_PAYLOAD_MAX_BYTES:
        raise HTTPException(
            status_code=413,
            detail=f"payload exceeds {_QUEUE_PAYLOAD_MAX_BYTES} bytes; queue items "
                   "are proposals/pointers — store bulk data elsewhere",
        )
    dedupe_key = body.get("dedupe_key")
    if dedupe_key is not None and not isinstance(dedupe_key, str):
        raise HTTPException(status_code=400, detail="dedupe_key must be a string")
    source = body.get("source")
    if source is not None and not isinstance(source, str):
        raise HTTPException(status_code=400, detail="source must be a string")
    return await db.enqueue_queue_item(
        pool, queue, payload, dedupe_key=dedupe_key, source=source
    )


@app.get("/queues", dependencies=[Depends(verify_token)])
async def list_queue_stats(pool=Depends(get_pool)):
    """Stable dashboard read shape for every known queue."""
    return {"queues": await db.list_queue_stats(pool)}


@app.get("/queues/{queue}", dependencies=[Depends(verify_token)])
async def get_queue_stats(queue: str, pool=Depends(get_pool)):
    """Queue depth plus binding, wake and consume metadata."""
    _validate_queue_name(queue)
    return await db.queue_stats(pool, queue)


@app.put("/queues/{queue}/binding", dependencies=[Depends(verify_token)])
async def bind_queue(queue: str, body: dict, pool=Depends(get_pool)):
    """Bind/rebind a queue to a durable org member reference."""
    _validate_queue_name(queue)
    consumer = body.get("consumer")
    bound_by = body.get("bound_by", "operator")
    if not isinstance(consumer, str) or not consumer.strip() or len(consumer) > 256:
        raise HTTPException(status_code=400, detail="consumer must be a non-empty member id or handle")
    if not isinstance(bound_by, str) or not bound_by.strip() or len(bound_by) > 256:
        raise HTTPException(status_code=400, detail="bound_by must be a non-empty audit identity")
    return await db.bind_queue(pool, queue, consumer.strip(), bound_by.strip())


@app.post("/queues/{queue}/wake", dependencies=[Depends(verify_token)])
async def record_queue_wake(queue: str, body: dict, pool=Depends(get_pool)):
    """Record native delivery of a coalesced queue wake."""
    _validate_queue_name(queue)
    delivered = body.get("delivered")
    if not isinstance(delivered, bool):
        raise HTTPException(status_code=400, detail="delivered must be a boolean")
    error = body.get("error")
    if error is not None and (not isinstance(error, str) or len(error) > 1024):
        raise HTTPException(status_code=400, detail="error must be a string of at most 1024 characters")
    return await db.record_queue_wake(pool, queue, delivered=delivered, error=error)


@app.post("/queues/{queue}/recover", dependencies=[Depends(verify_token)])
async def recover_queue_item(queue: str, body: dict, pool=Depends(get_pool)):
    """Recover one explicitly reconciled item with a permanent retry receipt."""
    _validate_queue_name(queue)
    if set(body) != {"item_id", "claimed_by", "recovery_key"} or any(
        not isinstance(body.get(k), str) or not body[k] or len(body[k]) > 256
        for k in ("item_id", "claimed_by", "recovery_key")
    ):
        raise HTTPException(status_code=400, detail="item_id, claimed_by and recovery_key are required strings (1–256 characters)")
    try:
        return await db.recover_queue_item(pool, queue, **body)
    except db.QueueRecoveryConflict as exc:
        raise HTTPException(status_code=409, detail=str(exc))
    except (ValueError, asyncpg.DataError):
        raise HTTPException(status_code=400, detail="item_id must be a UUID")


@app.post("/queues/{queue}/claim", dependencies=[Depends(verify_token)])
async def claim_queue_batch(queue: str, body: dict, pool=Depends(get_pool)):
    """Atomically claim up to max_items oldest pending items:
    {max_items, claimed_by} -> {items: [{id, payload, dedupe_key, source,
    enqueued_at}]}. FOR UPDATE SKIP LOCKED — safe under concurrent claimers."""
    _validate_queue_name(queue)
    max_items = body.get("max_items")
    if not isinstance(max_items, int) or max_items < 1 or max_items > 1000:
        raise HTTPException(status_code=400, detail="max_items must be an int in [1, 1000]")
    claimed_by = body.get("claimed_by")
    if not isinstance(claimed_by, str) or not claimed_by:
        raise HTTPException(status_code=400, detail="claimed_by must be a non-empty string")
    consumer = body.get("consumer")
    if consumer is not None and (not isinstance(consumer, str) or not consumer):
        raise HTTPException(status_code=400, detail="consumer must be a non-empty string")
    lease_seconds = body.get("lease_seconds", 300)
    if not isinstance(lease_seconds, int) or lease_seconds < 30 or lease_seconds > 86400:
        raise HTTPException(status_code=400, detail="lease_seconds must be an int in [30, 86400]")
    try:
        items = await db.claim_queue_items(
            pool, queue, max_items, claimed_by,
            consumer=consumer, lease_seconds=lease_seconds,
        )
    except db.QueueBindingRefusal as exc:
        raise HTTPException(status_code=403, detail=str(exc))
    return {"items": items}


@app.post("/queues/{queue}/ack", dependencies=[Depends(verify_token)])
async def ack_queue_batch(queue: str, body: dict, pool=Depends(get_pool)):
    """claimed -> consumed: {ids} -> {acked}. Ids not in claimed state are
    ignored (idempotent)."""
    _validate_queue_name(queue)
    ids = body.get("ids")
    if not isinstance(ids, list) or not all(isinstance(i, str) for i in ids):
        raise HTTPException(status_code=400, detail="ids must be a list of strings")
    consumer = body.get("consumer")
    claim_token = body.get("claim_token")
    if consumer is not None and (not isinstance(consumer, str) or not consumer):
        raise HTTPException(status_code=400, detail="consumer must be a non-empty string")
    if claim_token is not None and (not isinstance(claim_token, str) or not claim_token):
        raise HTTPException(status_code=400, detail="claim_token must be a non-empty string")
    try:
        acked = await db.ack_queue_items(pool, queue, ids, consumer=consumer, claim_token=claim_token)
    except db.QueueBindingRefusal as exc:
        raise HTTPException(status_code=403, detail=str(exc))
    except asyncpg.DataError:
        # Malformed UUIDs land here from the ::uuid[] cast — a client bug.
        raise HTTPException(status_code=400, detail="ids must be UUIDs")
    return {"acked": acked}


@app.post("/queues/{queue}/requeue", dependencies=[Depends(verify_token)])
async def requeue_queue_batch(queue: str, body: dict | None = None, pool=Depends(get_pool)):
    """claimed -> pending (recovery after a crashed fire) -> {requeued}.

    The selection is ALWAYS explicit — exactly one of:
      {"ids": [...]}   requeue those items (an empty list requeues nothing);
      {"all": true}    requeue every claimed item in the queue.

    An empty/omitted body is a 400, not "requeue everything". A blanket
    requeue during an in-flight Consumer fire re-pends the batch that fire
    just claimed, so a bare `POST .../requeue` — easy to reach for when
    unsticking a queue by hand — used to hand the same items to a second
    orchestrator. The daemon only ever sends {ids} (the batch IT claimed);
    nothing in the daemon uses the `all` branch.
    """
    _validate_queue_name(queue)
    body = body or {}
    ids = body.get("ids")
    requeue_all = body.get("all", False)
    if ids is not None and (
        not isinstance(ids, list) or not all(isinstance(i, str) for i in ids)
    ):
        raise HTTPException(status_code=400, detail="ids must be a list of strings")
    if not isinstance(requeue_all, bool):
        raise HTTPException(status_code=400, detail="all must be a boolean")
    if ids is not None and requeue_all:
        raise HTTPException(
            status_code=400, detail='pass either {"ids": [...]} or {"all": true}, not both'
        )
    if ids is None and not requeue_all:
        raise HTTPException(
            status_code=400,
            detail='requeue needs an explicit selection: {"ids": [...]} for specific '
                   'items, or {"all": true} to requeue EVERY claimed item in the queue '
                   '(which re-pends any batch an in-flight fire just claimed)',
        )
    try:
        consumer = body.get("consumer")
        if consumer is not None and (not isinstance(consumer, str) or not consumer):
            raise HTTPException(status_code=400, detail="consumer must be a non-empty string")
        requeued = await db.requeue_queue_items(pool, queue, ids, consumer=consumer)
    except db.QueueBindingRefusal as exc:
        raise HTTPException(status_code=403, detail=str(exc))
    except asyncpg.DataError:
        raise HTTPException(status_code=400, detail="ids must be UUIDs")
    return {"requeued": requeued}


# ---------------------------------------------------------------------------
# Task artifacts (cloud auto-backtest results — sql/013_task_artifacts.sql)
# ---------------------------------------------------------------------------

# Same philosophy as the queue-payload cap: an artifact row is a compact
# summary + a GCS pointer, not a blob store. Bulk results live in GCS.
_ARTIFACT_SUMMARY_MAX_BYTES = 64 * 1024


async def _get_task_or_error(pool, task_id: str) -> dict:
    try:
        task = await db.get_task(pool, task_id)
    except (db.InvalidTaskId, asyncpg.DataError) as exc:
        # InvalidTaskId is the expected path. Keep DataError as a defensive
        # backstop for deployments with an older DB helper or a driver-specific
        # UUID bind failure.
        detail = str(exc) or "task_id must be a full UUID; short prefixes are not accepted"
        raise HTTPException(status_code=400, detail=detail) from exc
    if not task:
        raise HTTPException(status_code=404, detail="Task not found")
    return task


@app.post("/tasks/{task_id}/artifacts", response_model=ArtifactResponse,
          dependencies=[Depends(verify_token)])
async def create_task_artifact(task_id: str, body: ArtifactCreate,
                               pool=Depends(get_pool)):
    """Attach a structured result artifact to a task (worker callback).

    Backtest workers POST here after publishing bulk output to GCS; the
    summary shape convention is {total_pnl, realized_pnl, fill_count,
    taker_pct, partial, grid_rows[], baseline_delta?, gcs_pointer}.
    """
    task = await _get_task_or_error(pool, task_id)
    task_id = str(task["id"])
    if len(json.dumps(body.summary)) > _ARTIFACT_SUMMARY_MAX_BYTES:
        raise HTTPException(
            status_code=413,
            detail=f"summary exceeds {_ARTIFACT_SUMMARY_MAX_BYTES} bytes; "
                   "artifacts are summaries — bulk results go to GCS",
        )
    return await db.add_task_artifact(
        pool, task_id, kind=body.kind, summary=body.summary,
        gcs_prefix=body.gcs_prefix, partial=body.partial,
    )


@app.get("/tasks/{task_id}/artifacts", response_model=list[ArtifactResponse],
         dependencies=[Depends(verify_token)])
async def list_task_artifacts(task_id: str, pool=Depends(get_pool)):
    """All artifacts for a task, newest first."""
    task = await _get_task_or_error(pool, task_id)
    task_id = str(task["id"])
    return await db.list_task_artifacts(pool, task_id)


@app.post("/tasks/{task_id}/backtest-phase", response_model=TaskResponse,
          dependencies=[Depends(verify_token)])
async def update_backtest_phase(task_id: str, body: BacktestPhaseUpdate,
                                pool=Depends(get_pool)):
    """Live pipeline-phase heartbeat from a backtest worker (SETUP/REPLAY/FINALIZE).

    Merges the phase fields into ``metadata.backtest`` server-side (a shallow ``||`` merge,
    so run_key / launched_at / etc. are preserved) and stamps ``phase_updated_at`` = now — a
    single, race-free write, unlike the whole-object-replace ``PATCH /tasks/{id}``. The portal's
    backtest_sync mirrors ``metadata.backtest.phase*`` onto the run row so the panel can show
    ``Setup - download 40%`` during the pre-replay download instead of a blank Progress/ETA.
    """
    task = await _get_task_or_error(pool, task_id)
    task_id = str(task["id"])
    fields: dict = {
        "phase": body.phase,
        "phase_step": body.phase_step,
        "phase_progress": body.phase_progress,
        "phase_detail": body.phase_detail,
        "phase_started_at": body.phase_started_at.isoformat() if body.phase_started_at else None,
        "phase_emitted_at": body.emitted_at.isoformat() if body.emitted_at else None,
        # Server-authoritative freshness stamp — what the portal's "stalled?" hint measures against.
        "phase_updated_at": datetime.now(timezone.utc).isoformat(),
    }
    updated = await db.merge_task_metadata_backtest(pool, task_id, fields)
    if not updated:
        raise HTTPException(status_code=404, detail="Task not found")
    return updated


@app.post("/tasks/{task_id}/lead", response_model=TaskResponse,
          dependencies=[Depends(verify_token)])
async def set_task_lead(task_id: str, body: TaskLeadUpdate, pool=Depends(get_pool)):
    """Pin the task's lead session (``metadata.lead_session_uid``), or clear it with null.

    One server-side statement that touches only that key, so the TUI's Lead
    field and the ``org(action="set_lead")`` tool never clobber
    ``metadata.filer`` or anything else (``PATCH /tasks/{id}`` replaces the
    whole bag). Whether the uid is live and bound to the task is the readers'
    concern: the shared lead rule ignores a pin that isn't. ``"owner"`` pins
    Owner as the task's lead (``cm_daemon::org::task_lead``).
    """
    task = await _get_task_or_error(pool, task_id)
    uid = (body.session_uid or "").strip() or None
    # "owner" (any case) means Owner leads the task; stored in one spelling.
    if uid is not None and uid.lower() == "owner":
        uid = "owner"
    updated = await db.set_task_lead(pool, str(task["id"]), uid)
    if not updated:
        raise HTTPException(status_code=404, detail="Task not found")
    return updated


LEAD_PIN_KEY = "lead_session_uid"


def _keep_lead_pin(task: dict, new_metadata: dict | None) -> dict | None:
    """A metadata PATCH replaces the whole bag, but never the lead pin:
    ``metadata.lead_session_uid`` changes only through ``POST /tasks/{id}/lead``
    (the A-e Lead field, ``org(action="set_lead")``), which enforces who may
    set or clear an Owner pin. The stored pin is carried into the new bag; a
    bag naming a different pin is refused. Re-sending the same pin is fine.
    """
    old = task.get("metadata") or {}
    if isinstance(old, str):
        try:
            old = json.loads(old) or {}
        except ValueError:
            old = {}
    pin = old.get(LEAD_PIN_KEY) if isinstance(old, dict) else None
    if new_metadata is not None and LEAD_PIN_KEY in new_metadata and new_metadata[LEAD_PIN_KEY] != pin:
        raise HTTPException(
            status_code=400,
            detail=(
                "metadata.lead_session_uid can't be set through PATCH; use "
                "POST /tasks/{id}/lead (org(action=\"set_lead\") for agents, A-e Lead for Owner)"
            ),
        )
    if pin is None:
        return new_metadata
    merged = dict(new_metadata or {})
    merged[LEAD_PIN_KEY] = pin
    return merged


@app.post("/tasks/{task_id}/model", response_model=TaskResponse,
          dependencies=[Depends(verify_token)])
async def set_task_model(task_id: str, body: TaskModelUpdate, pool=Depends(get_pool)):
    """Set a task's default model and/or effort for one engine; null (or
    an empty string) clears one.

    Touches only ``metadata.models.<engine>`` / ``metadata.efforts.<engine>``
    for the fields sent (``PATCH`` replaces the whole bag). Subtasks inherit
    them: see ``GET /tasks/{id}/model``.
    """
    task = await _get_task_or_error(pool, task_id)
    sent = body.model_fields_set & {"model", "effort"}
    if not sent:
        raise HTTPException(status_code=422, detail="send model and/or effort")
    updated = None
    for field, key in (("model", "models"), ("effort", "efforts")):
        if field in sent:
            updated = await db.set_task_default(pool, str(task["id"]), key, body.engine,
                                                getattr(body, field))
            if not updated:
                raise HTTPException(status_code=404, detail="Task not found")
    return updated


@app.get("/tasks/{task_id}/model", response_model=TaskModelResolution,
         dependencies=[Depends(verify_token)])
async def resolve_task_model(task_id: str, engine: str = Query(..., pattern=r"^(claude|codex)$"),
                             pool=Depends(get_pool)):
    """The default model and effort for ``engine`` on this task: its own
    ``metadata.models.<engine>`` / ``metadata.efforts.<engine>``, else the
    nearest ancestor's, each resolved on its own. A value is null when none
    sets one; callers then use their config default.
    """
    task = await _get_task_or_error(pool, task_id)
    model = await db.resolve_task_default(pool, str(task["id"]), "models", engine)
    effort = await db.resolve_task_default(pool, str(task["id"]), "efforts", engine)
    if model is None or effort is None:
        raise HTTPException(status_code=404, detail="Task not found")
    return {
        "engine": engine,
        "model": model["value"],
        "source_task_id": model["source_task_id"],
        "effort": effort["value"],
        "effort_source_task_id": effort["source_task_id"],
    }


def _drop_redundant_prompt(task: dict, fields: dict) -> None:
    """A PATCH prompt is ignored when it adds nothing to the description that
    will be stored; a real one is refused, since a person typed it
    (doc/org-model.md §13.2)."""
    prompt = fields.pop("prompt")
    description = fields["description"] if "description" in fields else task.get("description")
    name = fields["name"] if "name" in fields else task.get("name")
    if not task_text.prompt_is_redundant(prompt, description, name):
        raise HTTPException(status_code=409, detail={
            "code": "prompt_deprecated",
            "message": "put instructions in the description: tasks no longer "
                       "have a separate prompt",
        })


@app.patch("/tasks/{task_id}", response_model=TaskResponse, dependencies=[Depends(verify_token)])
async def update_task(task_id: str, body: TaskUpdate, pool=Depends(get_pool)):
    task = await _get_task_or_error(pool, task_id)
    task_id = str(task["id"])
    # Validate before any placement mirror or other side effect. Only JSON
    # null detaches a parent, a quoted sentinel is an invalid UUID.
    if body.parent_task_id is not None:
        try:
            db.normalize_task_id(body.parent_task_id)
        except db.InvalidTaskId as exc:
            raise HTTPException(status_code=400, detail=f"invalid parent_task_id: {exc}") from exc

    # Use model_fields_set so explicit JSON nulls (clear-the-field intent)
    # are kept and omitted fields are dropped. exclude_none=True collapsed
    # both into "missing", which made nullable columns un-clearable once set.
    dumped = body.model_dump(exclude_unset=True)
    fields = {k: dumped[k] for k in body.model_fields_set if k in dumped}
    if "prompt" in fields:
        _drop_redundant_prompt(task, fields)

    bad = sorted(
        k for k, v in fields.items()
        if v is None and k not in NULLABLE_TASK_FIELDS
    )
    if bad:
        raise HTTPException(
            status_code=400,
            detail=(
                f"cannot set non-nullable field(s) to null: {', '.join(bad)}"
            ),
        )

    # Not columns: who wrote it, and a blocked write's trigger.
    actor = fields.pop("actor", None) or {"pid": "system:legacy-task-write",
                                          "name": "legacy task write"}
    if not actor.get("pid"):
        raise HTTPException(status_code=400, detail="actor.pid is required")
    reason = fields.pop("reason", None)
    blocked_by = fields.pop("blocked_by", None)
    if not fields:
        return task

    # A placed task's status and description go through its item (§7.1).
    if task.get("placement"):
        from dispatch import placement
        from dispatch.items_rules import ItemsError
        try:
            if "status" in fields:
                await placement.translate_task_status(
                    pool, task, fields["status"], actor, reason=reason,
                    blocked_by=blocked_by)
                # While the mirror's gate is closed (or CM_ORG_MIRROR=0) the
                # task row takes the write as it always did; open, the item
                # transition just mirrored it.
                # `archived` archives the link too, so nothing mirrors it.
                if fields["status"] != "archived" and await placement.mirror_is_open(pool, task_id):
                    fields.pop("status")
            if "description" in fields and fields["description"] != task.get("description"):
                await placement.task_description_changed(pool, task, fields.pop("description"),
                                                         actor)
        except ItemsError as exc:
            raise HTTPException(status_code=exc.status, detail=exc.detail()) from exc
        if not fields:
            return await _get_task_or_error(pool, task_id)
    elif "description" in fields and fields["description"] != task.get("description"):
        fields["description_rev"] = (task.get("description_rev") or 0) + 1

    if "metadata" in fields:
        fields["metadata"] = _keep_lead_pin(task, fields["metadata"])
        if task.get("placement") and isinstance(fields["metadata"], dict):
            # The mirror's marks stay while the task is placed.
            for key in ("terminal_via", "dropped"):
                if key in (task.get("metadata") or {}):
                    fields["metadata"].setdefault(key, task["metadata"][key])

    # Reparenting inherits the new parent's initiative (and project, if the
    # task has none), mirroring create_task. Without this, moving a standalone
    # task under an initiative task — the planning editor's `parent:` line —
    # was rejected as "a standalone task cannot be a child of an initiative
    # task", while agents' create_subtask (which goes through create) worked.
    if fields.get("parent_task_id") and "initiative_id" not in fields:
        parent = await db.get_task(pool, fields["parent_task_id"])
        if parent:
            fields["initiative_id"] = parent.get("initiative_id")
            if fields.get("project", task.get("project")) is None and parent.get("project"):
                fields["project"] = parent["project"]

    resolved_initiative_id = await _validate_task_initiative(
        pool,
        initiative_id=fields.get("initiative_id", task.get("initiative_id")),
        project=fields.get("project", task.get("project")),
        parent_task_id=fields.get("parent_task_id", task.get("parent_task_id")),
        task_id=task_id,
    )
    if "initiative_id" in fields:
        fields["initiative_id"] = resolved_initiative_id

    # Side effect: when marking done, handle the worker VM
    if fields.get("status") == "done" and task["worker_vm"]:
        # Check if this is a warm VM — if so, release it back to ready instead of deleting
        warm_vms = await db.list_warm_vms(pool)
        warm_vm = next((v for v in warm_vms if v["vm_name"] == task["worker_vm"]), None)
        if warm_vm:
            await db.update_warm_vm(pool, warm_vm["id"],
                                    status="ready", current_task_id=None)
            logger.info(f"Released warm VM {task['worker_vm']} back to ready")
        else:
            _spawn_vm_deletion(task["worker_vm"], *_vm_location(task))

    # Auto-set blocked_at when transitioning to blocked
    if fields.get("status") == "blocked" and "blocked_at" not in fields:
        fields["blocked_at"] = datetime.now(timezone.utc)

    updated = await db.update_task(pool, task_id, **fields)
    if not updated:
        raise HTTPException(status_code=404, detail="Task not found")
    return updated


@app.delete("/tasks/{task_id}", dependencies=[Depends(verify_token)])
async def delete_task(task_id: str, pool=Depends(get_pool)):
    task = await _get_task_or_error(pool, task_id)
    task_id = str(task["id"])

    if task["worker_vm"]:
        _spawn_vm_deletion(task["worker_vm"], *_vm_location(task))
        # VM tasks: mark done so dispatch daemon can clean up
        await db.update_task(pool, task_id, status="done")
    else:
        # No VM: permanently delete the row
        await db.delete_task(pool, task_id)
    return {"ok": True}


# ---------------------------------------------------------------------------
# Projects
# ---------------------------------------------------------------------------

@app.get("/projects", dependencies=[Depends(verify_token)])
async def list_projects(pool=Depends(get_pool)):
    """Return distinct project names and their repo URLs."""
    rows = await db.list_projects(pool)
    # A project may have multiple repo_urls in the tasks table (a task can be
    # proposed from a different repo's context, e.g. an agent running in the
    # claude-manager repo proposing a predictionTrading task — that row carries
    # the WRONG repo_url). So the tasks-table value is only a fallback.
    # list_projects already picks each project's most common repo.
    seen = {r["project"]: {"repo_url": r["repo_url"],
                           "repo_branch": r["repo_branch"] or "main"}
            for r in rows}
    # Authoritative override: ~/.cm/projects/<name>/repo_url is the canonical
    # clone URL for a project (REPOS, discovered at daemon start). This is what
    # submit_backtest and propose_task resolve against, so it must be right
    # regardless of what stray tasks carry.
    for name, url in REPOS.items():
        prior = seen.get(name)
        branch = prior["repo_branch"] if prior and prior["repo_url"] == url else "main"
        seen[name] = {"repo_url": url, "repo_branch": branch}
    return [{"name": name, **repo} for name, repo in seen.items()]


# ---------------------------------------------------------------------------
# Initiatives
# ---------------------------------------------------------------------------

@app.post("/initiatives", response_model=InitiativeResponse,
          dependencies=[Depends(verify_token)])
async def create_initiative(body: InitiativeCreate, pool=Depends(get_pool)):
    slug = _slugify(body.slug or body.name)
    if not slug:
        raise HTTPException(status_code=400, detail="initiative slug is empty")
    try:
        return await db.create_initiative(
            pool, slug=slug, name=body.name, description=body.description,
            color=body.color, coordinator_task_id=body.coordinator_task_id,
            coordinator_project=body.coordinator_project, docs_path=body.docs_path,
            shared_channel=body.shared_channel, metadata=body.metadata,
            kind=body.kind,
        )
    except db.InvalidTaskId as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except asyncpg.UniqueViolationError as exc:
        raise HTTPException(status_code=409, detail="initiative slug already exists") from exc


@app.get("/initiatives", response_model=list[InitiativeResponse],
         dependencies=[Depends(verify_token)])
async def list_initiatives(
    status: str | None = Query(None),
    project: str | None = Query(None),
    kind: str | None = Query(None),
    include_archived: bool = Query(False),
    pool=Depends(get_pool),
):
    return await db.list_initiatives(
        pool, status=status, project=project, kind=kind,
        include_archived=include_archived,
    )


@app.get("/initiatives/{initiative_ref}", response_model=InitiativeResponse,
         dependencies=[Depends(verify_token)])
async def get_initiative(initiative_ref: str, pool=Depends(get_pool)):
    return await _initiative_or_404(pool, initiative_ref)


@app.patch("/initiatives/{initiative_ref}", response_model=InitiativeResponse,
           dependencies=[Depends(verify_token)])
async def update_initiative(
    initiative_ref: str, body: InitiativeUpdate, pool=Depends(get_pool),
):
    if body.status == "active":
        initiative = await _initiative_or_404(pool, initiative_ref)
        if not any(p.get("status") == "approved" for p in initiative["projects"]):
            raise HTTPException(
                status_code=400,
                detail="an initiative needs at least one approved project before activation",
            )
    fields = body.model_dump(exclude_unset=True)
    reason = fields.pop("reason", None)
    try:
        updated = await db.update_initiative(
            pool, initiative_ref, actor="owner", reason=reason, **fields,
        )
    except (ValueError, db.InvalidTaskId) as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    if not updated:
        raise HTTPException(status_code=404, detail="Initiative not found")
    return updated


async def _transition_initiative(initiative: dict, status: str, reason: str, pool) -> dict:
    # An illegal transition (including completing a permanent division) is a
    # client error, not a 500.
    try:
        return await db.update_initiative(
            pool, initiative["id"], status=status, actor="owner", reason=reason,
        )
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.post("/initiatives/{initiative_ref}/approve", response_model=InitiativeResponse,
          dependencies=[Depends(verify_token)])
async def approve_initiative(initiative_ref: str, pool=Depends(get_pool)):
    initiative = await _initiative_or_404(pool, initiative_ref)
    approved = [p for p in initiative["projects"] if p.get("status") == "approved"]
    if not approved:
        raise HTTPException(
            status_code=400,
            detail="approve at least one initiative project before activation",
        )
    return await _transition_initiative(initiative, "active", "Owner approved initiative", pool)


@app.post("/initiatives/{initiative_ref}/pause", response_model=InitiativeResponse,
          dependencies=[Depends(verify_token)])
async def pause_initiative(initiative_ref: str, pool=Depends(get_pool)):
    initiative = await _initiative_or_404(pool, initiative_ref)
    return await _transition_initiative(initiative, "paused", "Owner paused initiative", pool)


@app.post("/initiatives/{initiative_ref}/complete", response_model=InitiativeResponse,
          dependencies=[Depends(verify_token)])
async def complete_initiative(initiative_ref: str, pool=Depends(get_pool)):
    initiative = await _initiative_or_404(pool, initiative_ref)
    return await _transition_initiative(initiative, "completed", "Owner completed initiative", pool)


@app.post("/initiatives/{initiative_ref}/projects",
          dependencies=[Depends(verify_token)])
async def propose_initiative_project(
    initiative_ref: str, body: InitiativeProjectCreate, pool=Depends(get_pool),
):
    try:
        return await db.add_initiative_project(
            pool, initiative_ref, body.project, role=body.role,
            project_channel=body.project_channel, actor="owner",
        )
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.patch("/initiatives/{initiative_ref}/projects/{project}",
           dependencies=[Depends(verify_token)])
async def update_initiative_project(
    initiative_ref: str, project: str, body: InitiativeProjectUpdate,
    pool=Depends(get_pool),
):
    fields = body.model_dump(exclude_unset=True)
    reason = fields.pop("reason", None)
    try:
        updated = await db.update_initiative_project(
            pool, initiative_ref, project, actor="owner", reason=reason, **fields,
        )
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    if not updated:
        raise HTTPException(status_code=404, detail="Initiative project not found")
    return updated


@app.get("/initiatives/{initiative_ref}/tasks",
         response_model=list[TaskResponse], dependencies=[Depends(verify_token)])
async def list_initiative_tasks(
    initiative_ref: str, project: str | None = Query(None),
    status: str | None = Query(None), include_archived: bool = Query(False),
    pool=Depends(get_pool),
):
    initiative = await _initiative_or_404(pool, initiative_ref)
    return await db.list_tasks(
        pool, status=status, project=project, initiative_id=initiative["id"],
        include_archived=include_archived,
    )


# ---------------------------------------------------------------------------
# Workers
# ---------------------------------------------------------------------------

@app.get("/workers", dependencies=[Depends(verify_token)])
async def list_workers(pool=Depends(get_pool)):
    tasks = await db.list_tasks(pool)
    return [
        {
            "task_id": str(t["id"]),
            "worker_vm": t["worker_vm"],
            "status": t["status"],
            "ttyd_url": t["ttyd_url"],
            "prompt": task_text.compose_brief(t["description"], t["prompt"], t["name"])[:80],
        }
        for t in tasks
        if t["status"] in ("running", "blocked") and t["worker_vm"]
    ]


# ---------------------------------------------------------------------------
# Warm Pools
# ---------------------------------------------------------------------------

@app.get("/warm-pools", dependencies=[Depends(verify_token)])
async def list_warm_pools(pool=Depends(get_pool)):
    pools = await db.list_warm_pools(pool)
    for wp in pools:
        wp["vms"] = await db.list_warm_vms(pool, pool_id=wp["id"])
    return pools


@app.post("/warm-pools", dependencies=[Depends(verify_token)])
async def create_warm_pool(body: dict, pool=Depends(get_pool)):
    wp = await db.add_warm_pool(
        pool,
        repo_url=body["repo_url"],
        repo_branch=body.get("repo_branch", "main"),
        pool_size=body.get("pool_size", 1),
        vm_machine_type=body.get("vm_machine_type", "e2-medium"),
    )
    return wp


@app.delete("/warm-pools/{pool_id}", dependencies=[Depends(verify_token)])
async def delete_warm_pool(pool_id: str, pool=Depends(get_pool)):
    # Delete all warm VMs first
    vms = await db.list_warm_vms(pool, pool_id=pool_id)
    for vm in vms:
        if vm["status"] != "dead":
            _spawn_vm_deletion(vm["vm_name"])
        await db.delete_warm_vm(pool, vm["id"])
    await db.delete_warm_pool(pool, pool_id)
    return {"ok": True}


# ---------------------------------------------------------------------------
# Config
# ---------------------------------------------------------------------------

@app.get("/config", dependencies=[Depends(verify_token)])
async def get_config():
    from dispatch.config import MAX_WORKERS, MAX_BACKTEST_WORKERS
    return {
        "max_workers": MAX_WORKERS,
        "max_backtest_workers": MAX_BACKTEST_WORKERS,
    }


# ---------------------------------------------------------------------------
# Health
# ---------------------------------------------------------------------------

@app.get("/health")
async def health():
    return {"status": "ok"}
