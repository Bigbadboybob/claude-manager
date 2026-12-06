-- S5 derived profiles. Rerunnable DDL only; evidence backfill runs in the API.
ALTER TABLE member_workspaces ADD COLUMN IF NOT EXISTS purpose TEXT;
ALTER TABLE item_events ADD COLUMN IF NOT EXISTS holder_roles JSONB;
CREATE TABLE IF NOT EXISTS org_evidence (
    source_key TEXT NOT NULL,
    attribution_role TEXT NOT NULL,
    member_id TEXT NOT NULL REFERENCES members(id),
    kind TEXT NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    board_id UUID REFERENCES boards(id) ON DELETE CASCADE,
    item_id BIGINT REFERENCES items(id) ON DELETE SET NULL,
    title TEXT NOT NULL,
    ref JSONB NOT NULL,
    weight DOUBLE PRECISION NOT NULL DEFAULT 0,
    corrects TEXT,
    PRIMARY KEY (source_key, attribution_role, member_id)
);
CREATE INDEX IF NOT EXISTS org_evidence_member ON org_evidence(member_id, occurred_at DESC);
CREATE INDEX IF NOT EXISTS org_evidence_corrections ON org_evidence(corrects) WHERE corrects IS NOT NULL;
CREATE TABLE IF NOT EXISTS org_evidence_cursors (
    producer TEXT PRIMARY KEY,
    last_id BIGINT NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS org_evidence_ingested (
    producer TEXT NOT NULL,
    source_id BIGINT NOT NULL,
    PRIMARY KEY (producer, source_id)
);
CREATE TABLE IF NOT EXISTS profile_events (
    id BIGSERIAL PRIMARY KEY,
    member_id TEXT NOT NULL REFERENCES members(id),
    field TEXT NOT NULL,
    previous JSONB,
    authored JSONB NOT NULL,
    revision INTEGER NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS profile_events_member ON profile_events(member_id, id DESC);
CREATE TABLE IF NOT EXISTS org_commit_cursors (
    repo TEXT NOT NULL,
    ref TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, ref)
);
CREATE TABLE IF NOT EXISTS org_commit_sources (
    repo TEXT NOT NULL,
    ref TEXT NOT NULL,
    sha TEXT NOT NULL,
    source_key TEXT NOT NULL,
    active BOOLEAN NOT NULL DEFAULT true,
    PRIMARY KEY (repo, ref, sha)
);
CREATE INDEX IF NOT EXISTS org_commit_sources_key ON org_commit_sources(source_key);
CREATE TABLE IF NOT EXISTS org_commit_pending (
    repo TEXT NOT NULL,
    ref TEXT NOT NULL,
    head TEXT NOT NULL,
    sha TEXT NOT NULL,
    source_key TEXT NOT NULL,
    removed BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, ref, head, sha)
);
CREATE TABLE IF NOT EXISTS org_commit_scans (
    repo TEXT NOT NULL,
    ref TEXT NOT NULL,
    head TEXT NOT NULL,
    completed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, ref, head)
);
-- Revert topology is independent of author attribution. An unattributed
-- intermediate revert must still participate in a revert-of-revert chain.
CREATE TABLE IF NOT EXISTS org_commit_reverts (
    source_key TEXT PRIMARY KEY,
    target_key TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS org_commit_reverts_target ON org_commit_reverts(target_key);
