"""Complete placement/holder/admin facts for the daemon's fail-static auth cache."""

from dispatch import items_db


async def snapshot(pool):
    # One repeatable-read transaction prevents a half placement/holder change
    # from replacing the last complete cache. No mutations or task-tree lookup.
    async with pool.acquire() as conn:
        async with conn.transaction(isolation="repeatable_read", readonly=True):
            members = {r["pid"]: r["member_id"] for r in await conn.fetch(
                """SELECT pid, member_id FROM org_session_facts
                    WHERE acting_as IN ('assistant', 'worker') AND member_id IS NOT NULL""")}
            members.update({r["pid"]: r["member_id"] for r in await conn.fetch(
                "SELECT pid, member_id FROM incarnations WHERE role = 'main' AND ended_at IS NULL")})
            boards = {}
            now = items_db.utcnow()
            for row in await conn.fetch("""SELECT id, slug, orchestrator_pid, steward_pid,
                    initiative_id, root_task_id FROM boards b
                WHERE EXISTS (SELECT 1 FROM items i WHERE i.board_id=b.id
                    AND i.task_id IS NOT NULL AND i.link_archived_at IS NULL)
                ORDER BY id"""):
                board = items_db._str_ids(dict(row))
                orch = await items_db._orchestrator(conn, board, now)
                pids = sorted({p for p in (board.get("steward_pid"),
                                          orch["pid"] if orch else None) if p})
                boards[board["id"]] = {"board": board["slug"], "admin_pids": pids,
                    "admin_members": sorted({members[p] for p in pids if p in members})}
            rows = await conn.fetch(
                """SELECT i.id, i.task_id, i.board_id, i.number,
                          h.pid, h.member_id, h.role
                     FROM items i LEFT JOIN item_holders h ON h.item_id = i.id
                    WHERE i.task_id IS NOT NULL AND i.link_archived_at IS NULL
                    ORDER BY i.id, h.pid""")
            items = {}
            for row in rows:
                item = items.setdefault(row["id"], {
                    "id": row["id"], "task_id": str(row["task_id"]), "n": row["number"],
                    **boards[str(row["board_id"])], "holders": [],
                })
                if row["pid"]:
                    # S6's persisted member key wins; pre-S6 pid holds resolve
                    # through confirmed main/assistant facts, never task ancestry.
                    item["holders"].append({"pid": row["pid"],
                        "member_id": row["member_id"] or members.get(row["pid"]),
                        "role": row["role"]})
            return {"schema": 1, "items": list(items.values())}
