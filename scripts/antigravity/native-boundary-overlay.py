#!/usr/bin/env python3
"""Create an isolated MCP copy with a fault gate for the scratch wake test.

Never point this at a deployed installation. The returned server path is used
only by offline-smoke.cjs in a fake-model scratch HOME.
"""
from pathlib import Path
import shutil
import sys

source = Path(sys.argv[1]).resolve()
target = Path(sys.argv[2]).resolve()
if target.exists() or source == target or not (source / "mcp_server/native_antigravity.py").is_file():
    raise SystemExit("provide a source checkout and a new scratch overlay directory")
target.mkdir(parents=True)
for name in ("mcp_server", "cli"):
    shutil.copytree(source / name, target / name, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
path = target / "mcp_server/native_antigravity.py"
s = path.read_text()
s = s.replace("import os\n", "import os\nfrom pathlib import Path\n", 1)
s = s.replace("import os\n", "import os\nimport signal\n", 1)
needle = '    async def observed(self, event):\n'
replacement = needle + '''        # Test-only: retain uncertainty even if the fake transcript shows the
        # marker, so the test can verify that the queue never submits it again.
        if event.get("marker") == "[cm-native-boundary]":
            return False
'''
assert s.count(needle) == 1
s = s.replace(needle, replacement, 1)
needle = '        pid, start = binding["root_pid"], binding["root_start"]\n'
replacement = '''        # Test-only gate: this event's agentapi acknowledgement is held
        # across the scratch brain restart after the authenticated route.
        fixture = event.get("marker") == "[cm-native-boundary]"
        gate = Path(os.environ["AGY_SMOKE_EVIDENCE"]) if fixture else None
''' + needle
assert s.count(needle) == 1
s = s.replace(needle, replacement, 1)
needle = '            try:\n                code = await asyncio.wait_for(process.wait(), 10)\n'
replacement = '''            try:
                if fixture:
                    with (gate / "native-calls").open("a") as calls:
                        calls.write("agentapi\\n")
                    os.kill(process.pid, signal.SIGSTOP)
                    # Establish that the actual helper remains stopped across
                    # the brain change, rather than only delaying its result.
                    for _ in range(500):
                        status = Path(f"/proc/{process.pid}/stat").read_text().rsplit(") ", 1)[1].split()
                        if status[0] in ("T", "t"):
                            break
                        await asyncio.sleep(.01)
                    else:
                        raise RuntimeError("agentapi helper did not stop")
                    (gate / "native-agentapi-pid").write_text(str(process.pid))
                    (gate / "native-route-held").write_text(event["id"])
                    deadline = asyncio.get_running_loop().time() + 120
                    while not (gate / "native-release").exists():
                        if asyncio.get_running_loop().time() >= deadline:
                            raise RuntimeError("fixture gate timed out")
                        await asyncio.sleep(.02)
                    os.kill(process.pid, signal.SIGCONT)
                code = await asyncio.wait_for(process.wait(), 10)
'''
assert s.count(needle) == 1
s = s.replace(needle, replacement, 1)
needle = '            if code != 0:\n                raise RuntimeError("agentapi did not confirm submission")\n'
replacement = needle + '''            if fixture:
                # Simulate loss of the successful acknowledgement, after a
                # real agentapi submission; the durable queue must not replay.
                (gate / "native-agentapi-accepted").write_text("0")
                raise RuntimeError("fixture lost acknowledgement")
'''
assert s.count(needle) == 1
path.write_text(s.replace(needle, replacement, 1))
print(target / "mcp_server/server.py")
