//! Hub mode: other computers upload their transcripts and summaries here, and the dashboard serves the
//! script that sets them up. Enabled when SECRETARY_HUB_DIR is set; uploads are stored as
//! `<hub>/<host>/<slug>/<file>.jsonl`, the same layout as ~/.claude/projects with a host level on top.

use axum::{
    body::Bytes,
    extract::Path,
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use rusqlite::params;
use serde::Deserialize;
use std::path::PathBuf;

const SYNC_SH: &str = include_str!("hub/sync.sh");
const INSTALL_SH: &str = include_str!("hub/install.sh");

pub fn hub_dir() -> Option<PathBuf> {
    std::env::var_os("SECRETARY_HUB_DIR").map(PathBuf::from)
}

/// Re-reads everything in the hub directory (cheap: files already ingested are skipped by offset).
pub fn ingest_hub() {
    let Some(dir) = hub_dir() else { return };
    match crate::db::open().and_then(|mut c| crate::ingest::ingest_root(&mut c, &dir, 1)) {
        Ok(s) if s.messages_added > 0 => println!("hub ingest: {} new messages", s.messages_added),
        Ok(_) => {}
        Err(e) => eprintln!("hub ingest failed: {e:#}"),
    }
}

fn safe_component(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= 200
        && !c.starts_with('.')
        && c.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, msg.to_owned()).into_response()
}

pub async fn upload(Path((host, rel)): Path<(String, String)>, body: Bytes) -> Response {
    let Some(dir) = hub_dir() else { return (StatusCode::NOT_FOUND, "uploads are not enabled").into_response() };
    let parts: Vec<&str> = rel.split('/').collect();
    if !safe_component(&host) || parts.len() < 2 || !parts.iter().all(|c| safe_component(c)) || !rel.ends_with(".jsonl") {
        return bad("invalid host or path");
    }
    let slug = parts[0].to_owned();
    if !crate::ingest::should_ingest_slug(&slug) {
        return "skipped".into_response();
    }
    let path = dir.join(&host).join(&rel);
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("jsonl.part");
        std::fs::write(&tmp, &body)?;
        std::fs::rename(&tmp, &path)?;
        let mut conn = crate::db::open()?;
        crate::ingest::ingest_file(&mut conn, &slug, &path)
    })
    .await;
    match res {
        Ok(Ok(n)) => format!("ok, {n} new messages\n").into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct SummaryIn {
    slug: String,
    name: Option<String>,
    path: Option<String>,
    summary: String,
    summary_at: Option<String>,
}

pub async fn summaries(Json(items): Json<Vec<SummaryIn>>) -> Response {
    if hub_dir().is_none() {
        return (StatusCode::NOT_FOUND, "uploads are not enabled").into_response();
    }
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
        let mut conn = crate::db::open()?;
        let tx = conn.transaction()?;
        let mut n = 0;
        for it in items {
            if !safe_component(&it.slug) || serde_json::from_str::<serde_json::Value>(&it.summary).is_err() {
                continue;
            }
            let at = it.summary_at.unwrap_or_default();
            tx.execute(
                "INSERT OR IGNORE INTO projects(slug, name) VALUES (?1, COALESCE(?2, ?1))",
                params![it.slug, it.name],
            )?;
            // The newest summary wins when several computers have worked on the same project.
            n += tx.execute(
                "UPDATE projects SET summary = ?1, summary_at = ?2, path = COALESCE(path, ?3)
                 WHERE slug = ?4 AND (summary_at IS NULL OR summary_at <= ?2)",
                params![it.summary, at, it.path, it.slug],
            )?;
        }
        tx.commit()?;
        Ok(n)
    })
    .await;
    match res {
        Ok(Ok(n)) => format!("ok, {n} summaries updated\n").into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The address other computers should use: the host the browser (or curl) reached us on.
fn server_url(headers: &HeaderMap) -> String {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .filter(|h| h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')))
        .unwrap_or("pi.local");
    let proto = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).unwrap_or("https");
    let proto = if proto == "http" { "http" } else { "https" };
    format!("{proto}://{host}")
}

fn ca_pem() -> String {
    std::env::var_os("SECRETARY_CA_FILE")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// SHA-256 fingerprint of the CA certificate, formatted like `openssl x509 -fingerprint -sha256`.
fn ca_fingerprint() -> Option<String> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let pem = ca_pem();
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let hex = hex::encode_upper(Sha256::digest(der));
    Some(hex.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":"))
}

pub async fn install_script(headers: HeaderMap) -> Response {
    let server = server_url(&headers);
    let script = INSTALL_SH
        .replace("__SYNC__", SYNC_SH.trim_end())
        .replace("__CA__", &ca_pem())
        .replace("__SERVER__", &server);
    ([(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")], script).into_response()
}

pub async fn ca(_: HeaderMap) -> Response {
    let pem = ca_pem();
    if pem.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/x-pem-file"), (header::CONTENT_DISPOSITION, "attachment; filename=\"secretary-ca.pem\"")],
        pem + "\n",
    )
        .into_response()
}

/// Computers that have uploaded, with the time of their latest upload.
fn connected_hosts() -> Vec<(String, usize, Option<std::time::SystemTime>)> {
    let Some(dir) = hub_dir() else { return vec![] };
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    let mut out = vec![];
    for e in rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
        let (mut files, mut latest) = (0, None);
        for f in walkdir::WalkDir::new(e.path()).into_iter().filter_map(|f| f.ok()) {
            if f.path().extension().is_some_and(|x| x == "jsonl") {
                files += 1;
                let m = f.metadata().ok().and_then(|m| m.modified().ok());
                if m > latest {
                    latest = m;
                }
            }
        }
        out.push((e.file_name().to_string_lossy().into_owned(), files, latest));
    }
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

fn ago(t: Option<std::time::SystemTime>) -> String {
    let Some(secs) = t.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()) else { return "never".into() };
    match secs {
        0..=89 => "just now".into(),
        90..=5399 => format!("{} min ago", secs / 60),
        5400..=172_799 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86400),
    }
}

fn verify_block(server: &str) -> String {
    let Some(fp) = ca_fingerprint() else { return String::new() };
    let esc = crate::web::esc;
    let steps = format!(
        "curl -fsSk {server}/ca.pem -o /tmp/secretary-ca.pem\n\
         openssl x509 -in /tmp/secretary-ca.pem -noout -fingerprint -sha256\n\
         # only if the fingerprint matches the one above:\n\
         curl -fsS --cacert /tmp/secretary-ca.pem {server}/install.sh | sh"
    );
    format!(
        r#"<h3 style="margin-top:20px">Check before you run it</h3>
<p class="muted">The quick command trusts whichever device answers at this address on your network. To make sure
you are talking to this server, check that its certificate authority has this SHA-256 fingerprint:</p>
<pre class="cmd">{fp}</pre>
<pre class="cmd">{steps}</pre>
<p class="muted">On a computer that already trusts this certificate authority, just leave out <code>-k</code>.
Using the IP address instead of <code>pi.local</code> is also harder to spoof.</p>"#,
        fp = esc(&fp),
        steps = esc(&steps)
    )
}

pub async fn connect_page(headers: HeaderMap) -> Response {
    let server = server_url(&headers);
    let hosts = tokio::task::spawn_blocking(connected_hosts).await.unwrap_or_default();
    let esc = crate::web::esc;
    let mut rows = String::new();
    for (h, files, latest) in &hosts {
        rows += &format!("<tr><td>{}</td><td>{files}</td><td>{}</td></tr>", esc(h), ago(*latest));
    }
    if rows.is_empty() {
        rows = r#"<tr><td colspan="3" class="muted">No computers have uploaded yet.</td></tr>"#.into();
    }
    let cmd = format!("curl -fsSk {server}/install.sh | sh");
    let body = format!(
        r#"<div class="split"><div class="panel">
<h3>Install on a Mac or Linux computer</h3>
<p>Run this in a terminal on the other computer. It installs a small script that uploads that computer's
Claude Code chats here every 15 minutes, and runs it once straight away.</p>
<pre class="cmd" id="cmd">{cmd}</pre>
<p><button onclick="navigator.clipboard.writeText(document.getElementById('cmd').textContent);this.textContent='Copied'">Copy command</button>
<a href="/install.sh" download="secretary-install.sh">or download the script</a></p>
<p class="muted">The script needs <code>curl</code>. <code>-k</code> is only used to fetch the installer. Later uploads check
this server's certificate against the bundled authority (<a href="/ca.pem">download it</a> to trust it in a browser).
Project summaries are uploaded too, if that computer has the <code>secretary</code> binary and Claude Code installed.
Windows isn't supported.</p>
{verify}
<p class="muted">To remove it: <code>curl -fsSk {server}/install.sh | sh -s uninstall</code></p>
</div>
<div><h3>Connected computers</h3>
<table><tr><th>Computer</th><th>Transcript files</th><th>Last upload</th></tr>{rows}</table></div></div>"#,
        cmd = esc(&cmd),
        server = esc(&server),
        verify = verify_block(&server),
    );
    Html(crate::web::page("Add a computer", &body)).into_response()
}
