"""S5 discovery inputs. Filter intent, scope and visibility before ranking.

The daemon matches these bounded documents with the messaging whole-word
index. Private report summaries and DMs never enter this projection.
"""

from __future__ import annotations

from collections import defaultdict

from dispatch import items_db, org_db, org_profiles

MEMBER_LIMIT = 200
EVIDENCE_PER_MEMBER = 200
DOCUMENT_LIMIT = 20000


def text(*parts):
    return " ".join(str(p) for p in parts if p)[:8192]


def why(type_, title, **ref):
    return {"type": type_, **ref, "title": (title or "")[:80]}


async def candidates(pool, actor, *, mode="who", intent="explain", scope="team", team=None, project=None, repo=None):
    if mode not in ("who", "directory", "owner_of") or intent not in ("explain", "owner", "approve") or scope not in ("team", "org"):
        raise org_db._err(422, "invalid_discovery", "invalid discovery mode, intent or scope")
    async with pool.acquire() as conn:
        await org_profiles.refresh(conn)
        members = await org_db._members(conn, "WHERE m.status IN ('active','vacant')")
        teams = await org_db._teams(conn, "WHERE i.team_status <> 'archived'")
        team_map = {t["id"]: t for t in teams}
        membership = defaultdict(set)
        for m in members:
            if m["primary_team_id"]:
                membership[m["id"]].add(m["primary_team_id"])
        for t in teams:
            if t["lead_member_id"]:
                membership[t["lead_member_id"]].add(t["id"])
            for m in t["members"]:
                membership[m["member_id"]].add(t["id"])
        selected_team = None
        if team:
            selected_team = str((await org_db._team_row(conn, team))["id"])
        if scope == "team":
            caller = await conn.fetchval("SELECT member_id FROM incarnations WHERE pid=$1 AND ended_at IS NULL", actor["pid"])
            if not caller:
                caller = await conn.fetchval("SELECT member_id FROM org_session_facts WHERE pid=$1", actor["pid"])
            caller_teams = membership.get(caller, set())
            if not caller_teams:
                return {"members": [], "documents": [], "teams": [],
                        "hint": "No current team; use scope='org' to search the organization.",
                        "coverage": {"truncated": False, "private_reports": "excluded", "rulings_available": False},
                        "commit_cap_per_repo_ref": org_profiles.COMMIT_REF_CAP}
            members = [m for m in members if membership[m["id"]] & caller_teams]
        if selected_team:
            members = [m for m in members if selected_team in membership[m["id"]]]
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
                 ORDER BY i.updated_at DESC""")
        held = defaultdict(list)
        for h in holds:
            if h["holder_member"]:
                held[h["holder_member"]].append(dict(h))
        projects = defaultdict(set)
        for h in holds:
            if h["holder_member"] and h["project"]:
                projects[h["holder_member"]].add(h["project"])
        for w in await conn.fetch("SELECT member_id, project FROM member_workspaces WHERE state='ready'"):
            projects[w["member_id"]].add(w["project"])
        team_projects = {str(r["id"]): r["project"] for r in await conn.fetch(
            "SELECT i.id, coalesce(i.coordinator_project,t.project) AS project FROM initiatives i LEFT JOIN tasks t ON t.id=i.coordinator_task_id")}
        if project:
            members = [m for m in members if project in projects[m["id"]] or any(team_projects.get(t) == project for t in membership[m["id"]])]
        truncated = len(members) > MEMBER_LIMIT
        members = members[:MEMBER_LIMIT]
        ids = [m["id"] for m in members]
        evidence = await org_profiles.evidence_for(conn, ids)
        profiles = {r["id"]: r["profile"] or {} for r in await conn.fetch("SELECT id,profile FROM members WHERE id=ANY($1::text[])", ids)}
        states = {r["pid"]: dict(r) for r in await conn.fetch("SELECT * FROM session_states WHERE pid=ANY($1::text[])", [m["main"]["pid"] for m in members if m["main"]])}
        epics = await conn.fetch("""SELECT g.*, b.slug FROM groups g JOIN boards b ON b.id=g.board_id
            WHERE g.kind='epic' AND g.closed_at IS NULL ORDER BY g.created_at DESC""")
        grants = await conn.fetch("""SELECT g.*, i.number, i.title, i.job, i.links, b.slug,
                coalesce(inc.member_id,f.member_id,CASE WHEN g.grantor_pid='owner' THEN 'mem_owner' END) AS grant_member
            FROM item_grants g JOIN items i ON i.id=g.item_id JOIN boards b ON b.id=g.board_id
            LEFT JOIN incarnations inc ON inc.pid=g.grantor_pid AND inc.started_at<=g.created_at
                AND (inc.ended_at IS NULL OR inc.ended_at>=g.created_at)
            LEFT JOIN org_session_facts f ON f.pid=g.grantor_pid
            WHERE g.revoked_at IS NULL ORDER BY g.id DESC""")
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
            rows.append({"member": mid, "handle": m["handle"], "title": m["title"], "mandate": m["mandate"],
                         "team": ({k: team_map[m["primary_team_id"]][k] for k in ("id", "slug", "name")} if m["primary_team_id"] in team_map else None),
                         "team_ids": sorted(membership[mid]), "main": main, "status": m["status"],
                         "availability": {"state": availability, "seen": live["seen"], "source": "api_heartbeat"},
                         "load": len({h["id"] for h in mine}), "host": state["host_label"] if state else None,
                         "deputy": None, "stand_in": m["stand_in"],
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
                    if g["grant_member"] == mid:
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
