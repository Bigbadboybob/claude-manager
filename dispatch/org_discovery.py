"""S5 discovery inputs. Filter intent, scope and visibility before ranking.

The daemon matches these bounded documents with the messaging whole-word
index. Private report summaries and DMs never enter this projection.
"""

from __future__ import annotations

from collections import defaultdict

from dispatch import items_db, org_db, org_profiles

MEMBER_LIMIT = 200
MEMBER_SCAN_LIMIT = 1000
TEAM_SCAN_LIMIT = 500
HOLD_SCAN_LIMIT = 5000
EPIC_SCAN_LIMIT = 1000
GRANT_SCAN_LIMIT = 2000
EVIDENCE_PER_MEMBER = 200
DOCUMENT_LIMIT = 20000


def text(*parts):
    return " ".join(str(p) for p in parts if p)[:8192]


def why(type_, title, **ref):
    return {"type": type_, **ref, "title": (title or "")[:80]}


async def candidates(pool, actor, *, mode="who", intent="explain", scope="team", team=None, project=None, repo=None, successor_pids=()):
    if mode not in ("who", "directory", "owner_of") or intent not in ("explain", "owner", "approve") or scope not in ("team", "org"):
        raise org_db._err(422, "invalid_discovery", "invalid discovery mode, intent or scope")
    async with pool.acquire() as conn, conn.transaction(isolation="repeatable_read", readonly=True):
        # At the response caps, JIT compilation costs more than executing the
        # indexed reads (about 400ms on the caught-up scale fixture).
        await conn.execute("SET LOCAL jit=off")
        teams = await org_db._teams(conn, "WHERE i.team_status <> 'archived'", limit=TEAM_SCAN_LIMIT)
        team_map = {t["id"]: t for t in teams}
        selected_team = None
        if team:
            selected_team = str((await org_db._team_row(conn, team))["id"])
        caller = None
        caller_teams = set()
        if scope == "team":
            caller = await conn.fetchval("SELECT member_id FROM incarnations WHERE pid=$1 AND ended_at IS NULL", actor["pid"])
            if not caller:
                caller = await conn.fetchval("SELECT member_id FROM org_session_facts WHERE pid=$1", actor["pid"])
            primary = await conn.fetchval("SELECT primary_team_id FROM members WHERE id=$1", caller) if caller else None
            if primary and str(primary) in team_map:
                caller_teams.add(str(primary))
            caller_teams.update(tid for tid, t in team_map.items()
                                if t["lead_member_id"] == caller or any(m["member_id"] == caller for m in t["members"]))
            if not caller_teams:
                return {"members": [], "documents": [], "teams": [],
                        "hint": "No current team; use scope='org' to search the organization.",
                        "coverage": {"truncated": False, "private_reports": "excluded", "rulings_available": False},
                        "commit_cap_per_repo_ref": org_profiles.COMMIT_REF_CAP}
        team_filter = {selected_team} if selected_team else caller_teams
        successor_members = await org_db.participant_members(conn, successor_pids) if successor_pids else {}
        member_where = "WHERE m.status IN ('active','vacant')"
        member_args = []
        next_arg = 1
        if successor_members:
            member_where = "WHERE (m.status IN ('active','vacant') OR m.id=ANY($1::text[]))"
            member_args.append(sorted(set(successor_members.values())))
            next_arg += 1
        if team_filter:
            member_where += f" AND (m.primary_team_id = ANY(${next_arg}::uuid[]) OR EXISTS (SELECT 1 FROM team_memberships tm WHERE tm.member_id=m.id AND tm.team_id=ANY(${next_arg}::uuid[]) AND tm.until IS NULL) OR EXISTS (SELECT 1 FROM initiatives ti WHERE ti.id=ANY(${next_arg}::uuid[]) AND ti.lead_member_id=m.id))"
            member_args.append(list(team_filter))
            next_arg += 1
        if project:
            team_project = (f" OR EXISTS (SELECT 1 FROM initiatives ti WHERE ti.id=ANY(${next_arg - 1}::uuid[]) AND ti.coordinator_project=${next_arg} AND (ti.lead_member_id=m.id OR EXISTS (SELECT 1 FROM team_memberships tpm WHERE tpm.team_id=ti.id AND tpm.member_id=m.id AND tpm.until IS NULL)))" if team_filter else "")
            member_where += f" AND (EXISTS (SELECT 1 FROM member_workspaces mw WHERE mw.member_id=m.id AND mw.project=${next_arg} AND mw.state='ready') OR EXISTS (SELECT 1 FROM item_holders ph JOIN items pi ON pi.id=ph.item_id WHERE (ph.member_id=m.id OR ph.attribution->>'member_id'=m.id OR ph.pid IN (SELECT ii.pid FROM incarnations ii WHERE ii.member_id=m.id AND ii.ended_at IS NULL) OR ph.pid IN (SELECT ff.pid FROM org_session_facts ff WHERE ff.member_id=m.id)) AND (coalesce(pi.job,'') ILIKE '%'||${next_arg}||'%' OR pi.links::text ILIKE '%'||${next_arg}||'%')) OR EXISTS (SELECT 1 FROM initiatives ti WHERE ti.id=m.primary_team_id AND ti.coordinator_project=${next_arg}){team_project})"
            member_args.append(project)
        members = await org_db._members(conn, member_where, *member_args, limit=MEMBER_SCAN_LIMIT)
        if scope == "team" and selected_team and selected_team not in caller_teams:
            members = []
        membership = defaultdict(set)
        for m in members:
            if m["primary_team_id"]:
                membership[m["id"]].add(str(m["primary_team_id"]))
        for t in teams:
            if t["lead_member_id"]:
                membership[t["lead_member_id"]].add(t["id"])
            for tm in t["members"]:
                membership[tm["member_id"]].add(t["id"])
        holds = await conn.fetch(
            """SELECT h.*, coalesce(h.member_id, inc.member_id, f.member_id,
                       h.attribution->>'member_id', CASE WHEN h.pid='owner' THEN 'mem_owner' END) AS holder_member,
                       i.id, i.number, i.title, i.job, i.links, i.description, i.status, b.slug,
                       coalesce(t.project,rt.project,bt.project,bi.coordinator_project) AS project,
                       coalesce(t.repo_url,rt.repo_url,bt.repo_url) AS repo
                  FROM item_holders h JOIN items i ON i.id=h.item_id JOIN boards b ON b.id=i.board_id
                  LEFT JOIN incarnations inc ON inc.pid=h.pid AND inc.ended_at IS NULL AND inc.role='main'
                  LEFT JOIN org_session_facts f ON f.pid=h.pid
                  LEFT JOIN tasks t ON t.id=i.task_id LEFT JOIN tasks rt ON rt.id=b.root_task_id
                  LEFT JOIN initiatives bi ON bi.id=b.initiative_id LEFT JOIN tasks bt ON bt.id=bi.coordinator_task_id
                 WHERE i.closed_at IS NULL AND i.archived_at IS NULL AND i.link_archived_at IS NULL
                   AND i.status NOT IN ('done','dropped')
                 ORDER BY i.updated_at DESC LIMIT $1""", HOLD_SCAN_LIMIT)
        held = defaultdict(list)
        for h in holds:
            if h["holder_member"]:
                held[h["holder_member"]].append(dict(h))
        projects = defaultdict(set)
        for h in holds:
            if h["holder_member"] and h["project"]:
                projects[h["holder_member"]].add(h["project"])
        candidate_ids = [m["id"] for m in members]
        for w in await conn.fetch("SELECT member_id, project FROM member_workspaces WHERE state='ready' AND member_id=ANY($1::text[])", candidate_ids):
            projects[w["member_id"]].add(w["project"])
        candidate_teams = sorted({team_id for mid in candidate_ids for team_id in membership[mid]})
        team_projects = {str(r["id"]): r["project"] for r in await conn.fetch(
            "SELECT i.id, coalesce(i.coordinator_project,t.project) AS project FROM initiatives i LEFT JOIN tasks t ON t.id=i.coordinator_task_id WHERE i.id=ANY($1::uuid[])", candidate_teams)}
        if project:
            members = [m for m in members if project in projects[m["id"]] or any(team_projects.get(t) == project for t in membership[m["id"]])]
        truncated = len(members) > MEMBER_LIMIT
        members = members[:MEMBER_LIMIT]
        ids = [m["id"] for m in members]
        evidence = await org_profiles.evidence_for(conn, ids, limit=EVIDENCE_PER_MEMBER+1, public=True)
        profiles = {r["id"]: r["profile"] or {} for r in await conn.fetch("SELECT id,profile FROM members WHERE id=ANY($1::text[])", ids)}
        states = {r["pid"]: dict(r) for r in await conn.fetch("SELECT * FROM session_states WHERE pid=ANY($1::text[])", [m["main"]["pid"] for m in members if m["main"]])}
        epics = await conn.fetch("""SELECT g.*, b.slug FROM groups g JOIN boards b ON b.id=g.board_id
            WHERE g.kind='epic' AND g.closed_at IS NULL
            ORDER BY g.created_at DESC LIMIT $1""", EPIC_SCAN_LIMIT)
        grants = await conn.fetch("""SELECT g.*, i.number, i.title, i.job, i.links, b.slug
            FROM item_grants g JOIN items i ON i.id=g.item_id JOIN boards b ON b.id=g.board_id
            WHERE g.revoked_at IS NULL AND i.status NOT IN ('done','dropped')
            ORDER BY g.id DESC LIMIT $1""", GRANT_SCAN_LIMIT) if mode == "who" and intent == "approve" else []
        grant_pids = [(g["grantor_pid"], g["created_at"]) for g in grants]
        grant_members = dict(zip((g["id"] for g in grants), await org_profiles.members_at_times(conn, grant_pids)))
        docs, rows = [], []
        def add(mid, body, weight, ref, bucket, *, paths=(), source_repo=None, source="evidence", verified=True):
            if repo and source_repo != repo:
                return
            docs.append({"member": mid, "text": body, "weight": weight, "ref": ref, "bucket": bucket,
                         "paths": list(paths), "repo": source_repo, "source": source, "verified": verified})
        now = org_db.utcnow()
        for m in members:
            mid = m["id"]
            mine = held[mid]
            main = m["main"]
            state = states.get(main["pid"]) if main else None
            live = items_db.holder_state(state, now)
            availability = live["state"] if main else "vacant"
            if m["status"] == "vacant":
                availability = "vacant"
            elif live.get("reported_done"):
                availability = "reported"
            deputy = None
            deputy_source = None
            if availability == "vacant" and m.get("stand_in"):
                deputy, deputy_source = m["stand_in"], "stand_in"
            elif availability not in ("idle", "awaiting_input", "working", "reported") and m.get("manager_member_id"):
                deputy, deputy_source = m["manager_member_id"], "manager"
            rows.append({"member": mid, "handle": m["handle"], "title": m["title"], "mandate": m["mandate"],
                         "participants": [{"pid": p} for p, member in successor_members.items() if member == mid],
                         "team": ({k: team_map[m["primary_team_id"]][k] for k in ("id", "slug", "name")} if m["primary_team_id"] in team_map else None),
                         "team_ids": sorted(membership[mid]), "main": main, "status": m["status"],
                         "availability": {"state": availability, "seen": live["seen"], "source": "api_heartbeat"},
                         "load": len({h["id"] for h in mine}), "host": state["host_label"] if state else None,
                         "deputy": deputy, "deputy_source": deputy_source, "stand_in": m["stand_in"],
                         "doing_now": [{"board": h["slug"], "n": h["number"], "title": h["title"], "role": h["role"]} for h in mine[:3]],
                         "focus": org_db._profile_value(profiles[mid], "focus_pinned") or [h["title"] for h in mine if h["role"] == "owner"][:3]})
            if mode == "directory":
                add(mid, text(m["handle"], m["title"], m["mandate"], org_db._profile_value(profiles[mid], "focus_pinned"),
                              *(org_db._profile_value(profiles[mid], "ask_me_about") or [])),
                    0, why("profile", m["title"], member=mid), f"profile:{mid}")
            if (mode == "who" and intent == "explain") or mode == "directory" or mode == "owner_of":
                public = [e for e in evidence[mid] if not e["corrected"] and e["item_status"] != "dropped" and e["weight"] > 0]
                truncated |= len(public) > EVIDENCE_PER_MEMBER
                for e in public[:EVIDENCE_PER_MEMBER]:
                    if mode == "owner_of" and e["kind"] != "commit":
                        continue
                    er = e["ref"]
                    category = "review" if e["kind"] in ("review", "receipt") else e["kind"]
                    bucket = (f"commit:{er['repo']}:{er['branch']}" if e["kind"] == "commit" else f"item:{e['item_id'] or e['source_key']}:{category}")
                    body = text(*(er.get("paths") or [])) if mode == "owner_of" else text(e["title"], *(er.get("paths") or []))
                    add(mid, body, e["weight"],
                        {**er, "title": e["title"][:80]}, bucket, paths=er.get("paths") or [],
                        source_repo=er.get("repo"), source="author" if e["kind"] == "commit" else "evidence")
            if mode == "who" and intent == "explain":
                for tag in org_db._profile_value(profiles[mid], "ask_me_about") or []:
                    add(mid, tag, 0, why("profile_tag", tag, member=mid), f"tag:{tag}", source="tag", verified=False)
            if mode in ("directory", "owner_of") or intent in ("owner", "approve"):
                for h in mine:
                    eligible = mode == "directory" or (h["role"] == "owner" and (mode == "owner_of" or intent == "owner")) or (intent == "approve" and h["role"] == "approver")
                    if eligible:
                        body = text(h["job"], *(h["links"] or [])) if mode == "owner_of" else text(h["title"], h["job"], *(h["links"] or []), h["description"])
                        add(mid, body, 1,
                            why("item", h["title"], board=h["slug"], n=h["number"], role=h["role"]), f"hold:{h['id']}",
                            paths=[*(h["links"] or []), h["job"] or ""], source_repo=h["repo"],
                            source="custodian" if h["role"] == "owner" else "approver", verified=h["role"] != "approver")
            if mode == "who" and intent == "approve":
                for g in grants:
                    if grant_members.get(g["id"]) == mid:
                        add(mid, text(g["title"], g["job"], g["reason"], g["gate"]), 1,
                            why("gate_grant", g["title"], id=g["id"], board=g["slug"], n=g["number"], gate=g["gate"], kind=g["kind"]), f"grant:{g['id']}")
            if mode == "who" and intent == "owner":
                for t in teams:
                    if t["lead_member_id"] == mid:
                        add(mid, text(t["name"], t["charter"]), 1, why("team", t["name"], id=t["id"]), f"team:{t['id']}")
                        for e in epics:
                            if str(e["team_id"]) == t["id"]:
                                add(mid, text(e["name"], e["goal"], e["description"]), 1,
                                    why("epic", e["name"], id=str(e["id"]), board=e["slug"]), f"epic:{e['id']}")
        truncated |= len(docs) > DOCUMENT_LIMIT
        docs = docs[:DOCUMENT_LIMIT]
        eligible = {d["member"] for d in docs}
        if mode != "directory":
            rows = [r for r in rows if r["member"] in eligible]
        rows_ids = {r["member"] for r in rows}
        return {"members": rows, "documents": [d for d in docs if d["member"] in rows_ids],
                "teams": [{"team": t["id"], "name": t["name"], "lead": t["lead_member_id"],
                           "members": [mid for mid in ids if t["id"] in membership[mid]],
                           "epics": [why("epic", e["name"], id=str(e["id"]), board=e["slug"]) for e in epics if str(e["team_id"]) == t["id"]]} for t in teams],
                "coverage": {"truncated": truncated, "evidence_complete": await org_profiles.ingestion_complete(conn),
                             "private_reports": "excluded", "rulings_available": False},
                "commit_cap_per_repo_ref": org_profiles.COMMIT_REF_CAP}
