//! Read-side queries shared by the CLI, web dashboard and MCP server.

use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, Clone)]
pub struct Project {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub path: Option<String>,
    pub last_activity: Option<String>,
    pub session_count: i64,
    pub summary: Option<Value>,
    pub summary_at: Option<String>,
    pub type_name: Option<String>,
    /// The type was chosen by the automatic categorizer, not by hand.
    pub type_auto: bool,
}

const PROJECT_COLS: &str = "p.id, p.slug, p.name, p.path, p.last_activity,
    (SELECT COUNT(*) FROM sessions s WHERE s.project_id = p.id AND s.started_at IS NOT NULL),
    p.summary, p.summary_at,
    (SELECT t.name FROM project_types pt JOIN types t ON t.id = pt.type_id WHERE pt.project_id = p.id),
    EXISTS (SELECT 1 FROM project_types pt JOIN auto_types a ON a.project_id = pt.project_id AND a.type_id = pt.type_id
            WHERE pt.project_id = p.id)";

fn project_from_row(r: &Row) -> rusqlite::Result<Project> {
    let summary: Option<String> = r.get(6)?;
    Ok(Project {
        id: r.get(0)?,
        slug: r.get(1)?,
        name: r.get(2)?,
        path: r.get(3)?,
        last_activity: r.get(4)?,
        session_count: r.get(5)?,
        summary: summary.and_then(|s| serde_json::from_str(&s).ok()),
        summary_at: r.get(7)?,
        type_name: r.get(8)?,
        type_auto: r.get(9)?,
    })
}

/// Projects that have at least one real session, most recently active first.
pub fn list_projects(conn: &Connection) -> Result<Vec<Project>> {
    let sql = format!(
        "SELECT {PROJECT_COLS} FROM projects p WHERE p.last_activity IS NOT NULL
         ORDER BY p.last_activity DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], project_from_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub struct ProjectType {
    pub id: i64,
    pub name: String,
    pub projects: i64,
}

/// All types, alphabetically, with how many active projects each has.
pub fn list_types(conn: &Connection) -> Result<Vec<ProjectType>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.name, (SELECT COUNT(*) FROM project_types pt JOIN projects p ON p.id = pt.project_id
                               WHERE pt.type_id = t.id AND p.last_activity IS NOT NULL)
         FROM types t ORDER BY t.name COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map([], |r| Ok(ProjectType { id: r.get(0)?, name: r.get(1)?, projects: r.get(2)? }))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Finds a project by exact name/slug/path, then by unique substring match.
pub fn find_project(conn: &Connection, query: &str) -> Result<Project> {
    let exact = format!(
        "SELECT {PROJECT_COLS} FROM projects p
         WHERE lower(p.name) = lower(?1) OR p.slug = ?1 OR p.path = ?1
         ORDER BY p.last_activity DESC LIMIT 1"
    );
    if let Some(p) = conn.query_row(&exact, [query], project_from_row).optional()? {
        return Ok(p);
    }
    let fuzzy = format!(
        "SELECT {PROJECT_COLS} FROM projects p
         WHERE p.last_activity IS NOT NULL AND (p.name LIKE ?1 OR p.path LIKE ?1)
         ORDER BY p.last_activity DESC"
    );
    let mut stmt = conn.prepare(&fuzzy)?;
    let matches: Vec<Project> = stmt
        .query_map([format!("%{query}%")], project_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    match matches.len() {
        0 => bail!("no project matches '{query}'"),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => bail!(
            "'{query}' is ambiguous: {}",
            matches.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

#[derive(Serialize, Clone)]
pub struct Session {
    pub id: String,
    pub project: String,
    pub title: Option<String>,
    pub git_branch: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub cost_usd: Option<f64>,
    pub prompts: i64,
}

const SESSION_COLS: &str = "s.id, p.name, s.title, s.git_branch, s.started_at, s.ended_at, s.cost_usd,
    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id AND m.kind = 'prompt' AND m.sidechain = 0)";

fn session_from_row(r: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        project: r.get(1)?,
        title: r.get(2)?,
        git_branch: r.get(3)?,
        started_at: r.get(4)?,
        ended_at: r.get(5)?,
        cost_usd: r.get(6)?,
        prompts: r.get(7)?,
    })
}

pub fn project_sessions(conn: &Connection, project_id: i64, limit: i64) -> Result<Vec<Session>> {
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions s JOIN projects p ON p.id = s.project_id
         WHERE s.project_id = ? AND s.started_at IS NOT NULL
         ORDER BY s.ended_at DESC LIMIT ?"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![project_id, limit], session_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Looks a session up by full id or unique id prefix.
pub fn find_session(conn: &Connection, id: &str) -> Result<Session> {
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions s JOIN projects p ON p.id = s.project_id
         WHERE s.id LIKE ? || '%' LIMIT 2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<Session> = stmt.query_map([id], session_from_row)?.collect::<rusqlite::Result<_>>()?;
    match rows.len() {
        0 => bail!("no session matches '{id}'"),
        1 => Ok(rows.into_iter().next().unwrap()),
        _ => bail!("session id prefix '{id}' is ambiguous"),
    }
}

#[derive(Serialize, Clone)]
pub struct Message {
    pub kind: String,
    pub timestamp: Option<String>,
    pub sidechain: bool,
    pub text: String,
}

pub fn session_messages(conn: &Connection, session_id: &str, include_tools: bool) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare(
        "SELECT kind, timestamp, sidechain, text FROM messages
         WHERE session_id = ?1 AND (?2 OR (kind IN ('prompt', 'response') AND sidechain = 0))
         ORDER BY timestamp, id",
    )?;
    let rows = stmt
        .query_map(params![session_id, include_tools], |r| {
            Ok(Message { kind: r.get(0)?, timestamp: r.get(1)?, sidechain: r.get(2)?, text: r.get(3)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Serialize, Clone)]
pub struct Hit {
    pub session_id: String,
    pub project: String,
    pub session_title: Option<String>,
    pub kind: String,
    pub timestamp: Option<String>,
    pub snippet: String,
}

/// Full-text search. Each word is quoted so user input can't break FTS5 syntax;
/// a trailing `*` on a word keeps prefix matching.
pub fn search(
    conn: &Connection,
    query: &str,
    project: Option<&str>,
    include_tools: bool,
    limit: i64,
) -> Result<Vec<Hit>> {
    let fts: String = query
        .split_whitespace()
        .map(|w| {
            let (word, star) = w.strip_suffix('*').map_or((w, ""), |s| (s, "*"));
            format!("\"{}\"{star}", word.replace('"', "\"\""))
        })
        .collect::<Vec<_>>()
        .join(" ");
    if fts.is_empty() {
        return Ok(vec![]);
    }
    let project_id = project.map(|p| find_project(conn, p)).transpose()?.map(|p| p.id);
    let mut stmt = conn.prepare(
        "SELECT m.session_id, p.name, s.title, m.kind, m.timestamp,
                snippet(messages_fts, 0, char(1), char(2), ' … ', 24)
         FROM messages_fts
         JOIN messages m ON m.id = messages_fts.rowid
         JOIN sessions s ON s.id = m.session_id
         JOIN projects p ON p.id = s.project_id
         WHERE messages_fts MATCH ?1
           AND (?2 IS NULL OR p.id = ?2)
           AND (?3 OR m.kind IN ('prompt', 'response'))
         ORDER BY rank LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(params![fts, project_id, include_tools, limit], |r| {
            Ok(Hit {
                session_id: r.get(0)?,
                project: r.get(1)?,
                session_title: r.get(2)?,
                kind: r.get(3)?,
                timestamp: r.get(4)?,
                snippet: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Snippets mark matches with \x01 … \x02; swap in whatever the caller wants.
pub fn highlight(snippet: &str, open: &str, close: &str) -> String {
    snippet.replace('\u{1}', open).replace('\u{2}', close)
}

#[derive(Serialize)]
pub struct Totals {
    pub projects: i64,
    pub sessions: i64,
    pub messages: i64,
    pub cost_usd: f64,
}

pub fn totals(conn: &Connection) -> Result<Totals> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM projects WHERE last_activity IS NOT NULL),
                (SELECT COUNT(*) FROM sessions WHERE started_at IS NOT NULL),
                (SELECT COUNT(*) FROM messages),
                (SELECT COALESCE(SUM(cost_usd), 0) FROM sessions)",
        [],
        |r| Ok(Totals { projects: r.get(0)?, sessions: r.get(1)?, messages: r.get(2)?, cost_usd: r.get(3)? }),
    )?)
}

/// Human-friendly one-paragraph rendering of a stored summary.
pub fn summary_text(p: &Project) -> String {
    let Some(s) = &p.summary else {
        return "(no summary yet — run `secretary summarize`)".into();
    };
    let get = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("?");
    let mut out = format!(
        "Purpose: {}\nStatus:  {} — {}\nLast worked on: {}\n",
        get("purpose"),
        get("state"),
        get("status"),
        get("last_worked_on")
    );
    if let Some(steps) = s.get("next_steps").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        out.push_str("Next steps:\n");
        for step in steps.iter().filter_map(Value::as_str) {
            out.push_str(&format!("  - {step}\n"));
        }
    }
    out
}
