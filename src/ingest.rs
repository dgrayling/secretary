//! Incremental import of Claude Code transcripts (~/.claude/projects/**/*.jsonl).

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Working directory used by the summarizer's own `claude -p` runs, so they can be ignored.
pub const SUMMARIZER_DIR_NAME: &str = "secretary-summarizer-workdir";

const MAX_TOOL_RESULT: usize = 4000;
const MAX_TOOL_USE: usize = 2000;

pub fn projects_root() -> PathBuf {
    if let Ok(p) = std::env::var("CLAUDE_PROJECTS_DIR") {
        return PathBuf::from(p);
    }
    dirs::home_dir().unwrap_or_default().join(".claude").join("projects")
}

#[derive(Default, Debug)]
pub struct Stats {
    pub files_scanned: usize,
    pub files_changed: usize,
    pub messages_added: usize,
}

pub fn ingest_all(conn: &mut Connection) -> Result<Stats> {
    ingest_root(conn, &projects_root(), 0)
}

/// Ingests every transcript under `root`. `skip` is how many leading path components come before the
/// project slug: 0 for ~/.claude/projects, 1 for a hub directory laid out as `<host>/<slug>/…`.
pub fn ingest_root(conn: &mut Connection, root: &Path, skip: usize) -> Result<Stats> {
    let root = root.to_path_buf();
    let mut stats = Stats::default();
    for entry in walkdir::WalkDir::new(&root).min_depth(2 + skip).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(slug) = path
            .strip_prefix(&root)
            .ok()
            .and_then(|p| p.components().nth(skip))
            .and_then(|c| c.as_os_str().to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        if !should_ingest_slug(&slug) {
            continue;
        }
        stats.files_scanned += 1;
        match ingest_file(conn, &slug, path) {
            Ok(0) => {}
            Ok(n) => {
                stats.files_changed += 1;
                stats.messages_added += n;
            }
            Err(e) => eprintln!("warning: {}: {e:#}", path.display()),
        }
    }
    Ok(stats)
}

#[derive(Default)]
struct SessionAcc {
    title: Option<String>,
    branch: Option<String>,
    cwd: Option<String>,
    first: Option<String>,
    last: Option<String>,
    cost: Option<(f64, i64, i64)>,
}

impl SessionAcc {
    fn see_time(&mut self, ts: &str) {
        if self.first.as_deref().is_none_or(|f| ts < f) {
            self.first = Some(ts.to_owned());
        }
        if self.last.as_deref().is_none_or(|l| ts > l) {
            self.last = Some(ts.to_owned());
        }
    }
}

/// Throwaway temp-dir sessions and the summarizer's own sessions are never stored.
pub fn should_ingest_slug(slug: &str) -> bool {
    !(slug.starts_with("-private-") || slug.ends_with(SUMMARIZER_DIR_NAME))
}

/// Returns the number of new messages stored.
pub fn ingest_file(conn: &mut Connection, slug: &str, path: &Path) -> Result<usize> {
    let path_str = path.to_string_lossy().to_string();
    let size = std::fs::metadata(path)?.len() as i64;
    let prev: Option<i64> = conn
        .query_row("SELECT offset FROM files WHERE path = ?", [&path_str], |r| r.get(0))
        .optional()?;
    let mut offset = prev.unwrap_or(0);
    if offset == size {
        return Ok(0);
    }
    if offset > size {
        offset = 0; // file was rewritten; duplicates are ignored by UNIQUE(uuid, block)
    }

    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset as u64))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    // Only consume complete lines; a partially written last line is picked up next time.
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok(0);
    };
    let chunk = &buf[..=end];

    let is_subagent = path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "subagents");
    let file_session = if is_subagent {
        path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name())
    } else {
        path.file_stem()
    }
    .map(|s| s.to_string_lossy().to_string())
    .unwrap_or_default();

    let tx = conn.transaction()?;
    let project_id = upsert_project(&tx, slug)?;
    tx.execute(
        "INSERT OR IGNORE INTO sessions(id, project_id) VALUES (?, ?)",
        params![file_session, project_id],
    )?;

    let mut acc = SessionAcc::default();
    let mut added = 0usize;
    for line in chunk.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
        added += handle_record(&tx, &file_session, &rec, &mut acc, is_subagent)?;
    }

    // Fold what we learnt into the session/project rows.
    if !is_subagent {
        if let Some(t) = &acc.title {
            tx.execute("UPDATE sessions SET title = ? WHERE id = ?", params![t, file_session])?;
        }
        if let Some(b) = &acc.branch {
            tx.execute("UPDATE sessions SET git_branch = ? WHERE id = ?", params![b, file_session])?;
        }
        if let Some((c, a, r)) = acc.cost {
            tx.execute(
                "UPDATE sessions SET cost_usd = ?, lines_added = ?, lines_removed = ? WHERE id = ?",
                params![c, a, r, file_session],
            )?;
        }
    }
    if let (Some(first), Some(last)) = (&acc.first, &acc.last) {
        tx.execute(
            "UPDATE sessions SET
                started_at = CASE WHEN started_at IS NULL OR ?1 < started_at THEN ?1 ELSE started_at END,
                ended_at   = CASE WHEN ended_at   IS NULL OR ?2 > ended_at   THEN ?2 ELSE ended_at   END
             WHERE id = ?3",
            params![first, last, file_session],
        )?;
        tx.execute(
            "UPDATE projects SET last_activity = ?1
             WHERE id = ?2 AND (last_activity IS NULL OR last_activity < ?1)",
            params![last, project_id],
        )?;
    }
    if let Some(cwd) = &acc.cwd {
        let name = Path::new(cwd).file_name().map(|n| n.to_string_lossy().to_string());
        tx.execute(
            "UPDATE projects SET path = ?1, name = COALESCE(?2, name) WHERE id = ?3 AND path IS NULL",
            params![cwd, name, project_id],
        )?;
    }
    tx.execute(
        "INSERT INTO files(path, session_id, is_subagent, offset, size) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET offset = ?4, size = ?5",
        params![path_str, file_session, is_subagent, offset + end as i64 + 1, size],
    )?;
    tx.commit()?;
    Ok(added)
}

fn upsert_project(tx: &Connection, slug: &str) -> Result<i64> {
    tx.execute(
        "INSERT OR IGNORE INTO projects(slug, name) VALUES (?1, ?1)",
        [slug],
    )?;
    Ok(tx.query_row("SELECT id FROM projects WHERE slug = ?", [slug], |r| r.get(0))?)
}

fn handle_record(
    tx: &Connection,
    file_session: &str,
    rec: &Value,
    acc: &mut SessionAcc,
    is_subagent: bool,
) -> Result<usize> {
    let s = |k: &str| rec.get(k).and_then(Value::as_str);
    match s("type") {
        Some("ai-title") => {
            acc.title = s("aiTitle").map(str::to_owned);
            Ok(0)
        }
        Some("cost-state") => {
            let n = |k: &str| rec.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            acc.cost = Some((n("totalCostUSD"), n("totalLinesAdded") as i64, n("totalLinesRemoved") as i64));
            Ok(0)
        }
        Some(role @ ("user" | "assistant")) => {
            if rec.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return Ok(0);
            }
            let Some(uuid) = s("uuid") else { return Ok(0) };
            let ts = s("timestamp");
            if let Some(t) = ts {
                acc.see_time(t);
            }
            if acc.cwd.is_none() {
                acc.cwd = s("cwd").map(str::to_owned);
            }
            if let Some(b) = s("gitBranch").filter(|b| !b.is_empty() && *b != "HEAD") {
                acc.branch = Some(b.to_owned());
            }
            let sidechain = is_subagent || rec.get("isSidechain").and_then(Value::as_bool) == Some(true);
            let msg = rec.get("message");
            let model = msg.and_then(|m| m.get("model")).and_then(Value::as_str);
            let mut added = 0;
            for (i, (kind, text)) in blocks(role, msg.and_then(|m| m.get("content"))).into_iter().enumerate() {
                if text.trim().is_empty() {
                    continue;
                }
                added += tx.execute(
                    "INSERT OR IGNORE INTO messages(uuid, block, session_id, kind, timestamp, model, sidechain, text)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![uuid, i as i64, file_session, kind, ts, model, sidechain, text],
                )?;
            }
            Ok(added)
        }
        _ => Ok(0),
    }
}

/// Flattens a message's content into (kind, text) blocks. Thinking blocks are dropped.
fn blocks(role: &str, content: Option<&Value>) -> Vec<(&'static str, String)> {
    let text_kind = if role == "user" { "prompt" } else { "response" };
    match content {
        Some(Value::String(t)) => vec![(text_kind, t.clone())],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|b| match b.get("type").and_then(Value::as_str)? {
                "text" => Some((text_kind, b.get("text")?.as_str()?.to_owned())),
                "tool_use" => {
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let input = b.get("input").map(|i| i.to_string()).unwrap_or_default();
                    Some(("tool_use", truncate(&format!("{name}: {input}"), MAX_TOOL_USE)))
                }
                "tool_result" => {
                    let text = match b.get("content") {
                        Some(Value::String(t)) => t.clone(),
                        Some(Value::Array(parts)) => parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    Some(("tool_result", truncate(&text, MAX_TOOL_RESULT)))
                }
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &s[..end])
}
