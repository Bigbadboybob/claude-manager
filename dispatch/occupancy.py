"""S6 occupancy identity. Central claims serialize on the org/task write lock.

Consumer inheritance is delegated to member_consumers under its single API
switch. With it off, claims retain the C1 behavior and explicit rebind keeps
its manual handoff.
"""
from __future__ import annotations

import json
import logging
import os

from dispatch import org_db

logger = logging.getLogger("cm.occupancy")
BACKFILL = "050_occupancy_member_attribution"


def missing_checkout_message(member: str, daemon: str) -> str:
    return (f"member '{member}' has no home or stream checkout on host '{daemon}'; "
            "create its checkout on that host before filling the seat")


def wire(row, member):
    return {"member_id": row["member_id"], "handle": member["handle"], "kind": member["kind"],
            "occupancy_id": row["id"], "occupancy_generation": row["occupancy_generation"],
            "acting_as": row["role"], "pid": row["pid"], "daemon_id": row["daemon_id"],
            "session_uid": row["session_uid"], "predecessor": row["predecessor"]}


async def current(conn, member_id):
    return await conn.fetchrow("""SELECT * FROM incarnations
        WHERE member_id=$1 AND role='main' AND ended_at IS NULL FOR UPDATE""", member_id)


async def claim_locked(conn, actor, member, target, *, expected_generation, reason,
                       replace=False, request_id=None):
    """Shared atomic claim. Caller holds the org/task lock and has authorized it.

    No filesystem or process side effects occur here.
    Same-UID recovery returns the existing row before checking stale retries.
    """
    member_id = member["id"]
    from dispatch import member_consumers, member_continuity
    await member_consumers.lock_member(conn, member_id)
    await member_consumers.require_compatible(conn)
    await member_continuity.require_compatible(conn)
    old = await current(conn, member_id)
    if old:
        await member_consumers.capture_inferred_locked(conn, old['pid'])
    if old and old["pid"] == target["pid"]:
        if member["status"] == "vacant":
            await conn.execute("UPDATE members SET status='active',revision=revision+1,updated_at=now() WHERE id=$1", member_id)
        await member_consumers.reconcile_member_locked(conn, member_id)
        return wire(old, member)
    if member["status"] not in ("active", "vacant"):
        raise org_db._err(409, "member_unavailable", "only an active or vacant member can receive a new main")
    generation = member["occupancy_generation"]
    if expected_generation != generation:
        raise org_db._err(409, "occupancy_conflict", "the member's main changed; the disputed assignment was not admitted",
                          member_id=member_id, expected_generation=expected_generation,
                          current_generation=generation)
    if old and member["status"] != "vacant" and not replace:
        raise org_db._err(409, "member_occupied", "the member already has a main; use an explicit replacement")
    existing = await conn.fetchrow("SELECT * FROM incarnations WHERE pid=$1 AND ended_at IS NULL FOR UPDATE", target["pid"])
    if existing and existing["role"] == "main":
        raise org_db._err(409, "already_member", "the target already occupies another member's seat")
    if existing:
        await conn.execute("UPDATE incarnations SET ended_at=now(),end_reason='became_main' WHERE id=$1", existing["id"])
    if old:
        await conn.execute("UPDATE incarnations SET ended_at=now(),end_reason=$2 WHERE id=$1",
                           old["id"], f"replacement:{reason[:180]}")
        await conn.execute("""UPDATE org_session_facts SET acting_as='closed', assignment_authoritative=true
            WHERE pid=$1""", old["pid"])
    # The predicate is the compare-and-set, even though the common lock also
    # serializes current callers. No future caller may omit it accidentally.
    bumped = await conn.fetchval("""UPDATE members SET occupancy_generation=occupancy_generation+1,
            status=CASE WHEN status='vacant' THEN 'active' ELSE status END,
            revision=revision+1,updated_at=now()
        WHERE id=$1 AND occupancy_generation=$2 RETURNING occupancy_generation""", member_id, expected_generation)
    if bumped is None:
        raise org_db._err(409, "occupancy_conflict", "the member's generation changed during admission")
    row = await conn.fetchrow("""INSERT INTO incarnations(member_id,role,occupancy_generation,pid,
            daemon_id,session_uid,workspace_id,predecessor)
        VALUES($1,'main',$2,$3,$4,$5,$6,$7) RETURNING *""", member_id, bumped,
        target["pid"], target["daemon_id"], target["session_uid"], target.get("workspace_id"), old["id"] if old else None)
    await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,workspace_id,
            member_id,acting_as,assignment_authoritative)
        VALUES($1,$2,$3,$4,$5,'main',true) ON CONFLICT(pid) DO UPDATE SET
            member_id=EXCLUDED.member_id,acting_as='main',assignment_authoritative=true""",
        target["pid"], target["daemon_id"], target["session_uid"], target.get("workspace_id"), member_id)
    result = wire(row, member)
    handoff = await member_consumers.reconcile_member_locked(conn, member_id)
    if member_consumers.enabled():
        result['consumer_handoff'] = handoff
    if member_continuity.enabled() and member['occupancy_generation'] > 0:
        from dispatch import member_handover
        source_pid = old['pid'] if old else await conn.fetchval("""SELECT pid FROM incarnations
            WHERE member_id=$1 AND role='main' AND id<>$2 ORDER BY occupancy_generation DESC,id DESC LIMIT 1""", member_id, row['id'])
        result['handover_id'] = await member_handover.begin_locked(conn, actor, member_id, row,
            source_pid=source_pid, kind='replacement', key=f"replacement:{row['id']}")
    await org_db._event(conn, "member", member_id, "main_replaced" if old else "main_claimed", actor,
                        prev=wire(old, member) if old else None, new=result,
                        reason=reason, request_id=request_id)
    return result


async def claim(pool, actor, ref, *, daemon_id, session_uid, workspace_id,
                expected_generation=None, reason, request_id, replace=False, continuous_id=None):
    target = {"pid": f"agent:{daemon_id}:{session_uid}", "daemon_id": daemon_id,
              "session_uid": session_uid, "workspace_id": workspace_id}
    request = {"member": ref, **target, "expected_generation": expected_generation,
               "reason": reason, "replace": replace, "continuous_id": continuous_id}
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        capable = await conn.fetchval("SELECT $2 = ANY(capabilities) FROM org_daemons WHERE daemon_id=$1", daemon_id, "occupancy_v1")
        if capable is not True:
            raise org_db._err(409, "occupancy_unsupported", "this host does not advertise occupancy_v1")
        await fence(conn, actor, "occupancy.claim")
        stored = await conn.fetchrow("SELECT * FROM occupancy_claims WHERE daemon_id=$1 AND request_id=$2",
                                    daemon_id, request_id)
        if stored:
            prior_request = dict(stored["request"])
            # A replay may carry a newly minted uid/pid and a stale generation
            # read. Compare the durable admission intent explicitly; these
            # transport/retry fields must not turn an idempotent replay into a
            # request conflict.
            intent_keys = ("member", "daemon_id", "workspace_id", "reason", "replace", "continuous_id")
            same_intent = all(prior_request.get(k) == request.get(k) for k in intent_keys)
            if stored["actor_pid"] != actor["pid"] or not same_intent:
                raise org_db._err(409, "request_conflict", "occupancy request_id already names a different claim")
            response = stored["response"]
            live = await current(conn, response["member_id"])
            if live and live["id"] == response["occupancy_id"]:
                return response
            if live:
                raise org_db._err(409, "occupancy_conflict", "the accepted claim has since been replaced")
            # The process may have crashed after CAS and compensation may have
            # closed the old row.  Re-admit the same durable fire token at the
            # same UID instead of minting a second session identity.
            member = await conn.fetchrow("SELECT * FROM members WHERE id=$1 FOR UPDATE", response["member_id"])
            if not member:
                raise org_db._err(404, "not_found", "no claimable member")
            if member["occupancy_generation"] != response["occupancy_generation"]:
                raise org_db._err(409, "occupancy_conflict", "the accepted claim has since been replaced")
            target = {"pid": f"agent:{daemon_id}:{prior_request['session_uid']}",
                      "daemon_id": daemon_id, "session_uid": prior_request["session_uid"],
                      "workspace_id": prior_request.get("workspace_id")}
            response = await claim_locked(conn, actor, member, target,
                                          expected_generation=member["occupancy_generation"],
                                          reason=prior_request["reason"],
                                          replace=bool(prior_request.get("replace")),
                                          request_id=request_id)
            # Keep the original UID/checkout intent through every replay.
            # Only the newly admitted incarnation/generation changes.
            await conn.execute("UPDATE occupancy_claims SET response=$3 WHERE daemon_id=$1 AND request_id=$2",
                               daemon_id, request_id, response)
            return response
        member_id = await org_db._resolve_member_id(conn, ref) if ref else None
        if member_id is None and continuous_id:
            member_id = await conn.fetchval("SELECT member_id FROM continuous_members WHERE daemon_id=$1 AND continuous_id=$2",
                                            daemon_id, continuous_id)
        if not member_id or member_id == org_db.OWNER_ID:
            raise org_db._err(404, "not_found", "no claimable member")
        member = await conn.fetchrow("SELECT * FROM members WHERE id=$1 FOR UPDATE", member_id)
        if continuous_id is not None:
            registered = await conn.fetchval("""SELECT 1 FROM continuous_members
                WHERE daemon_id=$1 AND continuous_id=$2 AND member_id=$3""", daemon_id, continuous_id, member_id)
            if not registered or member["kind"] != "continuous":
                raise org_db._err(403, "wrong_continuous_host", "this host/task does not own the continuous member")
        else:
            await org_db._require_chain(conn, actor, member_id, "replace the main of")
        result = await claim_locked(conn, actor, member, target,
                                    expected_generation=member["occupancy_generation"] if expected_generation is None else expected_generation, reason=reason,
                                    replace=replace, request_id=request_id)
        await conn.execute("""INSERT INTO occupancy_claims(daemon_id,request_id,actor_pid,request,response)
            VALUES($1,$2,$3,$4,$5)""", daemon_id, request_id, actor["pid"], request, result)
        return result


async def claim_continuous(pool, actor, *, daemon_id, continuous_id, session_uid,
                           workspace_id, request_id, reason):
    return await claim(pool, actor, None, daemon_id=daemon_id, continuous_id=continuous_id,
                       session_uid=session_uid, workspace_id=workspace_id,
                       expected_generation=None, request_id=request_id, replace=True, reason=reason)


async def release(pool, actor, *, daemon_id, session_uid, reason, request_id,
                  occupancy_id=None, occupancy_generation=None):
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        stored = await org_db._stored_request(conn, request_id, actor, "occupancy.release")
        if stored is not None:
            return stored
        pid = f"agent:{daemon_id}:{session_uid}"
        row = await conn.fetchrow("""SELECT i.*,m.id AS member_id FROM incarnations i
            JOIN members m ON m.id=i.member_id WHERE i.pid=$1 AND i.role='main' AND i.ended_at IS NULL FOR UPDATE""", pid)
        if row and occupancy_id is not None and row["id"] != occupancy_id:
            row = None
        if row and occupancy_generation is not None and row["occupancy_generation"] != occupancy_generation:
            row = None
        if row:
            from dispatch import member_consumers
            await member_consumers.lock_member(conn, row['member_id'])
            await member_consumers.require_compatible(conn)
            await member_consumers.capture_inferred_locked(conn, pid)
            await conn.execute("UPDATE incarnations SET ended_at=now(),end_reason=$2 WHERE id=$1", row["id"], f"occupancy:{reason[:180]}")
            await conn.execute("UPDATE org_session_facts SET acting_as='closed' WHERE pid=$1", pid)
            await member_consumers.reconcile_member_locked(conn, row['member_id'])
        response={"released":bool(row),"session_uid":session_uid,"member_id":row["member_id"] if row else None,
                  "reason":reason}
        await org_db._store_request(conn, request_id, actor, "occupancy.release", response)
        return response


def fencing_mode():
    mode = os.environ.get("CM_OCCUPANCY_FENCING", "shadow").strip().lower()
    if mode not in ("shadow", "enforce"):
        raise RuntimeError("CM_OCCUPANCY_FENCING must be shadow or enforce")
    return mode


async def fence(conn, actor, method):
    """Observe a proposed new fence, or enforce it. Never grant authority.

    Legacy callers need no new fields: the current pid is authoritative.
    A supplied generation is checked against that pid's central occupancy.
    Shadow leaves the existing authorization decision to the caller.
    """
    if org_db._is_owner(actor):
        return
    row = await conn.fetchrow(
        """SELECT i.*, m.occupancy_generation AS current_generation
             FROM incarnations i JOIN members m ON m.id=i.member_id
            WHERE i.pid=$1 AND i.role='main'
            ORDER BY (i.ended_at IS NULL) DESC, i.id DESC LIMIT 1""", actor.get("pid"))
    if row is None:
        return
    generation = actor.get("occupancy_generation")
    stale = (row["ended_at"] is not None
             or row["occupancy_generation"] != row["current_generation"]
             or generation is not None and generation != row["occupancy_generation"]
             or actor.get("occupancy_id") is not None and actor["occupancy_id"] != row["id"]
             or actor.get("member_id") is not None and actor["member_id"] != row["member_id"])
    if not stale:
        return
    mode = fencing_mode()
    detail = {"caller": actor.get("pid"), "member": row["member_id"],
              "generation": generation, "row_generation": row["occupancy_generation"],
              "current_generation": row["current_generation"], "method": method, "mode": mode}
    logger.warning("not_main_session %s", json.dumps(detail, sort_keys=True))
    if mode == "enforce":
        raise org_db._err(403, "not_main_session",
                          "this session no longer occupies the member's main seat", **detail)


async def observe_locked(conn, daemon_id, sessions):
    """Record spawn/revive facts without ever promoting a stamp to main.

    Current main rows are unchanged. A former main returning at its old uid
    gets a separate assistant role; its closed main row stays closed forever.
    """
    result = {}
    for session in sessions:
        uid = session.get("session_uid")
        if not isinstance(uid, str) or not uid or session.get("engine") not in org_db.AGENT_ENGINES:
            continue
        pid = f"agent:{daemon_id}:{uid}"
        row = await conn.fetchrow("SELECT * FROM incarnations WHERE pid=$1 AND ended_at IS NULL FOR UPDATE", pid)
        former = await conn.fetchrow("""SELECT * FROM incarnations WHERE pid=$1 AND role='main'
            AND ended_at IS NOT NULL ORDER BY id DESC LIMIT 1""", pid)
        fact = await conn.fetchrow("SELECT * FROM org_session_facts WHERE pid=$1", pid)
        if fact and fact["acting_as"] == "closed" and not session.get("reviving"):
            continue  # stale heartbeat from the process being closed/replaced
        if (row and row["role"] == "assistant" and fact and fact["assignment_authoritative"]
                and fact["acting_as"] in ("assistant", "worker") and fact["member_id"] != row["member_id"]):
            await conn.execute("UPDATE incarnations SET ended_at=now(),end_reason='reassigned' WHERE id=$1", row["id"])
            row = None
        if row:
            member_id = row["member_id"]
        elif fact and fact["assignment_authoritative"] and fact["acting_as"] in ("assistant", "worker"):
            member_id = fact["member_id"]
        elif former:
            member_id = former["member_id"]
        elif fact and fact["acting_as"] in ("assistant", "worker"):
            member_id = fact["member_id"]
        else:
            member_id = session.get("member_id") if session.get("acting_as") in ("assistant", "worker") else None
        if not member_id:
            continue
        member = await conn.fetchrow("SELECT * FROM members WHERE id=$1", member_id)
        if not member:
            continue
        if not row:
            prior = await conn.fetchval("""SELECT id FROM incarnations WHERE member_id=$1
                AND pid=$2 AND role='assistant' ORDER BY id DESC LIMIT 1""", member_id, pid)
            if prior:
                row = await conn.fetchrow("""UPDATE incarnations SET ended_at=NULL,end_reason=NULL,
                    occupancy_generation=$2 WHERE id=$1 RETURNING *""", prior, member["occupancy_generation"])
            else:
                row = await conn.fetchrow("""INSERT INTO incarnations(member_id,role,occupancy_generation,
                    pid,daemon_id,session_uid,workspace_id)
                    VALUES($1,'assistant',$2,$3,$4,$5,$6) RETURNING *""", member_id,
                    member["occupancy_generation"], pid, daemon_id, uid, session.get("workspace_id"))
        if row["role"] == "main" and member["status"] == "vacant":
            await conn.execute("UPDATE members SET status='active',revision=revision+1,updated_at=now() WHERE id=$1", member_id)
        acting_as = "main" if row["role"] == "main" else (
            "worker" if member["kind"] == "continuous" and not former else "assistant")
        await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,workspace_id,
                member_id,acting_as,assignment_authoritative)
            VALUES($1,$2,$3,$4,$5,$6,true) ON CONFLICT(pid) DO UPDATE SET
                member_id=EXCLUDED.member_id,acting_as=EXCLUDED.acting_as,assignment_authoritative=true
            WHERE (org_session_facts.member_id,org_session_facts.acting_as,org_session_facts.assignment_authoritative)
                IS DISTINCT FROM (EXCLUDED.member_id,EXCLUDED.acting_as,true)""",
            pid, daemon_id, uid, session.get("workspace_id"), member_id, acting_as)
        result[uid] = {**wire(row, member), "acting_as": acting_as}
        if former and row["role"] != "main":
            result[uid]["notice"] = "Your main session was replaced. You are now an assistant; member management belongs to the successor."
    return result


async def observe(pool, daemon_id, sessions):
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        capable = await conn.fetchval("SELECT $2 = ANY(capabilities) FROM org_daemons WHERE daemon_id=$1", daemon_id, "occupancy_v1")
        if capable is not True:
            return {"occupancies": {}}
        return {"occupancies": await observe_locked(conn, daemon_id, sessions)}


async def sync_facts(conn, pids):
    rows = await conn.fetch("""SELECT f.*,s.engine FROM org_session_facts f
        JOIN session_states s ON s.pid=f.pid WHERE f.pid=ANY($1::text[])""", list(pids))
    for daemon in {r["daemon_id"] for r in rows}:
        await observe_locked(conn, daemon, [dict(r) for r in rows if r["daemon_id"] == daemon])


async def backfill(pool):
    """One marker-gated, atomic pass. Ordinary API starts run only the read.

    Existing assistant facts acquire occupancy rows first. Member attribution
    is filled only where a current occupancy proves it, never through history.
    """
    async with pool.acquire() as conn:
        if await conn.fetchval("SELECT 1 FROM migrations_applied WHERE name=$1", BACKFILL):
            return
        async with conn.transaction():
            await org_db._lock(conn)
            await conn.fetchrow(
                """WITH marker AS (
                       INSERT INTO migrations_applied(name) VALUES($1)
                       ON CONFLICT DO NOTHING RETURNING name),
                   assistants AS (
                       INSERT INTO incarnations(member_id,role,occupancy_generation,pid,
                                                daemon_id,session_uid,workspace_id)
                       SELECT f.member_id,'assistant',m.occupancy_generation,f.pid,
                              f.daemon_id,f.session_uid,f.workspace_id
                         FROM org_session_facts f JOIN members m ON m.id=f.member_id
                         JOIN session_states s ON s.pid=f.pid
                        WHERE EXISTS(SELECT 1 FROM marker)
                          AND f.acting_as IN ('assistant','worker')
                          AND m.status IN ('active','vacant')
                          AND s.exited_at IS NULL AND s.state <> 'exited'
                          AND NOT EXISTS(SELECT 1 FROM incarnations i WHERE i.pid=f.pid AND i.ended_at IS NULL)
                       ON CONFLICT DO NOTHING RETURNING pid,member_id),
                   current AS (
                       SELECT pid,member_id FROM incarnations WHERE ended_at IS NULL AND role <> 'standby'
                       UNION SELECT pid,member_id FROM assistants),
                   holds AS (
                       UPDATE item_holders h SET member_id=c.member_id FROM current c
                        WHERE EXISTS(SELECT 1 FROM marker) AND h.pid=c.pid AND h.member_id IS NULL
                       RETURNING h.item_id),
                   pushes AS (
                       UPDATE item_pushes p SET member_id=c.member_id FROM current c
                        WHERE EXISTS(SELECT 1 FROM marker) AND p.pid=c.pid AND p.member_id IS NULL
                       RETURNING p.id)
                   SELECT (SELECT count(*) FROM holds) AS holds,
                          (SELECT count(*) FROM pushes) AS pushes""", BACKFILL)
