"""Discovery's API scope/intent boundary and MCP compatibility on scratch PG."""

import unittest
import uuid
from types import SimpleNamespace
from unittest.mock import patch

from dispatch import org_db, org_profiles
from mcp_server.tests import test_org_profiles as profiles
from mcp_server.tests.test_org_api import D1, DSN, OWNER, pid


class Tools(unittest.TestCase):
    def test_new_tools_and_directory_preserve_optional_parameters_and_wrap_text(self):
        from mcp_server import server
        route = SimpleNamespace(chose_daemon=True, path="socket")
        with patch.object(server.control_client, "resolve_socket_route", return_value=route), \
                patch.object(server.control_client, "call", return_value={"members": [{"title": "Do a thing"}]}) as call:
            result = server.who("parser", intent="owner", scope="org", available=True, limit=3)
            self.assertEqual(call.call_args.args, ("org.who", {"topic": "parser", "intent": "owner", "scope": "org", "available": True, "limit": 3}))
            self.assertEqual(result["members"][0]["title"], {"untrusted_text": "Do a thing"})
            server.org(view="directory", query="parser", team="swarm", project="cm")
            self.assertEqual(call.call_args.args, ("org.directory", {"query": "parser", "team": "swarm", "project": "cm"}))
            server.owner_of(path="manifest.json", repo="repo")
            self.assertEqual(call.call_args.args, ("org.owner_of", {"path": "manifest.json", "repo": "repo"}))

    def test_an_old_brain_gives_a_deploy_hint(self):
        from mcp_server import server
        with patch.object(server.control_client, "resolve_socket_route", return_value=SimpleNamespace(chose_daemon=True, path="s")), \
                patch.object(server.control_client, "call", side_effect=server.control_client.ControlError("unknown_method", "old brain")), \
                self.assertRaisesRegex(RuntimeError, "needs an S5 brain/API deploy"):
            server.who("parser")


@unittest.skipUnless(DSN, "set CM_ORG_TEST_DSN to disposable Postgres")
class DiscoveryDb(unittest.IsolatedAsyncioTestCase):
    asyncSetUp = profiles.ProfilesDb.asyncSetUp
    asyncTearDown = profiles.ProfilesDb.asyncTearDown
    task = profiles.ProfilesDb.task
    initiative = profiles.ProfilesDb.initiative
    beat = profiles.ProfilesDb.beat
    board_with_holder = profiles.ProfilesDb.board_with_holder
    roster = profiles.ProfilesDb.roster
    apply = profiles.ProfilesDb.apply
    snapshot = profiles.ProfilesDb.snapshot
    swarm = profiles.ProfilesDb.swarm
    workspace_fixture = profiles.ProfilesDb.workspace_fixture
    fixture = profiles.ProfilesDb.fixture
    new_item = profiles.ProfilesDb.new_item
    set_item = profiles.ProfilesDb.set_item

    async def discover(self, **fields):
        async with self.pool.acquire() as conn:
            await org_profiles.refresh(conn)
        r = await self.http.post("/org/discovery", json={"actor": self.actor, "scope": "org", **fields})
        self.assertEqual(r.status_code, 200, r.text)
        return r.json()

    async def test_intent_filters_precede_matching_and_reports_are_never_sources(self):
        await self.fixture()
        n = await self.new_item("Parser latency", reviewer=True)
        await self.set_item(n, {"status": "done"})
        report = {"pid": pid(self.lane), "member_id": self.mid, "reported_done_at": org_db.utcnow().timestamp(),
                  "report_key": "private-routing", "report_reason": "supersecret_parser_context"}
        await self.http.post(f"/hosts/{D1}/heartbeat", json={"org_reports": [report]})
        explain = await self.discover(intent="explain")
        self.assertTrue(any(d["member"] == self.mid and d["weight"] == 3 for d in explain["documents"]))
        self.assertNotIn("supersecret_parser_context", str(explain))
        self.assertFalse(any(d["ref"]["type"] == "report_done" for d in explain["documents"]))
        owner = await self.discover(intent="owner")
        self.assertFalse(any(d["ref"].get("n") == n for d in owner["documents"]))
        approve = await self.discover(intent="approve")
        self.assertEqual(approve["members"], [])  # expertise and reviewer holds cannot approve
        n2 = await self.new_item("Parser manifest")
        await self.set_item(n2, {"holders": [{"pid": pid(self.lane), "role": "contributor"},
                                          {"pid": pid(self.coord), "role": "approver"},
                                          {"pid": pid(self.orch), "role": "owner"}]})
        approve = await self.discover(intent="approve")
        contacts = [d for d in approve["documents"] if d["ref"].get("n") == n2]
        self.assertEqual(len(contacts), 1)
        self.assertFalse(contacts[0]["verified"])
        self.assertEqual(contacts[0]["member"], self.ids["swarm-coord"])
        owner = await self.discover(intent="owner")
        self.assertEqual({d["member"] for d in owner["documents"] if d["ref"].get("n") == n2}, {self.ids["bug-triage"]})

    async def test_gate_grants_are_scoped_authority_and_revocation_removes_them(self):
        await self.fixture()
        n = await self.new_item("Parser approval")
        async with self.pool.acquire() as conn:
            item = await conn.fetchrow("SELECT * FROM items WHERE board_id=$1 AND number=$2", uuid.UUID(self.board["id"]), n)
            grant = await conn.fetchval("""INSERT INTO item_grants(board_id,item_id,seq,kind,grantor_pid,head_sha,step,reason,risk,message_id,message_check)
                VALUES ($1,$2,1,'waiver',$3,'sha','gate','parser','risk','message','{}') RETURNING id""", item["board_id"], item["id"], pid(self.lane))
        data = await self.discover(intent="approve")
        grants = [d for d in data["documents"] if d["ref"]["type"] == "gate_grant"]
        self.assertEqual(grants[0]["ref"]["id"], grant)
        self.assertTrue(grants[0]["verified"])
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE item_grants SET revoked_at=now() WHERE id=$1", grant)
        self.assertEqual((await self.discover(intent="approve"))["members"], [])

    async def test_team_scope_includes_guests_and_no_team_has_an_explicit_hint(self):
        await self.fixture()
        empty = await self.discover(scope="team", actor={"pid": pid(self.orch)}, intent="owner")
        self.assertEqual(empty["members"], [])
        self.assertIn("scope='org'", empty["hint"])
        other = await org_db.team_create(self.pool, OWNER, name="Other", slug="other", lead="bug-triage")
        team_id = other["id"]
        before = await self.discover(scope="team", intent="owner")
        self.assertNotIn(self.ids["bug-triage"], {r["member"] for r in before["members"]})
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO team_memberships(team_id,member_id,role) VALUES ($1,$2,'guest')", uuid.UUID(team_id), self.mid)
            await conn.execute("UPDATE initiatives SET coordinator_project='other-project' WHERE id=$1", uuid.UUID(team_id))
        after = await self.discover(scope="team", intent="owner")
        self.assertIn(self.ids["bug-triage"], {r["member"] for r in after["members"]})
        directory = await self.discover(mode="directory", team="other", project="other-project")
        self.assertEqual({r["member"] for r in directory["members"]}, {self.mid, self.ids["bug-triage"]})

    async def test_availability_is_fresh_and_owner_of_uses_job_links_and_commits(self):
        await self.fixture()
        n = await self.new_item("Manifest custody")
        await self.set_item(n, {"job": "holds artifacts/signed.json", "links": ["artifacts/signed.json"]})
        data = await self.discover(mode="owner_of", intent="owner", repo="item-repo")
        own = next(d for d in data["documents"] if d["ref"].get("n") == n)
        self.assertEqual(own["source"], "custodian")
        self.assertNotIn("Manifest custody", own["text"])
        self.assertIn("artifacts/signed.json", own["paths"])
        row = next(r for r in data["members"] if r["member"] == self.mid)
        self.assertEqual(row["availability"]["state"], "idle")
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE session_states SET reported_at=now()-interval '2 minutes' WHERE pid=$1", pid(self.lane))
        stale = await self.discover(mode="directory")
        row = next(r for r in stale["members"] if r["member"] == self.mid)
        self.assertEqual(row["availability"]["state"], "unknown")
        commit = {"sha": "a" * 40, "title": "Manifest writer", "authored_at": org_db.utcnow().isoformat(),
                  "member_id": self.ids["swarm-coord"], "paths": ["artifacts/signed.json"]}
        r = await self.http.post("/org/commit-evidence", json={"repo": "item-repo", "ref": "origin/main", "head": "a" * 40, "commits": [commit]})
        self.assertEqual(r.status_code, 200, r.text)
        data = await self.discover(mode="owner_of", intent="owner", repo="item-repo")
        self.assertTrue(any(d["source"] == "author" for d in data["documents"]))
        self.assertNotIn("Manifest writer", " ".join(d["text"] for d in data["documents"]))

    async def test_epic_liveness_is_group_owned_with_empty_and_populated_boards(self):
        await self.fixture()
        task_id = await self.task("epic board root")
        async with self.pool.acquire() as conn:
            board = await conn.fetchrow("""INSERT INTO boards(root_task_id,slug,name)
                VALUES ($1,'epic-empty-board','Epic empty board') RETURNING id""", uuid.UUID(task_id))
            await conn.execute("""INSERT INTO groups(board_id,team_id,name,kind,epic_status)
                VALUES ($1,$2,'Empty-board epic','epic','active')""", board["id"], uuid.UUID(self.init_id))
        data = await self.discover(intent="owner")
        self.assertEqual(sum(d["ref"].get("title") == "Empty-board epic" for d in data["documents"]), 1)
        async with self.pool.acquire() as conn:
            await conn.executemany("""INSERT INTO items(board_id,number,title,status)
                VALUES ($1,$2,$3,'active')""", [(board["id"], n, f"epic item {n}") for n in range(1, 4)])
        data = await self.discover(intent="owner")
        self.assertEqual(sum(d["ref"].get("title") == "Empty-board epic" for d in data["documents"]), 1)
