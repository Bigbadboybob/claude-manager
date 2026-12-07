"""Catch up board/profile evidence outside discovery and profile reads.

Run on the API hub with CM_DB_DSN, e.g.:
python -m dispatch.org_evidence_scan --max-seconds 60 --batch-size 200

Each producer commits evidence and queue acknowledgements atomically in its
own bounded batch. Transactional source triggers preserve late lower IDs.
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


def validate(max_seconds, batch_size, max_batches):
    if not math.isfinite(max_seconds) or max_seconds <= 0:
        raise ValueError("max_seconds must be finite and positive")
    if not 1 <= batch_size <= 2000:
        raise ValueError("batch_size must be 1..2000")
    if max_batches < 1:
        raise ValueError("max_batches must be positive")


def progress():
    return {"batches": 0, "processed": dict.fromkeys(org_profiles.PRODUCERS, 0),
            "complete": False, "stopped_by": "max_batches", "cursors": {}}


async def drain(pool, result, *, batch_size, max_batches):
    # max_batches limits rounds; each producer commits independently within
    # a round, so a later timeout cannot roll earlier producer progress back.
    for _ in range(max_batches):
        for producer in org_profiles.PRODUCERS:
            async with pool.acquire() as conn:
                count = await org_profiles.refresh_batch(conn, producer, batch_size=batch_size)
                result["batches"] += 1
                result["processed"][producer] += count
        async with pool.acquire() as conn:
            result["cursors"] = {r["producer"]: r["last_id"] for r in await conn.fetch(
                "SELECT producer,last_id FROM org_evidence_cursors ORDER BY producer")}
            result["complete"] = await org_profiles.ingestion_complete(conn)
        if result["complete"]:
            result["stopped_by"] = "complete"
            break


async def catch_up(pool, *, max_seconds=60, batch_size=200, max_batches=1000):
    validate(max_seconds, batch_size, max_batches)
    started, result = time.monotonic(), progress()
    try:
        async with asyncio.timeout(max_seconds):
            await drain(pool, result, batch_size=batch_size, max_batches=max_batches)
    except TimeoutError:
        result["complete"] = False
        result["stopped_by"] = "deadline"
    result["elapsed_seconds"] = round(time.monotonic()-started, 3)
    return result


async def run(*, max_seconds=60, batch_size=200, max_batches=1000):
    validate(max_seconds, batch_size, max_batches)
    from dispatch import db
    if not db.DB_DSN:
        raise ValueError("CM_DB_DSN is required")
    import asyncpg
    started, result, pool = time.monotonic(), progress(), None
    try:
        # Include pool creation, connect, codec initialization and close in
        # the same deadline as producer work. Timeout exits the CLI with 124.
        async with asyncio.timeout(max_seconds):
            pool = await asyncpg.create_pool(db.DB_DSN, min_size=1, max_size=1, init=db._init_connection)
            await drain(pool, result, batch_size=batch_size, max_batches=max_batches)
            await pool.close()
    except TimeoutError:
        result["complete"], result["stopped_by"] = False, "deadline"
    finally:
        if pool is not None:
            pool.terminate()
    result["elapsed_seconds"] = round(time.monotonic()-started, 3)
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--max-seconds", type=float, default=60)
    parser.add_argument("--batch-size", type=int, default=200)
    parser.add_argument("--max-batches", type=int, default=1000,
                        help="Maximum rounds, each with one batch per producer")
    args = parser.parse_args(argv)
    try:
        result = asyncio.run(run(max_seconds=args.max_seconds, batch_size=args.batch_size,
                                 max_batches=args.max_batches))
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(result, sort_keys=True))
    return 124 if result["stopped_by"] == "deadline" else 0


if __name__ == "__main__":
    raise SystemExit(main())
