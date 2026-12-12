CREATE TABLE IF NOT EXISTS file_offsets (
    path TEXT PRIMARY KEY,
    harness TEXT NOT NULL,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    file_size INTEGER NOT NULL DEFAULT 0,
    modified_ms INTEGER NOT NULL DEFAULT 0,
    parser_state TEXT NOT NULL DEFAULT '{}'
);

-- A full transcript can supersede a previously tailed fallback, even across restarts.
CREATE TABLE IF NOT EXISTS antigravity_sources (
    session_id TEXT PRIMARY KEY,
    path TEXT NOT NULL REFERENCES file_offsets(path) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    parent_session_id TEXT,
    parent_uuid TEXT,
    harness TEXT NOT NULL,
    cwd TEXT NOT NULL,
    repo_root TEXT,
    git_branch TEXT,
    model TEXT,
    status TEXT NOT NULL DEFAULT 'idle',
    started_at TEXT NOT NULL,
    last_event_at TEXT NOT NULL,
    last_tool_name TEXT,
    consecutive_errors INTEGER NOT NULL DEFAULT 0
);

-- Only active sessions need a clock tick. Keep their signals with log checkpoints.
CREATE TABLE IF NOT EXISTS session_runtime (
    session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE CASCADE,
    signals TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS message_usage (
    message_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    est_cost_usd REAL NOT NULL DEFAULT 0.0,
    recorded_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS usage_by_session ON message_usage(session_id);

-- Incrementally replace mutable messages without retaining a second copy of the text.
CREATE TABLE IF NOT EXISTS message_snapshots (
    message_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
    signals_hash INTEGER NOT NULL,
    entries_hash INTEGER NOT NULL,
    first_entry INTEGER,
    last_entry INTEGER
);

CREATE TABLE IF NOT EXISTS orphan_processes (
    pid INTEGER NOT NULL,
    start_time_sec INTEGER NOT NULL,
    name TEXT NOT NULL,
    cmdline TEXT NOT NULL,
    cwd TEXT,
    repo_root TEXT,
    bound_ports TEXT,
    memory_bytes INTEGER NOT NULL,
    cpu_pct REAL NOT NULL,
    reason TEXT NOT NULL,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    PRIMARY KEY (pid, start_time_sec)
);

CREATE VIRTUAL TABLE IF NOT EXISTS transcript_fts USING fts5(
    session_id UNINDEXED,
    role,
    content,
    recorded_at UNINDEXED,
    tokenize = 'porter unicode61'
);
