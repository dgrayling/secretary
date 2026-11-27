mod categorize;
mod db;
mod hub;
mod ingest;
mod mcp;
mod queries;
mod summarize;
mod tags;
mod types;
mod web;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::io::Read;

/// Keeps a database of your Claude Code chats and tells you what each project is for and where it stands.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Import new Claude Code transcripts into the database (incremental).
    Ingest {
        /// Called from a Claude Code hook: drain the hook's JSON on stdin and stay quiet.
        #[arg(long)]
        hook: bool,
    },
    /// Show all projects, or one project's purpose, status and recent sessions.
    Status { project: Option<String> },
    /// Generate or refresh project summaries with Claude (only changed projects unless --force).
    Summarize {
        project: Option<String>,
        #[arg(long)]
        force: bool,
        /// Parallel Claude calls.
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },
    /// Full-text search across all chats.
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(short, long)]
        project: Option<String>,
        /// Also search tool calls and tool output.
        #[arg(long)]
        tools: bool,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: i64,
    },
    /// Print one session's conversation.
    Show {
        session_id: String,
        #[arg(long)]
        tools: bool,
    },
    /// Run the web dashboard.
    Serve {
        #[arg(long, default_value_t = 7777)]
        port: u16,
        /// Address to listen on. Anything other than loopback requires SECRETARY_PASSWORD.
        #[arg(long, default_value = "127.0.0.1")]
        host: std::net::IpAddr,
        /// Don't re-ingest local transcripts every 60s (for a host that only serves a pushed copy).
        #[arg(long)]
        no_ingest: bool,
    },
    /// Pick a type for each project in the hub's JSON on stdin, using Claude; prints the answers as JSON
    /// (secretary-sync fetches /api/categorize, pipes it through this and posts the result back).
    Categorize,
    /// Print all project summaries as JSON (secretary-sync uploads this to the hub).
    ExportSummaries,
    /// Run as an MCP server on stdio (for Claude Code / Claude Desktop).
    Mcp,
    /// Print the Claude Code settings snippet that keeps the database updated automatically.
    HookConfig,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Ingest { hook } => {
            if hook {
                let _ = std::io::stdin().read_to_end(&mut Vec::new());
            }
            let mut conn = db::open()?;
            let s = ingest::ingest_all(&mut conn)?;
            if !hook {
                println!(
                    "Scanned {} files; {} changed; {} new messages. DB: {}",
                    s.files_scanned, s.files_changed, s.messages_added, db::db_path().display()
                );
            }
        }
        Cmd::Status { project: None } => {
            let conn = db::open()?;
            for p in queries::list_projects(&conn)? {
                let get = |k: &str| p.summary.as_ref().and_then(|s| s[k].as_str()).unwrap_or("").to_owned();
                let state = if p.summary.is_some() { get("state") } else { "-".into() };
                println!(
                    "{:<34} {:<12} {}  {}",
                    ingest::truncate(&p.name, 32),
                    state,
                    p.last_activity.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
                    ingest::truncate(&get("purpose"), 90)
                );
            }
        }
        Cmd::Status { project: Some(q) } => {
            let conn = db::open()?;
            let p = queries::find_project(&conn, &q)?;
            println!("{}  ({})\n", p.name, p.path.as_deref().unwrap_or("?"));
            println!("{}", queries::summary_text(&p));
            println!("Recent sessions:");
            for s in queries::project_sessions(&conn, p.id, 8)? {
                println!(
                    "  {}  {}  {} ({} prompts)",
                    &s.id[..8],
                    s.ended_at.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
                    s.title.as_deref().unwrap_or("untitled"),
                    s.prompts
                );
            }
        }
        Cmd::Summarize { project, force, jobs } => {
            let mut conn = db::open()?;
            ingest::ingest_all(&mut conn)?;
            summarize::run(&conn, &summarize::Options { project, force, jobs })?;
        }
        Cmd::Search { query, project, tools, limit } => {
            let conn = db::open()?;
            let hits = queries::search(&conn, &query.join(" "), project.as_deref(), tools, limit)?;
            if hits.is_empty() {
                println!("No matches.");
            }
            for h in hits {
                println!(
                    "{}  {} / {}  [{} {}]\n    {}\n",
                    &h.session_id[..8],
                    h.project,
                    h.session_title.as_deref().unwrap_or("untitled"),
                    h.kind,
                    h.timestamp.as_deref().map(|d| &d[..10.min(d.len())]).unwrap_or("?"),
                    queries::highlight(&h.snippet, "\x1b[1;33m", "\x1b[0m").replace('\n', " ")
                );
            }
        }
        Cmd::Show { session_id, tools } => {
            let conn = db::open()?;
            let s = queries::find_session(&conn, &session_id)?;
            println!("{} / {}  ({})\n", s.project, s.title.as_deref().unwrap_or("untitled"), s.id);
            for m in queries::session_messages(&conn, &s.id, tools)? {
                let who = match m.kind.as_str() {
                    "prompt" => "\x1b[1;36mYOU\x1b[0m",
                    "response" => "\x1b[1;35mCLAUDE\x1b[0m",
                    "tool_use" => "\x1b[2mTOOL CALL\x1b[0m",
                    _ => "\x1b[2mTOOL OUTPUT\x1b[0m",
                };
                println!("{who}\n{}\n", m.text.trim());
            }
        }
        Cmd::Serve { port, host, no_ingest } => {
            tokio::runtime::Runtime::new()?.block_on(web::serve(host, port, !no_ingest))?;
        }
        Cmd::ExportSummaries => {
            let conn = db::open()?;
            let mut stmt = conn.prepare(
                "SELECT slug, name, path, summary, summary_at FROM projects WHERE summary IS NOT NULL",
            )?;
            let rows: Vec<serde_json::Value> = stmt
                .query_map([], |r| {
                    Ok(serde_json::json!({
                        "slug": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?,
                        "path": r.get::<_, Option<String>>(2)?, "summary": r.get::<_, String>(3)?,
                        "summary_at": r.get::<_, Option<String>>(4)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            println!("{}", serde_json::Value::Array(rows));
        }
        Cmd::Categorize => categorize::run()?,
        Cmd::Mcp => mcp::run()?,
        Cmd::HookConfig => {
            let exe = std::env::current_exe()?;
            let snippet = serde_json::json!({
                "hooks": {
                    "SessionEnd": [{ "hooks": [{ "type": "command", "command": format!("{} ingest --hook", exe.display()) }] }],
                    "Stop": [{ "hooks": [{ "type": "command", "command": format!("{} ingest --hook", exe.display()) }] }]
                }
            });
            println!("Merge this into ~/.claude/settings.json:\n\n{}", serde_json::to_string_pretty(&snippet)?);
            println!("\nRegister the MCP server:\n\n  claude mcp add --scope user secretary -- {} mcp", exe.display());
        }
    }
    Ok(())
}
