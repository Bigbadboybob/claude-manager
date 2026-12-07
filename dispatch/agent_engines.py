"""Session types eligible for org membership and agent roster views."""

AGENT_ENGINES = frozenset({"claude", "claude-code", "codex", "antigravity"})

# SQL fragments use only the fixed constants above, never caller input.
AGENT_ENGINES_SQL = ", ".join(f"'{engine}'" for engine in sorted(AGENT_ENGINES))


def is_agent_engine(engine: str | None) -> bool:
    return engine in AGENT_ENGINES
