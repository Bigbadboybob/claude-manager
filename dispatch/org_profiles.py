"""S5 evidence and profile projection. Authored content is data, never instructions.

No language model is used. Board evidence is org-readable. Private messages are
never ingested; report summaries require member/session visibility. Membership is resolved at the event time, never from
the identity of the person who happened to click Done.
"""

from __future__ import annotations

from collections import defaultdict
from datetime import UTC, datetime, timedelta

COMMIT_REF_CAP = 10.0  # Provisional: five matching authored commits per repo/ref.
TAG_VERIFICATION_ROW_LIMIT = 500
TAG_VERIFICATION_SOURCE_LIMIT = 2000


def untrusted(value):
    """Wrap authored display text without changing machine-readable identities."""
    if value is None:
        return None
    return {"untrusted_text": value}


def authored_field(entry):
    return {**entry, "value": untrusted(entry.get("value"))} if isinstance(entry, dict) else untrusted(entry)


async def member_at(conn, pid, at, attribution=None, *, recorded_member_id=None):
    if recorded_member_id:
        return await conn.fetchval("SELECT id FROM members WHERE id=$1", recorded_member_id)
    if pid == "owner":
        return "mem_owner"
    if isinstance(attribution, dict) and attribution.get("member_id"):
        return await conn.fetchval("SELECT id FROM members WHERE id = $1", attribution["member_id"])
    # A historical main incarnation is durable evidence. Current assistant
    # facts alone cannot establish who an assistant worked for in the past.
    return await conn.fetchval(
        """SELECT member_id FROM incarnations WHERE pid = $1 AND started_at <= $2
             AND (ended_at IS NULL OR ended_at >= $2) ORDER BY started_at DESC LIMIT 1""", pid, at)


async def hold_members(conn, holds):
    """Batch member_at's exact precedence for legacy reviewer/approver holds.

    Unlike members_at_times, current assistant facts do not establish historical
    attribution here. A recorded but missing member must not fall back to a pid.
    """
    claims, pids = set(), set()
    choices = []
    for h in holds:
        recorded = h["member_id"]
        attribution = h["attribution"]
        attributed = attribution.get("member_id") if isinstance(attribution, dict) else None
        if recorded:
            choices.append(("claim", recorded))
            claims.add(recorded)
        elif h["pid"] == "owner":
            choices.append(("owner", "mem_owner"))
        elif attributed:
            choices.append(("claim", attributed))
            claims.add(attributed)
        else:
            choices.append(("pid", h["pid"]))
            pids.add(h["pid"])
    known = {r["id"] for r in await conn.fetch(
        "SELECT id FROM members WHERE id=ANY($1::text[])", sorted(claims))} if claims else set()
    incarnations = defaultdict(list)
    if pids:
        for r in await conn.fetch(
                """SELECT pid,member_id,started_at,ended_at FROM incarnations
                   WHERE pid=ANY($1::text[]) ORDER BY started_at DESC""", sorted(pids)):
            incarnations[r["pid"]].append(r)
    result = []
    for h, (kind, value) in zip(holds, choices):
        if kind == "owner":
            member = value
        elif kind == "claim":
            member = value if value in known else None
        else:
            member = next((r["member_id"] for r in incarnations[value]
                           if r["started_at"] <= h["added_at"] and
                           (r["ended_at"] is None or r["ended_at"] >= h["added_at"])), None)
        result.append(member)
    return result


async def member_at_time(conn, pid, at):
    """Resolve a pid's historical member assignment, including assistants.

    This is attribution evidence only; it is intentionally separate from the
    current-role privacy checks in ``projection``.
    """
    return (await members_at_times(conn, [(pid, at)]))[0]


async def members_at_times(conn, requests):
    """Resolve many historical pids with one batch of SQL reads."""
    if not requests:
        return []
    pids = sorted({pid for pid, _ in requests if pid != "owner"})
    incarnations = await conn.fetch(
        """SELECT pid, member_id, started_at, ended_at FROM incarnations
           WHERE pid=ANY($1::text[]) ORDER BY pid,started_at""", pids) if pids else []
    facts = await conn.fetch(
        """SELECT pid, member_id, acting_as, spawned_at FROM org_session_facts
           WHERE pid=ANY($1::text[])""", pids) if pids else []
    events = await conn.fetch(
        """SELECT type, subject_id, prev, new, at FROM org_events
           WHERE type IN ('assistant_joined','assistant_reassigned','assistant_promoted',
                          'close_assistant','assistant_killed')
             AND (new->>'pid'=ANY($1::text[]) OR prev->>'assistant'=ANY($1::text[])
                  OR prev->>'pid'=ANY($1::text[])) ORDER BY at,id""", pids) if pids else []
    by_inc, by_fact, by_event = defaultdict(list), defaultdict(list), defaultdict(list)
    for row in incarnations: by_inc[row["pid"]].append(row)
    for row in facts: by_fact[row["pid"]].append(row)
    for row in events:
        payload = row["new"] or {}
        pid = payload.get("pid") or (row["prev"] or {}).get("assistant") or (row["prev"] or {}).get("pid")
        if pid: by_event[pid].append(row)
    out = []
    for pid, at in requests:
        if pid == "owner":
            out.append("mem_owner"); continue
        member = next((r["member_id"] for r in by_inc[pid]
                       if r["started_at"] <= at and (r["ended_at"] is None or r["ended_at"] >= at)), None)
        if member is None:
            for event in by_event[pid]:
                if event["at"] > at: break
                payload = event["new"] or {}
                if event["type"] in ("assistant_joined", "assistant_reassigned"):
                    member = payload.get("member_id") or event["subject_id"]
                elif event["type"] == "assistant_promoted":
                    member = payload.get("member_id")
                else:
                    member = None
        if member is None:
            future = next((e for e in by_event[pid] if e["at"] > at), None)
            if future:
                member = ((future["prev"] or {}).get("member_id") or future["subject_id"]
                          if future["type"] == "assistant_reassigned" else
                          future["subject_id"] if future["type"] != "assistant_joined" else None)
        if member is None:
            member = next((r["member_id"] for r in by_fact[pid]
                           if r["acting_as"] in ("assistant", "worker") and r["spawned_at"] <= at), None)
        out.append(member)
    return out


async def put(conn, *, key, role, member, kind, at, title, ref, weight=0,
              board=None, item=None, corrects=None):
    if not member:
        return
    await conn.execute(
        """INSERT INTO org_evidence
           (source_key, attribution_role, member_id, kind, occurred_at, board_id,
            item_id, title, ref, weight, corrects)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING""",
        key, role, member, kind, at, board, item, (title or "")[:400], ref, weight, corrects)


async def commit_cursor(pool, repo, ref):
    async with pool.acquire() as conn:
        head = await conn.fetchval("SELECT head_sha FROM org_commit_cursors WHERE repo=$1 AND ref=$2", repo, ref)
        known = await conn.fetch("SELECT sha FROM org_commit_sources WHERE repo=$1 AND ref=$2 AND active ORDER BY sha", repo, ref)
    return {"head": head, "known": [r["sha"] for r in known]}


async def commit_session_member(conn, uid, at):
    matches = await conn.fetch("""SELECT DISTINCT pid, member_id FROM incarnations
           WHERE session_uid=$1 AND started_at<=$2 AND (ended_at IS NULL OR ended_at>=$2)""", uid, at)
    members = {r["member_id"] for r in matches}
    occupied_pids = {r["pid"] for r in matches}
    facts = await conn.fetch(
        """SELECT f.pid, f.member_id, f.acting_as FROM org_session_facts f
           JOIN session_states s ON s.pid=f.pid WHERE f.session_uid=$1
           AND f.member_id IS NOT NULL AND f.spawned_at<=$2
           AND (s.exited_at IS NULL OR s.exited_at>=$2)""", uid, at)
    # Heartbeat facts expire after seven days. Assignment events are durable
    # and retain host-qualified pids, so a late scan can still credit work.
    historical = await conn.fetch(
        """WITH authors AS (
             SELECT DISTINCT coalesce(new->>'pid',prev->>'assistant',prev->>'pid') AS pid
             FROM org_events WHERE type IN ('assistant_joined','assistant_reassigned',
                 'assistant_promoted','close_assistant','assistant_killed'))
           SELECT a.pid, NULL::text AS member_id, NULL::text AS acting_as
           FROM authors a LEFT JOIN session_states s ON s.pid=a.pid
           WHERE a.pid LIKE 'agent:%' AND right(a.pid,length($1)+1)=':'||$1
             AND NOT EXISTS(SELECT 1 FROM org_session_facts f WHERE f.pid=a.pid)
             AND (s.started_at IS NULL OR s.started_at<=$2)
             AND (s.exited_at IS NULL OR s.exited_at>=$2)""", uid, at)
    # Facts and events may name the same pid; evaluate each host-qualified
    # pid once so a reused session UID stays ambiguous.
    fact_by_pid = {r["pid"]: r for r in facts}
    for row in historical:
        fact_by_pid.setdefault(row["pid"], row)
    for pid, fact in fact_by_pid.items():
        if pid in occupied_pids:
            continue
        events = await conn.fetch(
            """SELECT type, subject_id, prev, new FROM org_events
               WHERE type IN ('assistant_joined','assistant_reassigned','assistant_promoted',
                              'close_assistant','assistant_killed')
                 AND (new->>'pid'=$1 OR prev->>'assistant'=$1 OR prev->>'pid'=$1)
                 AND at <= $2 ORDER BY at,id""", pid, at)
        member = None
        event_seen = bool(events)
        for event in events:
            new = event["new"] or {}
            if event["type"] in ("assistant_joined", "assistant_reassigned"):
                member = new.get("member_id") or event["subject_id"]
            elif event["type"] == "assistant_promoted":
                member = new.get("member_id")
            else:
                member = None
        if not event_seen:
            future = await conn.fetchrow(
                """SELECT type, subject_id, prev FROM org_events
                   WHERE type IN ('assistant_joined','assistant_reassigned','assistant_promoted',
                                  'close_assistant','assistant_killed')
                     AND (new->>'pid'=$1 OR prev->>'assistant'=$1 OR prev->>'pid'=$1)
                     AND at > $2 ORDER BY at,id LIMIT 1""", pid, at)
            if future:
                if future["type"] == "assistant_reassigned":
                    member = (future["prev"] or {}).get("member_id") or future["subject_id"]
                elif future["type"] != "assistant_joined":
                    member = future["subject_id"]
            elif fact["member_id"] and fact["acting_as"] in ("assistant", "worker"):
                member = fact["member_id"]
        if member:
            members.add(member)
    return next(iter(members)) if len(members) == 1 else None


async def ingest_commits(pool, *, repo, ref, head, expected_head=None, commits=(), removed=(), finalize=True):
    """Hub-side immutable Git evidence; source attribution is never the lander.

    An explicit member trailer is evidence of attribution, not authorization.
    Without one, historical main incarnations and daemon assistant facts
    (adjusted by reassignment history) identify a session trailer. Ambiguous
    or unattributable commits stay uncredited.
    """
    from dispatch import org_db
    async with pool.acquire() as conn, conn.transaction():
        await conn.execute("SELECT pg_advisory_xact_lock(hashtext('cm_org_evidence'))")
        current = await conn.fetchval("SELECT head_sha FROM org_commit_cursors WHERE repo=$1 AND ref=$2", repo, ref)
        if current != expected_head:
            raise org_db._err(409, "cursor_conflict", "commit cursor moved; scan again", current_head=current)
        attributed, unattributed = 0, 0
        for c in commits:
            try:
                at = datetime.fromisoformat(c["authored_at"])
                if at.tzinfo is None:
                    raise ValueError("timezone required")
            except ValueError:
                raise org_db._err(422, "invalid_time", "authored_at must be an ISO timestamp with timezone") from None
            member = None
            session_member = await commit_session_member(conn, c["session_uid"], at) if c.get("session_uid") else None
            if c.get("member_id"):
                member = await conn.fetchval("SELECT id FROM members WHERE id=$1", c["member_id"])
                if session_member and session_member != member:
                    member = None  # Stale spawn env or conflicting trailers.
            elif c.get("session_uid"):
                member = session_member
            key = f"commit:{repo}:{c['sha']}"
            if member:
                await put(conn, key=key, role="author", member=member, kind="commit", at=at,
                          title=c["title"], weight=2,
                          ref={"type": "commit", "repo": repo, "sha": c["sha"], "branch": ref,
                               "paths": c["paths"], "session_uid": c.get("session_uid"),
                               "attribution": "member_trailer" if c.get("member_id") else "session_org_facts"})
                attributed += 1
            else:
                unattributed += 1
            await conn.execute(
                """INSERT INTO org_commit_pending (repo,ref,head,sha,source_key) VALUES ($1,$2,$3,$4,$5)
                   ON CONFLICT (repo,ref,head,sha) DO UPDATE SET removed=false""", repo, ref, head, c["sha"], key)
            if c.get("reverts"):
                await conn.execute("""INSERT INTO org_commit_reverts (source_key,target_key)
                    VALUES ($1,$2) ON CONFLICT DO NOTHING""", key, f"commit:{repo}:{c['reverts']}")
                originals = await conn.fetch(
                    """WITH RECURSIVE targets AS (
                         SELECT target_key,1 AS depth,ARRAY[source_key,target_key] AS path
                         FROM org_commit_reverts WHERE source_key=$1
                         UNION ALL
                         SELECT r.target_key,t.depth+1,t.path||r.target_key FROM targets t
                         JOIN org_commit_reverts r ON r.source_key=t.target_key
                         WHERE NOT r.target_key=ANY(t.path))
                       SELECT e.*,t.depth FROM targets t JOIN org_evidence e ON e.source_key=t.target_key
                       WHERE e.kind='commit'""", key)
                for original in originals:
                    direct = original["depth"] == 1
                    restoration = original["depth"] % 2 == 0
                    correction_key = f"commit_revert:{repo}:{c['sha']}"
                    if not direct:
                        correction_key += f":{original['source_key']}"
                    await put(conn, key=correction_key, role="author", member=original["member_id"],
                              kind="correction", at=at, title=original["title"], corrects=original["source_key"],
                              ref={"type": "commit_restore" if restoration else "commit_revert",
                                   "direct": direct, "repo": repo, "branch": ref, "head": head,
                                   "sha": c["sha"], "reverts": c["reverts"], "source_key": key})
        for sha in removed:
            originals = await conn.fetch(
                """SELECT e.* FROM org_evidence e JOIN org_commit_sources s ON s.source_key=e.source_key
                   WHERE s.repo=$1 AND s.ref=$2 AND s.sha=$3 AND e.kind='commit'""", repo, ref, sha)
            for e in originals:
                await put(conn, key=f"commit_removed:{repo}:{sha}:{head}", role="author", member=e["member_id"],
                          kind="correction", at=datetime.now(UTC), title=e["title"], corrects=e["source_key"],
                          ref={"type": "commit_removed", "repo": repo, "sha": sha, "branch": ref, "head": head})
            await conn.execute(
                """INSERT INTO org_commit_pending (repo,ref,head,sha,source_key,removed) VALUES ($1,$2,$3,$4,$5,true)
                   ON CONFLICT (repo,ref,head,sha) DO UPDATE SET removed=true""", repo, ref, head, sha, f"commit:{repo}:{sha}")
        if finalize:
            # Visibility changes atomically with the cursor. A losing or
            # interrupted multi-batch scan cannot publish partial history.
            await conn.execute(
                """INSERT INTO org_commit_sources (repo,ref,sha,source_key)
                   SELECT repo,ref,sha,source_key FROM org_commit_pending
                   WHERE repo=$1 AND ref=$2 AND head=$3 AND NOT removed
                   ON CONFLICT (repo,ref,sha) DO UPDATE SET active=true""", repo, ref, head)
            await conn.execute(
                """UPDATE org_commit_sources s SET active=false FROM org_commit_pending p
                   WHERE p.repo=$1 AND p.ref=$2 AND p.head=$3 AND p.removed
                     AND s.repo=p.repo AND s.ref=p.ref AND s.sha=p.sha""", repo, ref, head)
            await conn.execute(
                """INSERT INTO org_commit_cursors (repo,ref,head_sha) VALUES ($1,$2,$3)
                   ON CONFLICT (repo,ref) DO UPDATE SET head_sha=EXCLUDED.head_sha, updated_at=now()""", repo, ref, head)
            await conn.execute("INSERT INTO org_commit_scans (repo,ref,head) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING", repo, ref, head)
            await conn.execute(
                """DELETE FROM org_commit_pending WHERE repo=$1 AND ref=$2
                     AND (head=$3 OR created_at<now()-interval '7 days')""", repo, ref, head)
    return {"head": head if finalize else current, "attributed": attributed, "unattributed": unattributed}


async def ingest_event(conn, event):
    e = dict(event)
    after = e["new"] or {}
    # Touches, notes and other unrelated edits cannot emit evidence. Avoid
    # fetching item/title/owner history for the bulk of a catch-up backlog.
    if not (after.get("status") in ("done", "dropped") or after.get("reopened")
            or "owner" in after or "holder_roles" in after):
        return
    item = await conn.fetchrow(
        "SELECT i.*, b.slug FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=$1", e["item_id"])
    if not item:
        return
    before, after = e["prev"] or {}, e["new"] or {}
    # Legacy updates are deltas, so recover the last *recorded* owner.
    prior = await conn.fetchval(
        """SELECT new->'owner' FROM item_events WHERE item_id=$1 AND id<$2
           AND new ? 'owner' ORDER BY id DESC LIMIT 1""", item["id"], e["id"])
    owner_before = before.get("owner", prior)
    owner_after = after.get("owner", owner_before)
    title = await conn.fetchval(
        """SELECT new->>'title' FROM item_events WHERE item_id=$1 AND id<=$2
           AND new ? 'title' ORDER BY id DESC LIMIT 1""", item["id"], e["id"]) or item["title"]
    attrs = {h["pid"]: h.get("attribution") for h in e.get("holder_attributions") or []}
    recorded = {}
    roles = e.get("holder_roles") or after.get("holder_roles", before.get("holder_roles", []))
    for h in before.get("holder_roles", []) + roles:
        if h.get("member_id"):
            recorded[h["pid"]] = h["member_id"]
        if h.get("attribution"):
            attrs[h["pid"]] = h["attribution"]
    key = f"item_event:{e['id']}"
    ref = {"type": "item_event", "id": e["id"], "board": item["slug"], "n": item["number"]}
    closing = after.get("status") == "done"
    handing = "owner" in after and owner_before and owner_before != owner_after
    if closing or handing:
        owner = owner_before if handing else owner_after
        member = await member_at(conn, owner, e["created_at"], attrs.get(owner), recorded_member_id=recorded.get(owner))
        weight = 3.0 if closing else 0.0
        if closing and owner == e["actor_pid"] and e["created_at"] - item["created_at"] < timedelta(minutes=2):
            weight /= 2
        await put(conn, key=key, role="owner", member=member,
                  kind="item_closed" if closing else "item_handed_off", at=e["created_at"],
                  title=title, ref=ref, weight=weight,
                  board=item["board_id"], item=item["id"])
    if closing:
        for h in roles:
            if h.get("role") in ("reviewer", "approver"):
                member = await member_at(conn, h["pid"], e["created_at"], attrs.get(h["pid"]), recorded_member_id=recorded.get(h["pid"]))
                await put(conn, key=key, role=h["role"], member=member, kind="review",
                          at=e["created_at"], title=title, ref=ref, weight=2,
                          board=item["board_id"], item=item["id"])
    # Role acquisition/removal is evidence of a review hold, not authority.
    if "holder_roles" in after:
        old = {(h["pid"], h.get("role")) for h in before.get("holder_roles", [])}
        for h in after["holder_roles"]:
            if h.get("role") in ("reviewer", "approver") and (h["pid"], h["role"]) not in old:
                member = await member_at(conn, h["pid"], e["created_at"], attrs.get(h["pid"]), recorded_member_id=recorded.get(h["pid"]))
                await put(conn, key=key, role=h["role"], member=member, kind="review",
                          at=e["created_at"], title=title, ref=ref, weight=2,
                          board=item["board_id"], item=item["id"])
    if after.get("reopened") or after.get("status") == "dropped":
        originals = await conn.fetch(
            "SELECT DISTINCT source_key, member_id, attribution_role FROM org_evidence WHERE item_id=$1 AND kind='item_closed'",
            item["id"])
        for original in originals:
            await put(conn, key=f"{key}:corrects:{original['source_key']}",
                      role=original["attribution_role"], member=original["member_id"],
                      kind="correction", at=e["created_at"], title=item["title"], ref=ref,
                      board=item["board_id"], item=item["id"], corrects=original["source_key"])


PRODUCERS = ("items", "receipts", "epics", "holds")


async def refresh(conn, *, batch_size=2000):
    """One independently committed bounded batch for each producer."""
    return {p: await refresh_batch(conn, p, batch_size=batch_size) for p in PRODUCERS}


async def refresh_batch(conn, producer, *, batch_size=2000):
    """Evidence and queue acknowledgements commit together for this producer.

    Source triggers enqueue changes transactionally, including late lower IDs.
    A generation check keeps concurrent auxiliary updates queued for a rerun.
    """
    if not 1 <= batch_size <= 2000:
        raise ValueError("batch_size must be 1..2000")
    if producer not in PRODUCERS:
        raise ValueError("unknown evidence producer")
    async with conn.transaction():
        await conn.execute("SELECT pg_advisory_xact_lock(hashtext('cm_org_evidence'))")
        pending = await conn.fetch("""SELECT source_key,source_id,generation FROM org_evidence_pending
            WHERE producer=$1 ORDER BY source_id NULLS LAST,generation,source_key LIMIT $2""", producer, batch_size)
        if not pending:
            return 0
        keys = [r["source_key"] for r in pending]
        if producer in ("items", "receipts"):
            table = "item_events" if producer == "items" else "item_receipts"
            rows = await conn.fetch(
                f"SELECT * FROM {table} WHERE id=ANY($1::bigint[]) ORDER BY id",
                [r["source_id"] for r in pending])
            for row in rows:
                if producer == "items":
                    await ingest_event(conn, row)
                else:
                    attribution = await conn.fetchval(
                        """SELECT actor_attribution FROM item_events WHERE item_id=$1 AND actor_pid=$2
                           AND type='receipt_posted' AND created_at=$3 ORDER BY id DESC LIMIT 1""",
                        row["item_id"], row["poster_pid"], row["posted_at"])
                    member = await member_at(conn, row["poster_pid"], row["posted_at"], attribution)
                    item = await conn.fetchrow(
                        "SELECT i.title, i.number, b.slug FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id=$1", row["item_id"])
                    if item:
                        await put(conn, key=f"receipt:{row['id']}", role="reviewer", member=member,
                                  kind="receipt", at=row["posted_at"], title=item["title"],
                                  ref={"type": "receipt", "id": row["id"], "board": item["slug"], "n": item["number"]},
                                  weight=2, board=row["board_id"], item=row["item_id"])
            if rows:
                await conn.executemany("INSERT INTO org_evidence_ingested VALUES ($1,$2) ON CONFLICT DO NOTHING",
                                       [(producer, row["id"]) for row in rows])
                await conn.execute(
                    """INSERT INTO org_evidence_cursors VALUES ($1,$2)
                       ON CONFLICT (producer) DO UPDATE SET last_id=greatest(org_evidence_cursors.last_id, EXCLUDED.last_id)""", producer, rows[-1]["id"])
        elif producer == "epics":
            await ingest_epics(conn, keys)
        else:
            await ingest_holds(conn, keys)
        await conn.execute("""DELETE FROM org_evidence_pending p USING
            unnest($2::text[],$3::bigint[]) AS done(key,generation)
            WHERE p.producer=$1 AND p.source_key=done.key AND p.generation=done.generation""",
            producer, keys, [r["generation"] for r in pending])
    return len(pending)


async def ingest_epics(conn, keys):
    # Epics are keyed by id and attributed to their PoC, never their closer.
    epics = await conn.fetch(
            """SELECT g.*, b.slug,
                   coalesce(g.close_record->>'poc_member_id', p.new->>'poc_member_id') AS original_poc
               FROM groups g JOIN boards b ON b.id=g.board_id
               LEFT JOIN LATERAL (SELECT new FROM item_events e WHERE e.board_id=g.board_id
                   AND e.type='poc_set' AND e.new->>'team_id'=g.team_id::text
                   AND e.created_at<=g.closed_at ORDER BY e.id DESC LIMIT 1) p ON TRUE
               WHERE g.id=ANY($1::text[]::uuid[]) AND g.kind='epic' AND g.closed_at IS NOT NULL
                 AND coalesce(g.close_record->>'poc_member_id', p.new->>'poc_member_id') IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM org_evidence e WHERE e.source_key='epic:'||g.id::text)""", keys)
    for g in epics:
        await put(conn, key=f"epic:{g['id']}", role="poc", member=g["original_poc"],
                      kind="epic", at=g["closed_at"], title=g["name"], board=g["board_id"],
                      ref={"type": "epic", "id": str(g["id"]), "board": g["slug"], "outcome": g["epic_status"]})


async def ingest_holds(conn, source_keys):
    # Pre-S5 holds have a durable added_at but no historical role snapshot.
    holds = await conn.fetch(
            """SELECT h.*, i.title, i.number, i.board_id, b.slug FROM item_holders h
               JOIN items i ON i.id=h.item_id JOIN boards b ON b.id=i.board_id
               WHERE (h.item_id,h.pid) IN (SELECT (key::jsonb->>0)::bigint,key::jsonb->>1
                   FROM unnest($1::text[]) AS keys(key))
                 AND h.role IN ('reviewer','approver')""", source_keys)
    keys = [f"hold:{h['item_id']}:{h['pid']}:{h['added_at'].isoformat()}" for h in holds]
    existing = {(r["source_key"], r["attribution_role"], r["member_id"]) for r in await conn.fetch(
            "SELECT source_key,attribution_role,member_id FROM org_evidence WHERE source_key=ANY($1::text[])", keys)} if keys else set()
    for h, key, member in zip(holds, keys, await hold_members(conn, holds)):
        if (key, h["role"], member) in existing:
            continue
        await put(conn, key=key,
                      role=h["role"], member=member, kind="review", at=h["added_at"],
                      title=h["title"], board=h["board_id"], item=h["item_id"], weight=2,
                      ref={"type": "review_hold", "board": h["slug"], "n": h["number"], "pid": h["pid"]})


async def ingest_reports(conn, daemon_id, reports):
    """Daemon-only heartbeat facts, idempotent by session + report timestamp.

    These are private session evidence and are excluded from org discovery.
"""
    acked = []
    for r in reports:
        if not isinstance(r, dict) or not str(r.get("pid", "")).startswith(f"agent:{daemon_id}:"):
            continue
        at = r.get("reported_done_at")
        if not isinstance(at, (float, int)) or isinstance(at, bool):
            continue
        try:
            at = datetime.fromtimestamp(at, UTC)
        except (ValueError, OverflowError, OSError):
            continue
        member = await member_at(conn, r["pid"], at, {"member_id": r.get("member_id")})
        key = r.get("report_key")
        if member and isinstance(key, str) and len(key) <= 400 and isinstance(r.get("report_reason"), str):
            await put(conn, key=f"report_done:{r['pid']}:{key}", role="worker", member=member,
                      kind="report_done", at=at, title=r["report_reason"][:400],
                      ref={"type": "report_done", "pid": r["pid"], "at": at.isoformat()})
            acked.append(key)
    return acked


def evidence_row(row):
    r = dict(row)
    return {"source_key": r["source_key"], "role": r["attribution_role"], "kind": r["kind"],
            "at": r["occurred_at"].isoformat(), "title": untrusted(r["title"]), "ref": r["ref"],
            "weight": r["weight"], "effective_weight": 0 if r.get("corrected") or r.get("item_status") == "dropped" else r["weight"],
            "corrects": r["corrects"], "corrected": r.get("corrected", False)}


def current_commits(active, edges):
    """Resolve revert chains, including a revert of a revert, without recursion."""
    valid = {}
    for root in active:
        stack, visiting = [(root, False)], set()
        while stack:
            key, expanded = stack.pop()
            if key in valid:
                continue
            if key not in active:
                valid[key] = False
            elif expanded:
                valid[key] = not any(valid.get(child, False) for child in edges.get(key, ()))
                visiting.discard(key)
            elif key in visiting:
                valid.update({seen: False for seen in visiting})
            else:
                visiting.add(key)
                stack.append((key, True))
                stack.extend((child, False) for child in edges.get(key, ()) if child not in valid)
    return {key for key, value in valid.items() if value}


_EVIDENCE_SELECT = """SELECT e.*, i.status AS item_status, correction.corrected
    FROM org_evidence e LEFT JOIN items i ON i.id=e.item_id
    CROSS JOIN LATERAL (SELECT
        CASE WHEN e.kind='commit' THEN NOT org_evidence_commit_current(e.source_key)
             ELSE coalesce((SELECT true FROM org_evidence c WHERE c.corrects IS NOT NULL
                         AND c.corrects=e.source_key AND c.member_id=e.member_id LIMIT 1),false) END AS corrected
        OFFSET 0) correction
    WHERE e.member_id=ANY($1::text[]) AND (e.kind<>'report_done' OR e.member_id=ANY($2::text[]))
      AND (e.kind<>'commit' OR NOT correction.corrected OR coalesce((SELECT true FROM org_commit_sources s
          WHERE s.source_key=e.source_key LIMIT 1),false))
      AND (coalesce(e.ref->>'type','') NOT IN ('commit_revert','commit_restore','commit_removed') OR EXISTS(
          SELECT 1 FROM org_commit_scans s WHERE s.repo=e.ref->>'repo'
              AND s.ref=e.ref->>'branch' AND s.head=e.ref->>'head'))"""


async def evidence_for(conn, member_ids, *, reports_for=(), limit=200, public=False):
    """One public evidence projection shared by profiles and discovery.

    Discovery always leaves reports_for empty, including for Owner: private
    session summaries cannot influence its scores or derived output.
    """
    # Filter before LIMIT so a long run of corrected/dropped evidence cannot
    # hide older valid discovery documents. Fetch one sentinel for truncation.
    rows = await conn.fetch(f"""SELECT page.* FROM unnest($1::text[]) AS wanted(mid)
        CROSS JOIN LATERAL (
            SELECT * FROM ({_EVIDENCE_SELECT} AND e.member_id=wanted.mid) projected
            WHERE NOT $4::boolean OR (NOT corrected AND item_status IS DISTINCT FROM 'dropped' AND weight>0)
            ORDER BY occurred_at DESC,source_key DESC LIMIT $3
        ) page ORDER BY occurred_at DESC,source_key DESC""",
        list(member_ids), list(reports_for), limit, public)
    result = {mid: [] for mid in member_ids}
    for r in rows:
        result[r["member_id"]].append(dict(r))
    return result


async def history_summary(conn, member, reports_for, now):
    """Preserve all-history derived fields without returning historical refs."""
    return await conn.fetchrow(f"""WITH history AS MATERIALIZED (
            SELECT source_key,item_id,kind,occurred_at,title,weight,item_status,corrected,
                CASE WHEN kind='commit' THEN ref->>'repo' END AS repo,
                CASE WHEN kind='commit' THEN ref->>'branch' END AS branch
            FROM ({_EVIDENCE_SELECT}) projected),
        effective AS MATERIALIZED (SELECT * FROM history
            WHERE NOT corrected AND item_status IS DISTINCT FROM 'dropped'),
        weights AS (
            SELECT greatest(0,max(weight)) AS weight FROM effective WHERE kind<>'commit'
            GROUP BY item_id,CASE WHEN item_id IS NULL THEN source_key END,
                CASE WHEN kind IN ('review','receipt') THEN 'review' ELSE kind END
            UNION ALL
            SELECT least($4::float8,sum(weight)) FROM effective WHERE kind='commit'
            GROUP BY repo,branch
        )
        SELECT coalesce((SELECT sum(weight) FROM weights),0)::float8 AS expertise_score,
            ARRAY(SELECT title FROM history WHERE kind='report_done' AND occurred_at>$3
                ORDER BY occurred_at DESC,source_key DESC LIMIT 3) AS report_focus""",
        [member], list(reports_for), now-timedelta(days=7), COMMIT_REF_CAP)


async def tag_verifications(conn, member, reports_for, tags):
    """SQL prefilters a superset; Python owns lowercasing and word semantics.

    Valid tag tokens are ASCII. Their substrings must occur in an accepted
    ASCII title/path body. Any non-ASCII body is retained because Python
    lowercasing can expand or change its characters differently from SQL.
    Bound the source window before expanding paths, then inspect at most
    TAG_VERIFICATION_ROW_LIMIT newest candidates per tag within that window.
    This is deliberately conservative: an older match may remain unverified,
    but exhausting the budget can never produce a false verification.
    """
    import re
    results = {}
    requested = []
    for tag in tags:
        if tag in results:
            continue
        results[tag] = "unverified"
        tokens = sorted(set(re.findall(r"\w+", tag.lower())))
        if tokens:
            requested.append({"tag": tag, "tokens": tokens})
    if not requested:
        return results
    # MATERIALIZED and the inner LIMIT keep path expansion inside one shared
    # source window, even when the substring prefilter returns no candidates.
    # Only ASCII bodies are folded in SQL. A NULL search body retains every
    # non-ASCII row, so SQL case conversion never decides Unicode semantics.
    query = f"""WITH source_window AS MATERIALIZED (
            SELECT h.source_key,h.occurred_at,h.title,h.ref
            FROM ({_EVIDENCE_SELECT} AND e.member_id=$5::text) h
            WHERE h.weight>0 AND NOT h.corrected AND h.item_status IS DISTINCT FROM 'dropped'
            ORDER BY h.occurred_at DESC,h.source_key DESC LIMIT $6
        ), boundary AS MATERIALIZED (
            SELECT occurred_at,source_key FROM source_window
            ORDER BY occurred_at,source_key LIMIT 1
        ), status AS MATERIALIZED (
            SELECT CASE WHEN (SELECT count(*) FROM source_window)<$6 THEN false ELSE EXISTS (
                SELECT 1 FROM ({_EVIDENCE_SELECT} AND e.member_id=$5::text) h, boundary b
                WHERE h.weight>0 AND NOT h.corrected AND h.item_status IS DISTINCT FROM 'dropped'
                    AND (h.occurred_at,h.source_key)<(b.occurred_at,b.source_key) LIMIT 1
            ) END AS older_history
        ), requested AS MATERIALIZED (
            SELECT * FROM jsonb_to_recordset($3::jsonb) AS tags(tag text,tokens text[])
        ), matches AS MATERIALIZED (
            SELECT h.*,ARRAY(SELECT t.tag FROM requested t
                WHERE folded.ascii_body IS NULL OR NOT EXISTS (
                    SELECT 1 FROM unnest(t.tokens) AS terms(token)
                    WHERE strpos(folded.ascii_body,token)=0)) AS candidate_tags
            FROM source_window h CROSS JOIN LATERAL (
                SELECT h.title||' '||coalesce(
                    (SELECT string_agg(path,' ') FROM jsonb_array_elements_text(
                        CASE WHEN jsonb_typeof(h.ref->'paths')='array' THEN h.ref->'paths' ELSE '[]'::jsonb END
                    ) AS paths(path)), '') AS body OFFSET 0
            ) candidate
            CROSS JOIN LATERAL (
                SELECT CASE WHEN octet_length(candidate.body)<>char_length(candidate.body)
                    THEN NULL ELSE lower(candidate.body COLLATE "C") END AS ascii_body OFFSET 0
            ) folded
        )
        SELECT requested.tag,page.title,page.paths,page.is_candidate,status.older_history,
            page.more_in_window
        FROM requested CROSS JOIN status
        LEFT JOIN LATERAL (
            SELECT h.title,h.ref->'paths' AS paths,true AS is_candidate,
                (h.occurred_at,h.source_key)>(b.occurred_at,b.source_key) AS more_in_window
            FROM matches h CROSS JOIN boundary b
            WHERE requested.tag=ANY(h.candidate_tags)
            ORDER BY h.occurred_at DESC,h.source_key DESC LIMIT $4
        ) page ON true"""
    counts = defaultdict(int)
    async for row in conn.cursor(query, [member], list(reports_for), requested,
                                 TAG_VERIFICATION_ROW_LIMIT, member, TAG_VERIFICATION_SOURCE_LIMIT, prefetch=32):
        tag = row["tag"]
        if results[tag] == "verified":
            continue
        if row["older_history"]:
            results[tag] = "budget_exceeded"
        if not row["is_candidate"]:
            continue
        counts[tag] += 1
        # Eligibility was checked in SQL; only title and paths cross the wire.
        candidate = {"title": row["title"], "ref": {"paths": row["paths"]}, "weight": 1}
        if tag_verified(tag, [candidate]):
            results[tag] = "verified"
        elif counts[tag] == TAG_VERIFICATION_ROW_LIMIT and row["more_in_window"]:
            results[tag] = "budget_exceeded"
    return results


async def projection(conn, member, *, viewer_pid=None):
    mid = member["id"]
    profile = await conn.fetchval("SELECT profile FROM members WHERE id=$1", mid) or {}
    can_read_reports = viewer_pid == "owner"
    if viewer_pid and not can_read_reports:
        from dispatch import org_db
        # The open main incarnation wins over any stale assistant fact left
        # by promotion. Closed/promoted facts never authorize a read.
        viewer = await conn.fetchval("""SELECT i.member_id FROM incarnations i JOIN members m ON m.id=i.member_id
            WHERE i.pid=$1 AND i.role='main' AND i.ended_at IS NULL AND m.status='active'""", viewer_pid)
        if viewer:
            can_read_reports = viewer == mid or viewer in {m["id"] for m in await org_db._chain(conn, mid)}
        else:
            can_read_reports = bool(await conn.fetchval("""SELECT 1 FROM org_session_facts f
                JOIN members m ON m.id=f.member_id JOIN session_states s ON s.pid=f.pid
                WHERE f.pid=$1 AND f.member_id=$2 AND f.acting_as IN ('assistant','worker')
                  AND m.status='active' AND s.exited_at IS NULL AND s.state<>'exited'
                  AND NOT EXISTS(SELECT 1 FROM incarnations i WHERE i.pid=f.pid AND i.ended_at IS NULL)""", viewer_pid, mid))
    rows = (await evidence_for(conn, [mid], reports_for=[mid] if can_read_reports else []))[mid]
    evidence = [evidence_row(r) for r in rows[:200]]
    holds = await conn.fetch(
        """SELECT i.id, i.number, i.title, i.job, i.links, i.status, h.role, b.slug
             FROM item_holders h JOIN items i ON i.id=h.item_id JOIN boards b ON b.id=i.board_id
            WHERE i.closed_at IS NULL AND (h.member_id=$1 OR h.attribution->>'member_id'=$1
               OR h.pid IN (SELECT pid FROM incarnations WHERE member_id=$1 AND ended_at IS NULL)
               OR h.pid IN (SELECT pid FROM org_session_facts WHERE member_id=$1))
            ORDER BY i.updated_at DESC""", mid)
    current = [{"type": "item", "id": h["id"], "board": h["slug"], "n": h["number"],
                "title": untrusted(h["title"]), "job": untrusted(h["job"]), "role": h["role"],
                "status": h["status"]} for h in holds]
    epics = await conn.fetch(
        """SELECT g.id, g.name, b.slug FROM groups g JOIN boards b ON b.id=g.board_id
           JOIN initiatives t ON t.id=g.team_id WHERE t.lead_member_id=$1
           AND g.kind='epic' AND g.closed_at IS NULL""", mid)
    owns = [h for h in current if h["role"] == "owner"] + [
        {"type": "epic", "id": str(g["id"]), "board": g["slug"], "title": untrusted(g["name"])} for g in epics]
    teams = await conn.fetch("SELECT id, name FROM initiatives WHERE lead_member_id=$1 AND team_status='active'", mid)
    owns += [{"type": "team", "id": str(t["id"]), "title": untrusted(t["name"])} for t in teams]
    grants = await conn.fetch(
        """SELECT g.id, g.kind, g.gate, i.number, b.slug FROM item_grants g
           JOIN items i ON i.id=g.item_id JOIN boards b ON b.id=g.board_id
           WHERE g.revoked_at IS NULL AND g.grantor_pid IN
               (SELECT pid FROM incarnations WHERE member_id=$1) ORDER BY g.id DESC LIMIT 50""", mid)
    may_decide = [{"type": "gate_grant", "id": g["id"], "kind": g["kind"],
                   "gate": untrusted(g["gate"]), "board": g["slug"], "n": g["number"]} for g in grants]
    may_decide += [{**h, "authority_unverified": True} for h in current if h["role"] == "approver"]
    now = datetime.now(UTC)

    def value(field, days=None):
        entry = profile.get(field)
        if not isinstance(entry, dict):
            return entry
        if days:
            try:
                if now - datetime.fromisoformat(entry["set_at"]) > timedelta(days=days):
                    return None
            except (KeyError, ValueError):
                return None
        return entry.get("value")

    tags = value("ask_me_about") or []
    reports_for = [mid] if can_read_reports else []
    summary = await history_summary(conn, mid, reports_for, now)
    verifications = await tag_verifications(conn, mid, reports_for, tags)
    focus = value("focus_pinned") or [h["title"]["untrusted_text"] for h in owns[:3]]
    if not focus:
        focus = list(summary["report_focus"])
    workspaces = await conn.fetch("SELECT id, purpose FROM member_workspaces WHERE member_id=$1 AND state='ready'", mid)
    if not focus:
        focus = [w["purpose"] for w in workspaces if w["purpose"]][:3]
    mandate = profile.get("mandate") or {}
    try:
        stale = bool(mandate.get("value")) and now-datetime.fromisoformat(mandate["set_at"]) > timedelta(days=60)
    except (KeyError, ValueError, AttributeError):
        stale = bool(mandate)
    history = await conn.fetch("SELECT field, previous, authored, revision, created_at FROM profile_events WHERE member_id=$1 ORDER BY id DESC LIMIT 100", mid)
    # Tags only verify when actual evidence contains every token of the tag.
    complete = await ingestion_complete(conn)
    return {"focus": untrusted(focus), "focus_note": untrusted(value("focus_note", 7)),
            "authored": {k: authored_field(v) for k, v in profile.items()},
            "profile_history": [{"field": h["field"], "previous": authored_field(h["previous"]),
                                 "authored": authored_field(h["authored"]), "revision": h["revision"],
                                 "at": h["created_at"].isoformat()} for h in history],
            "mandate_stale": stale, "ask_me_about": [
                {"tag": untrusted(t), "verified": verifications[t] == "verified",
                 **({"verification": "budget_exceeded"} if verifications[t] == "budget_exceeded" else {})}
                for t in tags],
            "owns_now": owns, "doing_now": current,
            "worked_on": [r for r in evidence if r["kind"] not in ("review", "receipt")],
            "reviewed": [r for r in evidence if r["kind"] in ("review", "receipt")],
            "may_decide": may_decide, "expertise_score": summary["expertise_score"],
            "commit_cap_per_repo_ref": COMMIT_REF_CAP,
            "evidence": evidence, "evidence_complete": complete,
            "workspaces": [{"id": w["id"], "purpose": untrusted(w["purpose"])} for w in workspaces]}


async def ingestion_complete(conn):
    return not await conn.fetchval("SELECT EXISTS(SELECT 1 FROM org_evidence_pending LIMIT 1)")


def tag_verified(tag, rows):
    import re
    tokens = set(re.findall(r"\w+", tag.lower()))
    return bool(tokens) and any(tokens <= set(re.findall(r"\w+", " ".join([r["title"], *(r["ref"].get("paths") or [])]).lower())) and r["weight"] > 0
                                and not r.get("corrected") and r.get("item_status") != "dropped" for r in rows)
