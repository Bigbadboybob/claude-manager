"""Catch up board/profile evidence outside discovery and profile reads.

Run on the API hub with CM_DB_DSN, e.g.:
python -m dispatch.org_evidence_scan --max-seconds 60 --batch-size 200

Receipts and evidence commit atomically per batch. Cursors report progress;
the pending anti-join also finds lower IDs that committed after the cursor.
Overlapping jobs serialize on the evidence advisory lock and obey the same
deadline. No schema initialization or deployment is performed by this job.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import math
import time

from dispatch import org_profiles


async def catch_up(pool, *, max_seconds=60, batch_size=200, max_batches=1000):
    if not math.isfinite(max_seconds) or max_seconds <= 0:
        raise ValueError("max_seconds must be finite and positive")
    if not 1 <= batch_size <= 2000:
        raise ValueError("batch_size must be 1..2000")
    if max_batches < 1:
        raise ValueError("max_batches must be positive")
    started = time.monotonic()
    result = {"batches": 0, "processed": {"items": 0, "receipts": 0},
              "complete": False, "stopped_by": "max_batches", "cursors": {}}
    try:
        async with asyncio.timeout(max_seconds):
            for _ in range(max_batches):
                async with pool.acquire() as conn:
                    processed = await org_profiles.refresh(conn, batch_size=batch_size)
                    # refresh returns only after its transaction commits.
                    result["batches"] += 1
                    for producer, count in processed.items():
                        result["processed"][producer] += count
                    result["cursors"] = {r["producer"]: r["last_id"] for r in await conn.fetch(
                        "SELECT producer,last_id FROM org_evidence_cursors ORDER BY producer")}
                    result["complete"] = await org_profiles.ingestion_complete(conn)
                if result["complete"]:
                    result["stopped_by"] = "complete"
                    break
    except TimeoutError:
        result["complete"] = False
        result["stopped_by"] = "deadline"
    result["elapsed_seconds"] = round(time.monotonic()-started, 3)
    return result


async def run(**kwargs):
    from dispatch import db
    if not db.DB_DSN:
        raise ValueError("CM_DB_DSN is required")
    import asyncpg
    # A single connection is sufficient; do not occupy the API's pool.
    async with asyncpg.create_pool(db.DB_DSN, min_size=1, max_size=1, init=db._init_connection) as pool:
        return await catch_up(pool, **kwargs)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--max-seconds", type=float, default=60)
    parser.add_argument("--batch-size", type=int, default=200)
    parser.add_argument("--max-batches", type=int, default=1000)
    args = parser.parse_args(argv)
    try:
        result = asyncio.run(run(max_seconds=args.max_seconds, batch_size=args.batch_size,
                                 max_batches=args.max_batches))
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
