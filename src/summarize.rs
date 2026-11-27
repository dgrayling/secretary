//! Builds "what is this project / where is it at" summaries with Claude.
//!
//! Backend: the local `claude` CLI by default (`claude -p`, using your Claude Code login), or the
//! Claude API with SECRETARY_BACKEND=api plus ANTHROPIC_API_KEY.

use crate::ingest::{truncate, SUMMARIZER_DIR_NAME};
use crate::queries::{self, Project};
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
const README_NAMES: &[&str] = &["README.md", "README", "readme.md", "README.txt", "CLAUDE.md"];
const MANIFESTS: &[&str] = &[
    "Cargo.toml", "package.json", "pyproject.toml", "go.mod", "platformio.ini",
    "CMakeLists.txt", "project.godot", "manifest.json", "main.tf",
];

const INSTRUCTIONS: &str = r#"You are a personal project secretary. Below is everything known about one of the user's
software projects: files from the project folder, recent git history, and excerpts from their recent
Claude Code sessions in it. Work out what the project is for and where it currently stands.

Reply with ONLY a JSON object, no prose and no code fences, with exactly these keys:
{
  "purpose": "one or two sentences: what this project is and what it is for",
  "state": "one of: active | paused | finished | abandoned | exploratory",
  "status": "two or three sentences on where it currently stands: what works, what is in progress, any blockers",
  "last_worked_on": "one sentence on the most recent piece of work",
  "next_steps": ["up to 4 short, concrete next steps implied by the evidence"]
}
Base everything on the evidence. If something is unclear, say so briefly instead of guessing."#;

pub struct Options {
    pub project: Option<String>,
    pub force: bool,
    pub jobs: usize,
}

struct Job {
    project: Project,
    context: String,
    hash: String,
}

pub fn run(conn: &Connection, opts: &Options) -> Result<()> {
    let projects = match &opts.project {
        Some(q) => vec![queries::find_project(conn, q)?],
        None => queries::list_projects(conn)?,
    };

    let mut jobs = Vec::new();
    for p in projects {
        let context = build_context(conn, &p)?;
        let hash = hex::encode(Sha256::digest(context.as_bytes()));
        let current: Option<String> =
            conn.query_row("SELECT summary_hash FROM projects WHERE id = ?", [p.id], |r| r.get(0))?;
        if !opts.force && current.as_deref() == Some(hash.as_str()) {
            continue;
        }
        jobs.push(Job { project: p, context, hash });
    }
    if jobs.is_empty() {
        println!("All summaries are up to date.");
        return Ok(());
    }
    let backend = Backend::detect()?;
    println!("Summarizing {} project(s) via {} …", jobs.len(), backend.describe());

    // Run the model calls in parallel; write results from this thread.
    let (tx, rx) = std::sync::mpsc::channel();
    let queue = std::sync::Mutex::new(jobs.into_iter());
    std::thread::scope(|scope| {
        for _ in 0..opts.jobs.max(1) {
            let tx = tx.clone();
            let queue = &queue;
            let backend = &backend;
            scope.spawn(move || loop {
                let Some(job) = queue.lock().unwrap().next() else { break };
                let result = backend.complete(&job.context).and_then(|t| parse_summary(&t));
                let _ = tx.send((job, result));
            });
        }
        drop(tx);
        for (job, result) in rx {
            match result {
                Ok(summary) => {
                    let saved = conn.execute(
                        "UPDATE projects SET summary = ?, summary_hash = ?, summary_at = datetime('now') WHERE id = ?",
                        params![summary.to_string(), job.hash, job.project.id],
                    );
                    match saved {
                        Ok(_) => println!(
                            "  ✓ {} — {}",
                            job.project.name,
                            summary.get("state").and_then(Value::as_str).unwrap_or("?")
                        ),
                        Err(e) => println!("  ✗ {}: {e}", job.project.name),
                    }
                }
                Err(e) => println!("  ✗ {}: {e:#}", job.project.name),
            }
        }
    });
    Ok(())
}

/// Gathers the evidence for one project into a single prompt-ready string.
fn build_context(conn: &Connection, p: &Project) -> Result<String> {
    let mut out = format!("# Project: {}\nPath: {}\n", p.name, p.path.as_deref().unwrap_or("(unknown)"));
    if let Some(dir) = p.path.as_deref().map(Path::new).filter(|d| d.is_dir()) {
        for name in README_NAMES.iter().chain(MANIFESTS) {
            let f = dir.join(name);
            if let Ok(text) = std::fs::read_to_string(&f) {
                let max = if README_NAMES.contains(name) { 3000 } else { 1200 };
                out.push_str(&format!("\n## File: {name}\n{}\n", truncate(&text, max)));
            }
        }
        if let Some(listing) = top_level_listing(dir) {
            out.push_str(&format!("\n## Top-level files\n{listing}\n"));
        }
        if let Some(log) = git(dir, &["log", "-n", "15", "--date=short", "--format=%ad %s"]) {
            out.push_str(&format!("\n## Recent commits\n{log}\n"));
        }
        if let Some(st) = git(dir, &["status", "--short"]) {
            let st: String = st.lines().take(30).collect::<Vec<_>>().join("\n");
            out.push_str(&format!("\n## Uncommitted changes\n{}\n", if st.is_empty() { "(clean)" } else { &st }));
        }
    } else {
        out.push_str("\n(Project folder no longer exists on disk.)\n");
    }

    let sessions = queries::project_sessions(conn, p.id, 5)?;
    out.push_str(&format!("\n## Recent Claude Code sessions ({} total)\n", p.session_count));
    for s in sessions {
        out.push_str(&format!(
            "\n### {} ({} → {})\n",
            s.title.as_deref().unwrap_or("untitled"),
            s.started_at.as_deref().unwrap_or("?"),
            s.ended_at.as_deref().unwrap_or("?")
        ));
        let msgs = queries::session_messages(conn, &s.id, false)?;
        let prompts: Vec<_> = msgs.iter().filter(|m| m.kind == "prompt").collect();
        for m in prompts.iter().rev().take(12).rev() {
            out.push_str(&format!("- user: {}\n", truncate(m.text.trim(), 400).replace('\n', " ")));
        }
        if let Some(last) = msgs.iter().rev().find(|m| m.kind == "response") {
            out.push_str(&format!("- last reply from Claude: {}\n", truncate(last.text.trim(), 1200)));
        }
    }
    Ok(out)
}

fn top_level_listing(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names.truncate(60);
    Some(names.join(", "))
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn parse_summary(text: &str) -> Result<Value> {
    let start = text.find('{').ok_or_else(|| anyhow!("no JSON in reply: {}", truncate(text, 200)))?;
    let end = text.rfind('}').ok_or_else(|| anyhow!("unterminated JSON in reply"))?;
    let v: Value = serde_json::from_str(&text[start..=end]).context("reply was not valid JSON")?;
    if v.get("purpose").is_none() || v.get("status").is_none() {
        bail!("reply is missing purpose/status");
    }
    Ok(v)
}

pub(crate) enum Backend {
    Api { key: String, model: String },
    Cli { model: String, workdir: std::path::PathBuf },
}

impl Backend {
    pub(crate) fn detect() -> Result<Self> {
        let model = std::env::var("SECRETARY_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
        let key = std::env::var("ANTHROPIC_API_KEY").ok().filter(|k| !k.is_empty());
        let choice = std::env::var("SECRETARY_BACKEND").unwrap_or_default();
        match (choice.as_str(), key) {
            ("api", None) => bail!("SECRETARY_BACKEND=api but ANTHROPIC_API_KEY is not set"),
            ("api", Some(key)) => Ok(Backend::Api { key, model }),
            _ => {
                // Run the CLI from a dedicated folder so its sessions are excluded from ingestion.
                let workdir = crate::db::db_path().with_file_name(SUMMARIZER_DIR_NAME);
                std::fs::create_dir_all(&workdir)?;
                Ok(Backend::Cli { model, workdir })
            }
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Backend::Api { model, .. } => format!("Claude API ({model})"),
            Backend::Cli { model, .. } => format!("claude CLI ({model})"),
        }
    }

    fn complete(&self, context: &str) -> Result<String> {
        self.ask(&format!("{INSTRUCTIONS}\n\n<project_evidence>\n{context}\n</project_evidence>"))
    }

    /// Sends one prompt and returns the reply text.
    pub(crate) fn ask(&self, prompt: &str) -> Result<String> {
        match self {
            Backend::Api { key, model } => {
                let body = json!({
                    "model": model,
                    "max_tokens": 1500,
                    "messages": [{ "role": "user", "content": prompt }],
                });
                let mut resp = ureq::post("https://api.anthropic.com/v1/messages")
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
                    .send_json(&body)
                    .context("Claude API request failed")?;
                let v: Value = resp.body_mut().read_json()?;
                let text = v["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>();
                Ok(text)
            }
            Backend::Cli { model, workdir } => {
                let mut child = Command::new("claude")
                    .args(["-p", "--model", model])
                    .current_dir(workdir)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .context("could not run `claude` — is Claude Code on your PATH?")?;
                child.stdin.take().unwrap().write_all(prompt.as_bytes())?;
                let out = child.wait_with_output()?;
                if !out.status.success() {
                    // claude prints some errors (e.g. API errors) on stdout rather than stderr.
                    let err = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr });
                    bail!("claude -p failed: {}", truncate(err.trim(), 400));
                }
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
        }
    }
}
