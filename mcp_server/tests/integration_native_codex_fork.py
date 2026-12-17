"""Opt-in real-client regression. Disposable HOME, isolated loopback model only."""

import asyncio
import json
import os
from pathlib import Path
import sys
import tempfile

REPO = Path(__file__).resolve().parents[2]
sys.path[:0] = [
    str(REPO),
    str(REPO / "doc/messaging/research/native-delivery-2026-09-07/codex"),
]
temp = tempfile.TemporaryDirectory(prefix="cm-fork-test-")
os.environ["CM_CODEX_RESEARCH_ROOT"] = temp.name
from harness import Mock, config, make_env
import tui_fixture as tf
from mcp_server.notifications import Queue
from mcp_server.tests.test_native_notifications import eventually


async def main():
    case = "fork"
    env, parent = make_env(case)
    dest = parent.with_name("other worktree")
    dest.mkdir()
    home = Path(env["HOME"])
    (home / ".cm").mkdir()
    (home / ".cm/codex-permissions.json").write_text('{"mode":"full-access-no-review"}')
    env["CM_CODEX_BIN"] = os.environ["CM_CODEX_BIN"]
    mock = await Mock(case).start()
    config(env, parent, mock.port, f'[projects."{dest}"]\ntrust_level = "trusted"\n')
    tf.BIN = sys.executable

    async def answer(req, data, n):
        payload = json.dumps(data.get("input", []))
        text = next((f"REPLY_{k}" for k in ("CHILD", "SECOND", "FIRST")
                     if f"PROMPT_{k}" in payload), "AUX")
        return await mock.reply(req, text)

    mock.handler = answer

    async def start(uid, work, source=None):
        args = ["--no-alt-screen", "-m", "gpt-6.3-astra", "-c", 'model_reasoning_effort="xhigh"']
        if source:
            args = ["fork", *args, source]
        launcher = (
            str(REPO / "mcp_server/native_codex.py"), "--session-uid", uid,
            "--cm-env", json.dumps({"CM_DAEMON_SOCKET": str(work / "absent.sock")}),
            "--", *args,
        )
        return await tf.TUI(case, env, work, args=launcher).start()

    def transport(uid):
        path = Queue(uid, home / ".cm").path / "transport.json"
        return json.loads(path.read_text()) if path.exists() else {}

    async def turn(tui, name):
        await tui.send("PROMPT_" + name)
        await tui.send("\r")
        await tui.wait_text("REPLY_" + name, 20)
        await asyncio.sleep(0.6)

    source = child = None
    try:
        source = await start("ts-source", parent)
        await eventually(lambda: transport("ts-source").get("status") == "ready", 20)
        await turn(source, "FIRST")
        await turn(source, "SECOND")
        before = transport("ts-source")
        rollout = Path(before["transcript_path"])
        boundary = rollout.stat().st_size
        original = rollout.read_bytes()
        assert b"REPLY_FIRST" in original and b"REPLY_SECOND" in original
        child = await start("ts-child", dest, before["thread_id"])
        await eventually(lambda: transport("ts-child").get("status") == "ready"
                         or child.p.returncode is not None, 30)
        after = transport("ts-child")
        if after.get("status") != "ready":
            raise RuntimeError("fork failed " + child.visible().strip()[-800:])
        assert after["thread_id"] != before["thread_id"]
        lines = [json.loads(line) for line in Path(after["transcript_path"]).read_text().splitlines()]
        meta = lines[0]["payload"]
        assert meta["id"] == after["thread_id"]
        assert meta["forked_from_id"] == before["thread_id"]
        assert meta["cwd"] == str(dest)
        assert meta["history_base"]["thread_id"] == before["thread_id"]
        assert meta["history_base"]["end_byte_offset"] == boundary
        assert not any(x["payload"].get("type") == "task_started" for x in lines)
        settings = [x["payload"]["thread_settings"] for x in lines
                    if x["payload"].get("type") == "thread_settings_applied"][-1]
        assert settings["runtime_workspace_roots"] == [str(dest)]
        assert (settings["model"], settings["reasoning_effort"]) == ("gpt-6.3-astra", "xhigh")
        assert settings["approval_policy"] == "never"
        assert settings["permission_profile"]["type"] == "disabled"
        await child.wait_text("REPLY_SECOND", 20)
        await turn(child, "CHILD")
        assert any(all(k in json.dumps(r["body"]) for k in (
            "PROMPT_FIRST", "REPLY_FIRST", "PROMPT_SECOND", "REPLY_SECOND", "PROMPT_CHILD",
        )) for r in mock.requests)
        assert rollout.read_bytes() == original and source.p.returncode is None
        assert len(list((home / ".codex/sessions").rglob("rollout-*.jsonl"))) == 2
        print("PASS real cross-directory fork, two full turns, child-only continuation, unchanged source")
    finally:
        if child:
            await child.close()
        if source:
            await source.close()
        await mock.close()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    finally:
        temp.cleanup()
