use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::PathBuf;

pub fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("SECRETARY_DB") {
        return PathBuf::from(p);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("secretary")
        .join("secretary.db")
}

pub fn open() -> Result<Connection> {
    let path = db_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS projects (
    id              INTEGER PRIMARY KEY,
    slug            TEXT NOT NULL UNIQUE,   -- folder name under ~/.claude/projects
    path            TEXT,                   -- real cwd, taken from the transcripts
    name            TEXT NOT NULL,
    last_activity   TEXT,
    summary         TEXT,                   -- JSON produced by `secretary summarize`
    summary_hash    TEXT,                   -- hash of the inputs the summary was built from
    summary_at      TEXT
);

CREATE TABLE IF NOT EXISTS sessions (
    id              TEXT PRIMARY KEY,       -- Claude Code sessionId
    project_id      INTEGER NOT NULL REFERENCES projects(id),
    title           TEXT,
    git_branch      TEXT,
    started_at      TEXT,
    ended_at        TEXT,
    cost_usd        REAL,
    lines_added     INTEGER,
    lines_removed   INTEGER
);
CREATE INDEX IF NOT EXISTS sessions_project ON sessions(project_id, ended_at);

-- One row per transcript file; `offset` makes re-ingestion incremental.
CREATE TABLE IF NOT EXISTS files (
    path            TEXT PRIMARY KEY,
    session_id      TEXT,
    is_subagent     INTEGER NOT NULL DEFAULT 0,
    offset          INTEGER NOT NULL DEFAULT 0,
    size            INTEGER NOT NULL DEFAULT 0
);

-- One row per content block. kind: prompt | response | tool_use | tool_result
CREATE TABLE IF NOT EXISTS messages (
    id              INTEGER PRIMARY KEY,
    uuid            TEXT NOT NULL,
    block           INTEGER NOT NULL,
    session_id      TEXT NOT NULL REFERENCES sessions(id),
    kind            TEXT NOT NULL,
    timestamp       TEXT,
    model           TEXT,
    sidechain       INTEGER NOT NULL DEFAULT 0,
    text            TEXT NOT NULL,
    UNIQUE (uuid, block)
);
CREATE INDEX IF NOT EXISTS messages_session ON messages(session_id, timestamp);

-- User-defined project types (e.g. "Web app", "CLI tool"); a project has at most one.
CREATE TABLE IF NOT EXISTS types (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE COLLATE NOCASE
);
CREATE TABLE IF NOT EXISTS project_types (
    project_id      INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    type_id         INTEGER NOT NULL REFERENCES types(id) ON DELETE CASCADE
);
-- Tags: a tag type (e.g. "Status") has a fixed list of options; a project has at most one per tag type.
CREATE TABLE IF NOT EXISTS tag_types (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE COLLATE NOCASE
);
CREATE TABLE IF NOT EXISTS tag_options (
    id              INTEGER PRIMARY KEY,
    tag_type_id     INTEGER NOT NULL REFERENCES tag_types(id) ON DELETE CASCADE,
    name            TEXT NOT NULL COLLATE NOCASE,
    position        INTEGER NOT NULL DEFAULT 0,
    UNIQUE (tag_type_id, name)
);
CREATE TABLE IF NOT EXISTS project_tags (
    project_id      INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    tag_type_id     INTEGER NOT NULL REFERENCES tag_types(id) ON DELETE CASCADE,
    option_id       INTEGER NOT NULL REFERENCES tag_options(id) ON DELETE CASCADE,
    PRIMARY KEY (project_id, tag_type_id)
);
-- Assignments made by `secretary categorize` (rather than by hand), so the UI can mark them.
CREATE TABLE IF NOT EXISTS auto_types (
    project_id      INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    type_id         INTEGER NOT NULL
);
-- Projects the categorizer has already looked at, keyed by the type list and summary it saw.
CREATE TABLE IF NOT EXISTS categorize_seen (
    project_id      INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    key             TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    text, content='messages', content_rowid='id', tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
"#;
