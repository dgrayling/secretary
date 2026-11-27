//! Minimal MCP server over stdio (JSON-RPC 2.0, newline-delimited).
//! Register with: claude mcp add --scope user secretary -- /path/to/secretary mcp

use crate::{ingest, queries};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub fn run() -> Result<()> {
    let mut conn = crate::db::open()?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue }; // notification
        let method = req["method"].as_str().unwrap_or("");
        let reply = match method {
            "initialize" => Ok(json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "secretary", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Knows every project the user has worked on with Claude Code: what each is for, \
                    its current status, and the full history of their Claude Code chats (full-text searchable)."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(call_tool(&mut conn, &req["params"])),
            _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
        };
        let msg = match reply {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        };
        writeln!(stdout, "{msg}")?;
        stdout.flush()?;
    }
    Ok(())
}

fn tools() -> Value {
    json!([
        {
            "name": "list_projects",
            "description": "List all projects worked on with Claude Code, most recent first, with state and a one-line purpose.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "project_status",
            "description": "What a project is for, its current status, what was last worked on, next steps, and recent sessions.",
            "inputSchema": {
                "type": "object",
                "properties": { "project": { "type": "string", "description": "Project name, path, or part of one" } },
                "required": ["project"]
            }
        },
        {
            "name": "search_chats",
            "description": "Full-text search across all Claude Code chat history. Returns matching snippets with session ids.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Words to search for; append * for prefix match" },
                    "project": { "type": "string", "description": "Optional project to restrict to" },
                    "include_tools": { "type": "boolean", "description": "Also search tool calls and outputs (default false)" },
                    "limit": { "type": "integer", "description": "Max results (default 20)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "get_session",
            "description": "Read the conversation of one Claude Code session (user prompts and Claude replies).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session id or unique prefix" },
                    "max_messages": { "type": "integer", "description": "Keep only the last N messages (default 60)" }
                },
                "required": ["session_id"]
            }
        },
        {
            "name": "refresh",
            "description": "Import any new Claude Code transcripts into the database now.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn call_tool(conn: &mut Connection, params: &Value) -> Value {
    let args = &params["arguments"];
    let result = match params["name"].as_str().unwrap_or("") {
        "list_projects" => list_projects(conn),
        "project_status" => project_status(conn, args["project"].as_str().unwrap_or("")),
        "search_chats" => search(conn, args),
        "get_session" => get_session(conn, args),
        "refresh" => ingest::ingest_all(conn).map(|s| {
            format!("Scanned {} files; {} changed; {} new messages.", s.files_scanned, s.files_changed, s.messages_added)
        }),
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    };
    match result {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
        Err(e) => json!({ "content": [{ "type": "text", "text": format!("Error: {e:#}") }], "isError": true }),
    }
}

fn list_projects(conn: &Connection) -> Result<String> {
    let mut out = String::new();
    for p in queries::list_projects(conn)? {
        let get = |k: &str| p.summary.as_ref().and_then(|s| s[k].as_str()).unwrap_or("").to_owned();
        out.push_str(&format!(
            "- {} [{}] last active {} — {}\n",
            p.name,
            if get("state").is_empty() { "unsummarized".into() } else { get("state") },
            p.last_activity.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
            get("purpose")
        ));
    }
    Ok(out)
}

fn project_status(conn: &Connection, q: &str) -> Result<String> {
    let p = queries::find_project(conn, q)?;
    let mut out = format!(
        "{} ({})\n{}\nRecent sessions:\n",
        p.name,
        p.path.as_deref().unwrap_or("?"),
        queries::summary_text(&p)
    );
    for s in queries::project_sessions(conn, p.id, 8)? {
        out.push_str(&format!(
            "- {} {} — {} ({} prompts)\n",
            &s.id[..8],
            s.ended_at.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
            s.title.as_deref().unwrap_or("untitled"),
            s.prompts
        ));
    }
    Ok(out)
}

fn search(conn: &Connection, args: &Value) -> Result<String> {
    let hits = queries::search(
        conn,
        args["query"].as_str().unwrap_or(""),
        args["project"].as_str(),
        args["include_tools"].as_bool().unwrap_or(false),
        args["limit"].as_i64().unwrap_or(20),
    )?;
    if hits.is_empty() {
        return Ok("No matches.".into());
    }
    Ok(hits
        .iter()
        .map(|h| {
            format!(
                "- [{}] {} / {} ({}, {}): {}",
                &h.session_id[..8],
                h.project,
                h.session_title.as_deref().unwrap_or("untitled"),
                h.kind,
                h.timestamp.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
                queries::highlight(&h.snippet, "**", "**").replace('\n', " ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn get_session(conn: &Connection, args: &Value) -> Result<String> {
    let s = queries::find_session(conn, args["session_id"].as_str().unwrap_or(""))?;
    let max = args["max_messages"].as_u64().unwrap_or(60) as usize;
    let msgs = queries::session_messages(conn, &s.id, false)?;
    let skip = msgs.len().saturating_sub(max);
    let mut out = format!(
        "Session {} — {} / {}\n{} → {}\n",
        s.id,
        s.project,
        s.title.as_deref().unwrap_or("untitled"),
        s.started_at.as_deref().unwrap_or("?"),
        s.ended_at.as_deref().unwrap_or("?")
    );
    if skip > 0 {
        out.push_str(&format!("({skip} earlier messages omitted)\n"));
    }
    for m in &msgs[skip..] {
        let who = if m.kind == "prompt" { "USER" } else { "CLAUDE" };
        out.push_str(&format!("\n{who}: {}\n", ingest::truncate(&m.text, 3000)));
    }
    Ok(out)
}
