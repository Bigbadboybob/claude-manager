"""Ingest authored commits reachable from one configured repository trunk.

Run on the hub with its API credentials: python -m dispatch.org_commit_scan
--repo PATH [--ref origin/main]. No checkout, fetch, hook install or code
execution occurs. The API cursor advances only after every batch commits.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
from pathlib import Path

import httpx

MEMBER_TRAILER = re.compile(r"mem_[a-z0-9_]{1,60}\Z")
SESSION_TRAILER = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,199}\Z")


def identities(member, session):
    """A bad/ambiguous identity cannot poison an otherwise valid Git batch.

    Clear both claims when either is invalid. Keeping one could silently
    turn a conflicting or malformed identity into credited work.
    """
    members, sessions = member.strip().splitlines(), session.strip().splitlines()
    if len(members) > 1 or len(sessions) > 1:
        return None, None
    if (members and not MEMBER_TRAILER.fullmatch(members[0])) or (sessions and not SESSION_TRAILER.fullmatch(sessions[0])):
        return None, None
    return members[0] if members else None, sessions[0] if sessions else None


def git(repo, *args, check=True):
    return subprocess.run(["git", "-C", str(repo), *args], check=check,
                          capture_output=True, timeout=60)


def scan(repo: Path, ref: str, old: str | None):
    head = git(repo, "rev-parse", "--verify", f"{ref}^{{commit}}").stdout.decode().strip()
    if old and git(repo, "merge-base", "--is-ancestor", old, head, check=False).returncode:
        old = None  # Force-pushed history: rescan, preserving old ledger rows.
    revisions = f"{old}..{head}" if old else head
    shas = git(repo, "rev-list", "--reverse", "--no-merges", revisions).stdout.decode().splitlines()
    commits = []
    for sha in shas:
        # Query trailers through Git's parser; message prose is never parsed
        # as identities. Conflicting duplicate trailers are left unattributed.
        fmt = "%s%x00%aI%x00%(trailers:key=CM-Member,valueonly)%x00%(trailers:key=CM-Session,valueonly)%x00%B"
        title, at, member, session, body = git(repo, "show", "-s", f"--format={fmt}", sha).stdout.decode(errors="replace").split("\0", 4)
        member, session = identities(member, session)
        paths = git(repo, "diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "-z", sha).stdout.split(b"\0")
        reverts = re.search(r"^This reverts commit ([0-9a-f]{40,64})\.$", body, re.MULTILINE)
        commits.append({"sha": sha, "title": title[:400], "authored_at": at.strip(),
                        "member_id": member,
                        "session_uid": session,
                        "reverts": reverts[1] if reverts else None,
                        "paths": [p.decode(errors="replace")[:1000] for p in paths if p][:500]})
    return head, commits


def run(repo, ref, api_url, api_token, *, rescan=False, repo_id=None):
    repo = Path(repo).resolve(strict=True)
    identity = repo_id or git(repo, "remote", "get-url", "origin").stdout.decode().strip()
    with httpx.Client(base_url=api_url.rstrip("/"), headers={"Authorization": f"Bearer {api_token}"}, timeout=60) as client:
        response = client.get("/org/commit-cursor", params={"repo": identity, "ref": ref})
        response.raise_for_status()
        cursor = response.json()
        head, commits = scan(repo, ref, None if rescan else cursor["head"])
        if head == cursor["head"] and not rescan:
            return {"head": head, "scanned": 0}
        removed = []
        if cursor["head"] and git(repo, "merge-base", "--is-ancestor", cursor["head"], head, check=False).returncode:
            removed = [sha for sha in cursor["known"] if git(repo, "merge-base", "--is-ancestor", sha, head, check=False).returncode]
        batches = max(1, (len(commits)+499)//500, (len(removed)+1999)//2000)
        attributed, unattributed = 0, 0
        for i in range(batches):
            response = client.post("/org/commit-evidence", json={"repo": identity, "ref": ref,
                "head": head, "expected_head": cursor["head"], "commits": commits[i*500:(i+1)*500],
                "removed": removed[i*2000:(i+1)*2000], "finalize": i == batches-1})
            response.raise_for_status()
            attributed += response.json()["attributed"]
            unattributed += response.json()["unattributed"]
    return {"head": head, "scanned": len(commits), "removed": len(removed),
            "attributed": attributed, "unattributed": unattributed}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, type=Path)
    parser.add_argument("--repo-id", help="Stable repo URL override (for an origin-less mirror)")
    parser.add_argument("--ref", default="origin/main", help="Configured merged trunk; never an unmerged author branch")
    parser.add_argument("--rescan", action="store_true")
    parser.add_argument("--api-url", default=os.environ.get("CM_API_URL"))
    args = parser.parse_args()
    token = os.environ.get("CM_API_TOKEN")
    if not args.api_url or not token:
        parser.error("CM_API_URL/--api-url and CM_API_TOKEN are required")
    print(run(args.repo, args.ref, args.api_url, token, rescan=args.rescan, repo_id=args.repo_id))


if __name__ == "__main__":
    main()
