//! Automatic project types. The server (which may have no Claude login, like the Pi) lists the untyped
//! projects and the type names at GET /api/categorize; a computer with Claude Code runs
//! `secretary categorize` on that list and POSTs the answers back. Only untyped projects are touched.

use crate::summarize::Backend;
use anyhow::{Context, Result};
use axum::{http::StatusCode, response::{IntoResponse, Response}, Json};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::io::Read;

/// Projects per Claude call.
const CHUNK: usize = 40;

#[derive(Serialize, Deserialize)]
pub struct Pending {
    types_key: String,
    types: Vec<String>,
    projects: Vec<PendingProject>,
}

#[derive(Serialize, Deserialize)]
struct PendingProject {
    slug: String,
    name: String,
    path: Option<String>,
    purpose: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Answers {
    types_key: String,
    results: Vec<Answer>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    slug: String,
    #[serde(rename = "type")]
    ty: Option<String>,
}

fn type_names(c: &Connection) -> Result<Vec<String>> {
    let mut stmt = c.prepare("SELECT name FROM types ORDER BY name COLLATE NOCASE")?;
    let names = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(names)
}

/// Changes whenever a type is added, renamed or removed, so untyped projects get another look.
fn types_key(names: &[String]) -> String {
    let joined = names.iter().map(|n| n.to_lowercase()).collect::<Vec<_>>().join("\n");
    hex::encode(&Sha256::digest(joined.as_bytes())[..8])
}

fn pending_list(c: &Connection) -> Result<Pending> {
    let types = type_names(c)?;
    let types_key = types_key(&types);
    let mut projects = vec![];
    if !types.is_empty() {
        let mut stmt = c.prepare(
            "SELECT p.slug, p.name, p.path, json_extract(p.summary, '$.purpose') FROM projects p
             WHERE p.summary IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM project_types pt WHERE pt.project_id = p.id)
               AND NOT EXISTS (SELECT 1 FROM categorize_seen s WHERE s.project_id = p.id
                               AND (s.key = 'manual' OR s.key = ?1 || '|' || COALESCE(p.summary_at, '')))
             ORDER BY p.last_activity DESC",
        )?;
        projects = stmt
            .query_map([&types_key], |r| {
                Ok(PendingProject { slug: r.get(0)?, name: r.get(1)?, path: r.get(2)?, purpose: r.get(3)? })
            })?
            .collect::<Result<_, _>>()?;
    }
    Ok(Pending { types_key, types, projects })
}

fn apply_answers(c: &mut Connection, a: Answers) -> Result<usize> {
    let tx = c.transaction()?;
    if types_key(&type_names(&tx)?) != a.types_key {
        anyhow::bail!("the types changed while categorizing; the next sync will try again");
    }
    let mut assigned = 0;
    for ans in a.results {
        let Some((pid, summary_at)) = tx
            .query_row("SELECT id, COALESCE(summary_at, '') FROM projects WHERE slug = ?", [&ans.slug], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        else {
            continue;
        };
        let typed: bool =
            tx.query_row("SELECT EXISTS (SELECT 1 FROM project_types WHERE project_id = ?)", [pid], |r| r.get(0))?;
        if typed {
            continue; // someone picked a type by hand in the meantime
        }
        let type_id: Option<i64> = match &ans.ty {
            Some(name) => tx.query_row("SELECT id FROM types WHERE name = ?", [name], |r| r.get(0)).optional()?,
            None => None,
        };
        if let Some(t) = type_id {
            tx.execute("INSERT INTO project_types(project_id, type_id) VALUES (?, ?)", params![pid, t])?;
            tx.execute("INSERT OR REPLACE INTO auto_types(project_id, type_id) VALUES (?, ?)", params![pid, t])?;
            assigned += 1;
        }
        tx.execute(
            "INSERT OR REPLACE INTO categorize_seen(project_id, key) VALUES (?, ?)",
            params![pid, format!("{}|{summary_at}", a.types_key)],
        )?;
    }
    tx.commit()?;
    Ok(assigned)
}

pub async fn pending() -> Response {
    match tokio::task::spawn_blocking(|| crate::db::open().and_then(|c| pending_list(&c))).await {
        Ok(Ok(p)) => Json(p).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub async fn apply(Json(a): Json<Answers>) -> Response {
    match tokio::task::spawn_blocking(move || crate::db::open().and_then(|mut c| apply_answers(&mut c, a))).await {
        Ok(Ok(n)) => format!("ok, {n} project(s) categorized\n").into_response(),
        Ok(Err(e)) => (StatusCode::CONFLICT, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn prompt(types: &[String], projects: &[PendingProject]) -> String {
    let mut p = String::from(
        "Sort the user's software projects into the categories below, judging mainly by each project's \
         description. Give a project a category only if it clearly belongs there; if it is a loose fit, fits \
         only because nothing else does, or is a general folder rather than one project, use null. Leaving a \
         project uncategorized is much better than a wrong category.\n\nCategories (use these exact names):\n",
    );
    for t in types {
        p += &format!("- {t}\n");
    }
    p += "\nProjects:\n";
    for (i, pr) in projects.iter().enumerate() {
        p += &format!(
            "\n[{}] {}\n    folder: {}\n    description: {}\n",
            i + 1,
            pr.name,
            pr.path.as_deref().unwrap_or("unknown"),
            pr.purpose.as_deref().unwrap_or("none"),
        );
    }
    p += "\nReply with ONLY a JSON object, no prose and no code fences, mapping each project number to a \
          category name or null, like {\"1\": \"Category\", \"2\": null}.";
    p
}

fn parse_reply(text: &str) -> Result<Map<String, Value>> {
    let start = text.find('{').context("no JSON in Claude's reply")?;
    let end = text.rfind('}').context("unterminated JSON in Claude's reply")?;
    match serde_json::from_str(&text[start..=end]).context("Claude's reply was not valid JSON")? {
        Value::Object(m) => Ok(m),
        _ => anyhow::bail!("Claude's reply was not a JSON object"),
    }
}

/// `secretary categorize`: reads the hub's pending list on stdin, prints answers (or nothing) on stdout.
pub fn run() -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let pending: Pending = serde_json::from_str(&input).context("expected the JSON from /api/categorize")?;
    if pending.projects.is_empty() || pending.types.is_empty() {
        return Ok(());
    }
    let backend = Backend::detect()?;
    eprintln!(
        "Categorizing {} project(s) into {} type(s) via {} …",
        pending.projects.len(),
        pending.types.len(),
        backend.describe()
    );
    let mut results = vec![];
    for chunk in pending.projects.chunks(CHUNK) {
        let reply = match backend.ask(&prompt(&pending.types, chunk)).and_then(|t| parse_reply(&t)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("categorize: skipping {} project(s): {e:#}", chunk.len());
                continue; // not marked as seen, so they are retried next time
            }
        };
        for (i, pr) in chunk.iter().enumerate() {
            // Keep only answers that name one of the types exactly (ignoring case).
            let Some(v) = reply.get(&(i + 1).to_string()) else { continue }; // left out: retry next time
            let ty = v
                .as_str()
                .and_then(|n| pending.types.iter().find(|t| t.eq_ignore_ascii_case(n.trim())))
                .cloned();
            eprintln!("  {:<32} {}", crate::ingest::truncate(&pr.name, 30), ty.as_deref().unwrap_or("—"));
            results.push(Answer { slug: pr.slug.clone(), ty });
        }
    }
    if !results.is_empty() {
        println!("{}", serde_json::to_string(&Answers { types_key: pending.types_key, results })?);
    }
    Ok(())
}
