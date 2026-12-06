-- S8 item-first spawns. Reserve identity before filesystem work; never derive
-- the branch again from a handle (handles can change).
SELECT pg_advisory_xact_lock(hashtext('cm_task_changes'));
CREATE TABLE IF NOT EXISTS member_workspaces (
    id TEXT PRIMARY KEY,
    daemon_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    actor_pid TEXT NOT NULL,
    member_id TEXT NOT NULL REFERENCES members(id),
    board_id UUID REFERENCES boards(id) ON DELETE SET NULL,
    item_number INTEGER NOT NULL,
    project TEXT NOT NULL,
    repo_url TEXT NOT NULL,
    branch TEXT NOT NULL UNIQUE,
    base_sha TEXT,
    path TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('home', 'stream', 'ephemeral')),
    state TEXT NOT NULL CHECK (state IN ('creating', 'ready', 'failed')),
    error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (daemon_id, actor_pid, request_id)
);
CREATE INDEX IF NOT EXISTS member_workspaces_member ON member_workspaces(member_id);
