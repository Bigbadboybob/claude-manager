"""Org model S2 endpoints (doc/org-model.md §4, §6, §10, §14).

Agents reach these only through their host daemon, which stamps the `actor`
(Owner is the operator caller, pid `owner`); the API trusts it under the
shared bearer token, as the items API does. Roster approval, adoption and
team writes are Owner-only in S2; a member's manager chain may also move it.
"""

from typing import Annotated, Literal

from fastapi import APIRouter, Depends, HTTPException, Path, Query, Request
from fastapi.responses import Response
from pydantic import BaseModel, ConfigDict, Field
from pydantic_core import to_json

from api.auth import verify_token
from api.items_models import Actor, AttributedActor
from dispatch import member_handover, member_workspaces, occupancy, org_db
from dispatch.items_rules import ItemsError

router = APIRouter(prefix="/org", dependencies=[Depends(verify_token)])

Ref = Annotated[str, Path(min_length=1, max_length=200)]
Short = Annotated[str, Field(max_length=200)]
RequestId = Annotated[str, Field(min_length=1, max_length=200)]
SuccessorPids = Annotated[list[Annotated[str, Field(min_length=1, max_length=300)]], Query(max_length=2000)]


class _Strict(BaseModel):
    model_config = ConfigDict(extra="forbid")


class Workspace(_Strict):
    daemon_id: Short
    workspace_id: Short
    path: Annotated[str, Field(max_length=1000)] | None = None


class RosterRow(_Strict):
    proposal_id: Short
    approve: bool = True
    handle: Short | None = None
    kind: Short | None = None
    title: Short | None = None
    team_id: Short | None = None
    manager: Short | None = None
    home_workspace: Workspace | None = None
    reason: Annotated[str, Field(max_length=500)] | None = None


class RosterApplyBody(_Strict):
    actor: Actor
    rows: list[RosterRow] = Field(min_length=1, max_length=org_db.MAX_ROWS)
    request_id: RequestId | None = None


class AdoptBody(_Strict):
    actor: Actor
    pid: Annotated[str, Field(min_length=1, max_length=300)]
    handle: Short
    title: Short | None = None
    kind: str = Field(default="agent", pattern=r"^(agent|continuous)$")
    team_id: Short | None = None
    manager: Short | None = None
    home_workspace: Workspace | None = None
    request_id: RequestId | None = None


class CloseAssistantBody(_Strict):
    actor: Actor
    pid: Annotated[str, Field(min_length=1, max_length=300)]
    member_id: Short
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    # "kill_session": an agent already killed it under kill_session's own
    # scope; record it and hand its holds back without the close check.
    ended_by: str | None = Field(default=None, pattern=r"^kill_session$")
    request_id: RequestId | None = None


class HandoverBody(_Strict):
    actor: Actor
    decision: Literal['get', 'accept', 'release'] = 'get'
    entry_id: int | None = Field(default=None, ge=1)
    reason: Annotated[str, Field(max_length=500)] | None = None
    request_id: RequestId | None = None


class PromoteBody(_Strict):
    actor: Actor
    pid: Annotated[str, Field(min_length=1, max_length=300)]
    handle: Short
    title: Short | None = None
    team: Short | None = None
    manager: Short | None = None
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    # The owning daemon's verdict on the checkout (e.g. "shared_checkout"):
    # when set, the new member gets no home.
    home_refused: Short | None = None
    with_subtree: bool = True
    expected_sessions: list[str] | None = None
    request_id: RequestId | None = None


class ReassignBody(_Strict):
    expected_sessions: list[str] | None = None
    actor: Actor
    pid: Annotated[str, Field(min_length=1, max_length=300)]
    member: Short
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId | None = None


class RepairAutoPlacedBody(_Strict):
    actor: Actor
    member: Short
    destination: Short
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId


class WorkspaceMarkBody(_Strict):
    actor: Actor
    member: Short
    daemon_id: Annotated[str, Field(min_length=1, max_length=200)]
    workspace_id: Annotated[str, Field(min_length=1, max_length=200)]
    path: Annotated[str, Field(max_length=1000)] | None = None
    kind: str = Field(pattern=r"^(home|stream)$")
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId


class WorkspaceReserveBody(_Strict):
    actor: AttributedActor
    board: Annotated[str, Field(min_length=1, max_length=200)]
    n: int = Field(ge=1, le=2**31 - 1)
    daemon_id: Annotated[str, Field(min_length=1, max_length=200)]
    request_id: RequestId


class WorkspaceSettleBody(_Strict):
    actor: AttributedActor
    daemon_id: Annotated[str, Field(min_length=1, max_length=200)]
    state: str = Field(pattern=r"^(creating|ready|failed|validate)$")
    path: Annotated[str, Field(min_length=1, max_length=1000)]
    base_sha: Annotated[str, Field(pattern=r"^[0-9a-f]{40,64}$")] | None = None
    error: Annotated[str, Field(max_length=2000)] | None = None


class WorkspaceReconcileBody(_Strict):
    daemon_id: Annotated[str, Field(min_length=1, max_length=200)]
    active_workspace_ids: list[Short] = Field(default_factory=list, max_length=10000)
    live_workspace_ids: list[Short] = Field(default_factory=list, max_length=10000)
    local_creating_workspace_ids: list[Short] = Field(default_factory=list, max_length=10000)
    older_than_seconds: int = Field(default=600, ge=60, le=86400)


class MoveBody(_Strict):
    actor: Actor
    manager: Short | None = None
    primary_team_id: Short | None = None
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    expected_revision: int | None = None
    request_id: RequestId | None = None


class RetireBody(_Strict):
    actor: Actor
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId | None = None


class AuthorityBody(_Strict):
    actor: Actor
    # Also the member's own main session (its assistant or worker is the
    # target, not the member's main itself).
    self_ok: bool = False
    # The session to control (a pid): it must be one of the member's.
    session: str | None = None


class ParticipantAuthorityBody(_Strict):
    actor: AttributedActor
    pid: Annotated[str, Field(min_length=1, max_length=300)]


@router.post("/participant-authority")
async def participant_authority(body: ParticipantAuthorityBody, request: Request):
    return await _call(org_db.participant_authority(_pool(request), body.actor.model_dump(), body.pid))


class AuthorityTarget(_Strict):
    member: Short
    # When supplied, the API also verifies that this pid belongs to the
    # referenced member.  Read callers use this for one target; list reads
    # may omit it and submit one target per distinct member.
    session: Short | None = None


class AuthorityBatchBody(_Strict):
    actor: Actor
    targets: list[AuthorityTarget] = Field(min_length=1, max_length=2000)
    # A member may read its own main's assistants/workers as well as reports.
    self_ok: bool = True


class RebindMainBody(_Strict):
    actor: Actor
    pid: Annotated[str, Field(min_length=1, max_length=300)]
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId | None = None
    expected_generation: int | None = Field(default=None, ge=0)


class OccupancyClaimBody(_Strict):
    actor: AttributedActor
    member: Short | None = None
    daemon_id: Short
    session_uid: Short
    workspace_id: Short | None = None
    expected_generation: int | None = Field(default=None, ge=0, le=2**31 - 1)
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId
    replace: bool = False
    continuous_id: Short | None = None


class OccupancySession(_Strict):
    session_uid: Annotated[str, Field(min_length=1, max_length=200)]
    engine: Short
    workspace_id: Short | None = None
    member_id: Short | None = None
    acting_as: Short | None = None
    reviving: bool = False


class OccupancyObserveBody(_Strict):
    daemon_id: Annotated[str, Field(min_length=1, max_length=200)]
    sessions: list[OccupancySession] = Field(max_length=10000)


class OccupancyReleaseBody(_Strict):
    actor: AttributedActor
    daemon_id: Short
    session_uid: Short
    occupancy_id: int | None = Field(default=None, ge=1)
    occupancy_generation: int | None = Field(default=None, ge=0, le=2**31 - 1)
    reason: Annotated[str, Field(min_length=1, max_length=500)]
    request_id: RequestId


class ReinstateBody(_Strict):
    actor: Actor
    reason: Annotated[str, Field(min_length=1, max_length=500)] | None = None
    request_id: RequestId | None = None


class HireBody(_Strict):
    actor: Actor
    handle: Short
    kind: str = Field(default="agent", pattern=r"^agent$")
    # Limits are checked in org_db (TITLE_MAX / MANDATE_MAX) with a named code.
    title: Annotated[str, Field(max_length=1000)] | None = None
    mandate: Annotated[str, Field(max_length=4000)] | None = None
    # A member reference: id, handle, `main/<handle>` or `owner`.
    manager: Short | None = None
    team: Short | None = None
    reason: Annotated[str, Field(max_length=500)] | None = None
    request_id: RequestId | None = None


class ProfileBody(_Strict):
    actor: AttributedActor
    title: Annotated[str, Field(max_length=1000)] | None = None
    mandate: Annotated[str, Field(max_length=4000)] | None = None
    focus_pinned: Annotated[str, Field(max_length=120)] | None = None
    focus_note: Annotated[str, Field(max_length=120)] | None = None
    ask_me_about: Annotated[list[str], Field(max_length=8)] | None = None
    reason: Annotated[str, Field(max_length=500)] | None = None
    expected_revision: int | None = None
    request_id: RequestId | None = None


class CommitEvidence(_Strict):
    sha: Annotated[str, Field(pattern=r"^[0-9a-f]{40,64}$")]
    title: Annotated[str, Field(max_length=400)]
    authored_at: Annotated[str, Field(max_length=50)]
    member_id: Annotated[str, Field(max_length=80)] | None = None
    session_uid: Annotated[str, Field(max_length=200)] | None = None
    reverts: Annotated[str, Field(pattern=r"^[0-9a-f]{40,64}$")] | None = None
    paths: Annotated[list[Annotated[str, Field(max_length=1000)]], Field(max_length=500)]


class CommitBatch(_Strict):
    repo: Annotated[str, Field(min_length=1, max_length=1000)]
    ref: Annotated[str, Field(min_length=1, max_length=200)]
    head: Annotated[str, Field(pattern=r"^[0-9a-f]{40,64}$")]
    expected_head: Annotated[str, Field(max_length=64)] | None = None
    commits: Annotated[list[CommitEvidence], Field(max_length=500)] = Field(default_factory=list)
    removed: Annotated[list[Annotated[str, Field(pattern=r"^[0-9a-f]{40,64}$")]], Field(max_length=2000)] = Field(default_factory=list)
    finalize: bool = True


class DiscoveryBody(_Strict):
    successor_pids: list[Annotated[str, Field(min_length=1, max_length=300)]] = Field(default_factory=list, max_length=2000)
    actor: Actor
    mode: Literal["who", "directory", "owner_of"] = "who"
    intent: Literal["explain", "owner", "approve"] = "explain"
    scope: Literal["team", "org"] = "team"
    team: Annotated[str, Field(max_length=200)] | None = None
    project: Annotated[str, Field(max_length=200)] | None = None
    repo: Annotated[str, Field(max_length=1000)] | None = None


class TeamCreateBody(_Strict):
    actor: Actor
    name: Short
    slug: Short | None = None
    kind: str = Field(default="team", pattern=r"^(team|initiative|division)$")
    parent_team_id: Short | None = None
    # A member reference: id, handle, `main/<handle>` or `owner`.
    lead: Short | None = None
    lead_member_id: Short | None = None
    charter: Annotated[str, Field(max_length=20000)] = ""
    standing_rules: list = Field(default_factory=list, max_length=100)
    coordinator_task_id: Short | None = None
    request_id: RequestId | None = None


class TeamPatchBody(_Strict):
    continuous: dict | None = None
    actor: Actor
    name: Short | None = None
    parent_team_id: Short | None = None
    lead: Short | None = None
    charter: Annotated[str, Field(max_length=20000)] | None = None
    standing_rules: list | None = Field(default=None, max_length=100)
    status: Short | None = None
    reason: Annotated[str, Field(max_length=500)] | None = None
    expected_revision: int | None = None
    request_id: RequestId | None = None


def _pool(request: Request):
    return request.app.state.pool


def _continuous_states(request: Request) -> list[dict]:
    reader = getattr(request.app.state, "read_continuous_states", None)
    return reader() if reader else []


async def _call(coro):
    try:
        return await coro
    except ItemsError as exc:
        raise HTTPException(status_code=exc.status, detail=exc.detail()) from None


@router.get("/snapshot")
async def snapshot(request: Request,
                   since_version: int | None = Query(None, ge=0, le=2**63 - 1),
                   legacy_placement: bool = False):
    result = await _call(org_db.snapshot(_pool(request), since_version, legacy_placement=legacy_placement))
    result["s4_min_wire"] = True
    return result


@router.get("/commit-cursor")
async def commit_cursor(request: Request, repo: str = Query(..., max_length=1000), ref: str = Query(..., max_length=200)):
    from dispatch import org_profiles
    return await _call(org_profiles.commit_cursor(_pool(request), repo, ref))


@router.post("/commit-evidence")
async def commit_evidence(body: CommitBatch, request: Request):
    """Trusted hub ingester only, under the API bearer; no agent-supplied actor."""
    from dispatch import org_profiles
    return await _call(org_profiles.ingest_commits(_pool(request), **body.model_dump()))


@router.post("/discovery")
async def discovery(body: DiscoveryBody, request: Request):
    from dispatch import org_discovery
    fields = body.model_dump()
    actor = fields.pop("actor")
    # candidates returns JSON-native values. Encode once with Pydantic's
    # existing native encoder, without FastAPI's additional recursive walk.
    return Response(to_json(await _call(org_discovery.candidates(_pool(request), actor, **fields))),
                    media_type="application/json")


@router.get("/changes")
async def changes(request: Request, since: int = Query(0, ge=0, le=2**63 - 1),
                  limit: int = Query(500, ge=1, le=2000)):
    return await _call(org_db.changes(_pool(request), since, limit))


@router.get("/members/by-pid")
async def member_by_pid(request: Request,
                        pid: str = Query(..., min_length=1, max_length=300),
                        viewer_pid: str | None = Query(None, max_length=300),
                        successor_pids: SuccessorPids = []):
    return await _call(org_db.member_for_pid(_pool(request), pid, viewer_pid=viewer_pid, successor_pids=successor_pids))


@router.post("/workspaces/reserve")
async def reserve_workspace(body: WorkspaceReserveBody, request: Request):
    from dispatch.config import REPOS
    return await _call(member_workspaces.reserve(
        _pool(request), body.actor.model_dump(), board=body.board, n=body.n,
        daemon_id=body.daemon_id, request_id=body.request_id, repos=REPOS))


@router.post("/workspaces/{workspace_id}/settle")
async def settle_workspace(workspace_id: Ref, body: WorkspaceSettleBody, request: Request):
    return await _call(member_workspaces.settle(
        _pool(request), body.actor.model_dump(), workspace_id=workspace_id,
        daemon_id=body.daemon_id, state=body.state, path=body.path,
        base_sha=body.base_sha, error=body.error))


@router.post("/workspaces/reconcile")
async def reconcile_workspaces(body: WorkspaceReconcileBody, request: Request):
    return await _call(member_workspaces.reconcile(
        _pool(request), daemon_id=body.daemon_id,
        active_workspace_ids=body.active_workspace_ids,
        live_workspace_ids=body.live_workspace_ids,
        local_creating_workspace_ids=body.local_creating_workspace_ids,
        older_than_seconds=body.older_than_seconds))


@router.get("/members/{ref:path}")
async def get_member(ref: Ref, request: Request, viewer_pid: str | None = Query(None, max_length=300),
                     successor_pids: SuccessorPids = []):
    return await _call(org_db.get_member(_pool(request), ref, viewer_pid=viewer_pid, successor_pids=successor_pids))


@router.post("/members")
async def hire_member(body: HireBody, request: Request):
    """Owner hires a member with no session yet (doc/org-model.md §4.2)."""
    return await _call(org_db.hire(
        _pool(request), body.actor.model_dump(), handle=body.handle, kind=body.kind,
        title=body.title, mandate=body.mandate, manager=body.manager, team=body.team,
        reason=body.reason, request_id=body.request_id))


@router.patch("/members/{ref:path}")
async def update_member_profile(ref: Ref, body: ProfileBody, request: Request):
    """Edit a member's title and/or mandate (§8.2): Owner or its manager chain."""
    changes = body.model_dump(exclude_unset=True)
    actor = changes.pop("actor")
    reason = changes.pop("reason", None)
    expected = changes.pop("expected_revision", None)
    request_id = changes.pop("request_id", None)
    return await _call(org_db.update_profile(
        _pool(request), actor, ref, changes, reason=reason, expected_revision=expected,
        request_id=request_id))


@router.post("/members/{ref:path}/move")
async def move_member(ref: Ref, body: MoveBody, request: Request):
    fields = body.model_fields_set & {"manager", "primary_team_id"}
    return await _call(org_db.move(
        _pool(request), body.actor.model_dump(), ref, reason=body.reason,
        manager=body.manager, primary_team_id=body.primary_team_id, fields=fields,
        expected_revision=body.expected_revision, request_id=body.request_id))


@router.post("/members/{ref:path}/retire")
async def retire_member(ref: Ref, body: RetireBody, request: Request):
    return await _call(org_db.retire(
        _pool(request), body.actor.model_dump(), ref, reason=body.reason,
        request_id=body.request_id))


@router.post("/members/{ref:path}/authority")
async def member_authority(ref: Ref, body: AuthorityBody, request: Request):
    """Whether the actor may control this member's sessions: the check move
    and retire use (Owner, or a member up its manager chain; with `self_ok`
    also the member's own main session). 403 `not_member`/`not_manager`."""
    return await _call(org_db.authority(
        _pool(request), body.actor.model_dump(), ref, self_ok=body.self_ok, session=body.session))


@router.post("/members/authority-batch")
async def member_authority_batch(body: AuthorityBatchBody, request: Request):
    """Read-only manager-chain checks for a session listing.

    This is the batched form of ``POST /members/{ref}/authority``.  It keeps
    ``list_sessions`` to one planning-API request even when a lead has many
    report sessions; denied or stale targets are returned simply as absent
    from ``allowed`` so one unrelated member cannot poison the whole listing.
    """
    return await _call(org_db.authority_batch(
        _pool(request), body.actor.model_dump(),
        [target.model_dump() for target in body.targets], self_ok=body.self_ok))


@router.post("/members/{ref:path}/handover")
async def handover(ref: Ref, body: HandoverBody, request: Request):
    return await _call(member_handover.get_or_decide(
        _pool(request), body.actor.model_dump(), ref, decision=body.decision,
        entry_id=body.entry_id, reason=body.reason, request_id=body.request_id))


@router.post("/members/{ref:path}/rebind_main")
async def rebind_main(ref: Ref, body: RebindMainBody, request: Request):
    return await _call(org_db.rebind_main(
        _pool(request), body.actor.model_dump(), ref, session=body.pid,
        reason=body.reason, request_id=body.request_id, expected_generation=body.expected_generation))


@router.post("/occupancy/claim")
async def claim_occupancy(body: OccupancyClaimBody, request: Request):
    fields = body.model_dump()
    actor = fields.pop("actor")
    ref = fields.pop("member")
    return await _call(occupancy.claim(_pool(request), actor, ref, **fields))


@router.post("/occupancy/observe")
async def observe_occupancy(body: OccupancyObserveBody, request: Request):
    return await _call(occupancy.observe(_pool(request), body.daemon_id,
                                       [s.model_dump(exclude_unset=True) for s in body.sessions]))


@router.post("/occupancy/release")
async def release_occupancy(body: OccupancyReleaseBody, request: Request):
    return await _call(occupancy.release(_pool(request), body.actor.model_dump(exclude_unset=True),
                                         daemon_id=body.daemon_id, session_uid=body.session_uid,
                                         occupancy_id=body.occupancy_id,
                                         occupancy_generation=body.occupancy_generation,
                                         reason=body.reason, request_id=body.request_id))


@router.post("/members/{ref:path}/reinstate")
async def reinstate_member(ref: Ref, body: ReinstateBody, request: Request):
    return await _call(org_db.reinstate(
        _pool(request), body.actor.model_dump(), ref, reason=body.reason,
        request_id=body.request_id))


@router.post("/assistants/promote")
async def promote_assistant(body: PromoteBody, request: Request):
    """A member's assistant becomes a new member managed by it (§4.2)."""
    return await _call(org_db.promote(
        _pool(request), body.actor.model_dump(), pid=body.pid, handle=body.handle,
        title=body.title, team=body.team, manager=body.manager, reason=body.reason,
        home_refused=body.home_refused, request_id=body.request_id, with_subtree=body.with_subtree, expected_sessions=body.expected_sessions))


@router.post("/repair/auto-placed-assistant")
async def repair_auto_placed_assistant(body: RepairAutoPlacedBody, request: Request):
    return await _call(org_db.repair_auto_placed(
        _pool(request), body.actor.model_dump(), member=body.member, destination=body.destination,
        reason=body.reason, request_id=body.request_id))


@router.post("/repair/workspace-mark")
async def repair_workspace_mark(body: WorkspaceMarkBody, request: Request):
    return await _call(org_db.set_workspace_mark(
        _pool(request), body.actor.model_dump(), member=body.member, daemon_id=body.daemon_id,
        workspace_id=body.workspace_id, path=body.path, kind=body.kind,
        reason=body.reason, request_id=body.request_id))


@router.post("/assistants/reassign")
async def reassign_assistant(body: ReassignBody, request: Request):
    return await _call(org_db.reassign(
        _pool(request), body.actor.model_dump(), pid=body.pid, member=body.member,
        reason=body.reason, request_id=body.request_id, expected_sessions=body.expected_sessions))


@router.post("/assistants/close")
async def close_assistant(body: CloseAssistantBody, request: Request):
    """Deliberately close a member's assistant (O5): authority and the
    holds hand-back; the session's daemon then closes it."""
    return await _call(org_db.close_assistant(
        _pool(request), body.actor.model_dump(), pid=body.pid, member_id=body.member_id,
        reason=body.reason, ended_by=body.ended_by, request_id=body.request_id))


@router.get("/teams/{ref}")
async def get_team(ref: Ref, request: Request):
    return await _call(org_db.get_team(_pool(request), ref))


@router.post("/teams")
async def create_team(body: TeamCreateBody, request: Request):
    return await _call(org_db.team_create(
        _pool(request), body.actor.model_dump(), name=body.name, slug=body.slug,
        kind=body.kind, parent_team_id=body.parent_team_id,
        lead=body.lead or body.lead_member_id, charter=body.charter,
        standing_rules=body.standing_rules, coordinator_task_id=body.coordinator_task_id,
        request_id=body.request_id))


@router.patch("/teams/{ref}")
async def patch_team(ref: Ref, body: TeamPatchBody, request: Request):
    changes = body.model_dump(exclude_unset=True)
    actor = changes.pop("actor")
    reason = changes.pop("reason", None)
    expected = changes.pop("expected_revision", None)
    request_id = changes.pop("request_id", None)
    return await _call(org_db.team_update(
        _pool(request), actor, ref, changes, reason=reason, expected_revision=expected,
        request_id=request_id))


@router.get("/roster")
async def roster(request: Request):
    return await _call(org_db.roster(_pool(request), _continuous_states(request)))


@router.post("/roster/apply")
async def roster_apply(body: RosterApplyBody, request: Request):
    rows = [row.model_dump(exclude_unset=True) for row in body.rows]
    for row in rows:
        if row.get("home_workspace") is not None:
            row["home_workspace"] = dict(row["home_workspace"])
    return await _call(org_db.roster_apply(
        _pool(request), body.actor.model_dump(), rows, body.request_id,
        _continuous_states(request)))


@router.post("/adopt")
async def adopt(body: AdoptBody, request: Request):
    return await _call(org_db.adopt(
        _pool(request), body.actor.model_dump(), pid=body.pid, handle=body.handle,
        title=body.title, kind=body.kind, team_id=body.team_id, manager=body.manager,
        home_workspace=body.home_workspace.model_dump() if body.home_workspace else None,
        request_id=body.request_id))


@router.get("/events")
async def events(request: Request, subject_type: str | None = Query(None, max_length=40),
                 subject_id: str | None = Query(None, max_length=200),
                 limit: int = Query(100, ge=1, le=1000)):
    return await _call(org_db.list_events(
        _pool(request), subject_type=subject_type, subject_id=subject_id, limit=limit))
