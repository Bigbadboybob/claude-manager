import json
import os
import tempfile
import time
import unittest
from pathlib import Path

from mcp_server.native_codex import Relay
from mcp_server.codex_state import error_kind
from mcp_server.notifications import Queue


class Review151RegressionTests(unittest.TestCase):
    def test_successful_operator_driven_turn_releases_quota_park(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.observe({"result": {"turn": {"id": "turn-failed", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "turn-failed", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}}})
            self.assertTrue(relay.quota_parked())
            # A real frontend/operator turn starts on the same selected thread
            # after the quota failure and subsequently completes successfully.
            relay.observe({"result": {"turn": {"id": "manual-turn", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "manual-turn", "status": "completed"}}})
            self.assertEqual(relay.state.threads["thread-a"].completed_id, "manual-turn")
            self.assertFalse(relay.quota_parked(), "successful operator turn left automatic wakes permanently held")

    def test_background_completion_does_not_erase_allowed_reconciliation(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.observe({"result": {"turn": {"id": "turn-failed", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "turn-failed", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}}})
            park_path = queue.path / "codex-park"
            park = json.loads(park_path.read_text())
            park["allowed_event"] = "ready-1"
            park_path.write_text(json.dumps(park))
            relay.observe({"method": "turn/completed", "params": {"threadId": "background-thread", "turn": {
                "id": "background-turn", "status": "completed"}}})
            self.assertEqual(json.loads(park_path.read_text()).get("allowed_event"), "ready-1", "background turn erased the foreground recovery claim")

    def test_server_overloaded_wrapper_does_not_turn_policy_errors_into_capacity_recovery(self):
        for text, expected in (
            ("The request was flagged for possible cybersecurity risk", "cyber_policy"),
            ("unauthorized", "auth"),
            ("requires parallel_tool_calls to be false", "invalid_request"),
        ):
            with self.subTest(text=text):
                self.assertEqual(error_kind({"codexErrorInfo": "serverOverloaded", "message": text}), expected)

    def test_many_old_completed_receipts_do_not_block_all_future_reconciliation(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            failure_at = time.time() - 10
            bucket = queue.path.parent.parent / "input-deliveries" / queue.path.name / "completed" / str(int(failure_at // 86400))
            bucket.mkdir(parents=True)
            for i in range(257):
                p = bucket / f"{i}.json"
                p.write_text(json.dumps({"id": str(i), "status": "written"}))
                os.utime(p, (failure_at - 60, failure_at - 60))
            self.assertTrue(relay.reconcile_input_safe(failure_at), "old completed receipts prevent reconciliation forever")

    def test_receipt_scan_resumes_and_restarts_if_a_new_receipt_appears(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            failure_at = time.time() - 9 * 86400
            bucket = queue.path.parent.parent / "input-deliveries" / queue.path.name / "completed" / str(int(failure_at // 86400))
            bucket.mkdir(parents=True)
            for i in range(1100):
                path = bucket / f"{i}.json"
                path.write_text("{}")
                os.utime(path, (failure_at - 60, failure_at - 60))
            self.assertFalse(relay.reconcile_input_safe(failure_at))  # bounded first page
            recent = bucket / "recent.json"
            recent.write_text("{}")
            self.assertFalse(relay.reconcile_input_safe(failure_at))  # mutation invalidates cursor
            self.assertFalse(any(relay.reconcile_input_safe(failure_at) for _ in range(6)))
            recent.unlink()
            for _ in range(6):
                if relay.reconcile_input_safe(failure_at):
                    break
            else:
                self.fail("bounded scan failed to complete after old receipts")

    def test_pre_failure_bucket_may_contain_a_later_completed_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            failure_at = time.time() - 10
            bucket = queue.path.parent.parent / "input-deliveries" / queue.path.name / "completed" / str(int(failure_at // 86400) - 1)
            bucket.mkdir(parents=True)
            (bucket / "recent.json").write_text("{}")
            self.assertFalse(relay.reconcile_input_safe(failure_at))
            self.assertFalse(relay.reconcile_input_safe(failure_at))

    def test_input_watermark_fences_even_after_receipt_pruning(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            base = queue.path.parent.parent / "input-deliveries" / queue.path.name
            base.mkdir(parents=True)
            failure_at = time.time() - 9 * 86400
            (base / "last-input.json").write_text(json.dumps({
                "version": 1, "session_uid": "fixture", "at": failure_at + 1}))
            self.assertFalse(relay.reconcile_input_safe(failure_at))
            (base / "last-input.json").write_text(json.dumps({
                "version": 1, "session_uid": "fixture", "at": failure_at - 1}))
            self.assertTrue(relay.reconcile_input_safe(failure_at))

    def test_duplicate_failed_turn_preserves_reconciliation_claim(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.observe({"result": {"turn": {"id": "turn-failed", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            failure = {"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "turn-failed", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}}}
            relay.observe(failure)
            park_path = queue.path / "codex-park"
            park = json.loads(park_path.read_text())
            park["allowed_event"] = "ready-1"
            park_path.write_text(json.dumps(park))
            relay.observe(failure)
            self.assertEqual(json.loads(park_path.read_text())["allowed_event"], "ready-1")

    def test_uncorrelated_success_cannot_clear_park_or_rewind_new_turn(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.observe({"result": {"turn": {"id": "turn-failed", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            failure = {"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "turn-failed", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}}}
            relay.observe(failure)
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "unrelated", "status": "completed"}}})
            self.assertTrue(relay.quota_parked())
            relay.observe({"result": {"turn": {"id": "new-turn", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "unrelated", "status": "completed"}}})
            self.assertEqual(relay.state.threads["thread-a"].turn_id, "new-turn")
            self.assertTrue(relay.quota_parked())
