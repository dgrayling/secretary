//! Local web dashboard: project status cards, session transcripts, and chat search.

use crate::queries::{self, Project};
use axum::{
    extract::{Path, Query},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::Value;

pub async fn serve(host: std::net::IpAddr, port: u16, ingest: bool) -> anyhow::Result<()> {
    // Keep the database fresh while the dashboard is running.
    if ingest || crate::hub::hub_dir().is_some() {
    std::thread::spawn(move || loop {
        if !ingest {
            // Hub only: catch anything an upload request didn't finish ingesting.
            crate::hub::ingest_hub();
            std::thread::sleep(std::time::Duration::from_secs(600));
            continue;
        }
        if let Ok(mut conn) = crate::db::open() {
            if let Err(e) = crate::ingest::ingest_all(&mut conn) {
                eprintln!("background ingest failed: {e:#}");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
    });
    }

    let app = Router::new()
        .route("/", get(index))
        .route("/project/{slug}", get(project))
        .route("/session/{id}", get(session))
        .route("/search", get(search))
        .route("/api/projects", get(api_projects))
        .route("/connect", get(crate::hub::connect_page))
        .route("/types", get(crate::types::types_page))
        .route("/types/add", axum::routing::post(crate::types::add))
        .route("/types/{id}/rename", axum::routing::post(crate::types::rename))
        .route("/types/{id}/delete", axum::routing::post(crate::types::delete))
        .route("/types/redo-auto", axum::routing::post(crate::types::redo_auto))
        .route("/tags", get(crate::tags::tags_page))
        .route("/tags/add", axum::routing::post(crate::tags::add))
        .route("/tags/{id}/rename", axum::routing::post(crate::tags::rename))
        .route("/tags/{id}/delete", axum::routing::post(crate::tags::delete))
        .route("/tags/{id}/options/add", axum::routing::post(crate::tags::option_add))
        .route("/tag-options/{id}/rename", axum::routing::post(crate::tags::option_rename))
        .route("/tag-options/{id}/delete", axum::routing::post(crate::tags::option_delete))
        .route("/api/project-tag", axum::routing::post(crate::tags::api_set_tag))
        .route("/project/{slug}/tags", axum::routing::post(crate::tags::project_set_tags))
        .route("/api/project-type", axum::routing::post(crate::types::api_set_type))
        .route("/api/categorize", get(crate::categorize::pending).post(crate::categorize::apply))
        .route("/project/{slug}/type", axum::routing::post(crate::types::project_set_type))
        .route("/install.sh", get(crate::hub::install_script))
        .route("/ca.pem", get(crate::hub::ca))
        .route(
            "/api/upload/{host}/{*rel}",
            axum::routing::post(crate::hub::upload).layer(axum::extract::DefaultBodyLimit::max(512 << 20)),
        )
        .route("/api/summaries", axum::routing::post(crate::hub::summaries).layer(axum::extract::DefaultBodyLimit::max(64 << 20)));
    let app = match std::env::var("SECRETARY_PASSWORD").ok().filter(|p| !p.is_empty()) {
        Some(pw) => {
            let expected: &'static str = Box::leak(pw.into_boxed_str());
            app.layer(axum::middleware::from_fn(move |req, next| basic_auth(expected, req, next)))
        }
        None if !host.is_loopback() => {
            anyhow::bail!("refusing to serve on {host} without SECRETARY_PASSWORD set")
        }
        None => app,
    };
    let addr = std::net::SocketAddr::new(host, port);
    println!("Secretary dashboard on http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// HTTP Basic auth: any username, password must equal SECRETARY_PASSWORD.
async fn basic_auth(expected: &'static str, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use base64::Engine;
    let ok = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b.trim()).ok())
        .and_then(|d| String::from_utf8(d).ok())
        .and_then(|d| d.split_once(':').map(|(_, p)| constant_time_eq(p.as_bytes(), expected.as_bytes())))
        .unwrap_or(false);
    if ok {
        return next.run(req).await;
    }
    (StatusCode::UNAUTHORIZED, [(axum::http::header::WWW_AUTHENTICATE, r#"Basic realm="secretary""#)], "login required")
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Runs a blocking DB closure off the async runtime and turns errors into a 500/404 page.
pub(crate) async fn with_db<F>(f: F) -> Response
where
    F: FnOnce(&rusqlite::Connection) -> anyhow::Result<String> + Send + 'static,
{
    let res = tokio::task::spawn_blocking(move || crate::db::open().and_then(|c| f(&c))).await;
    match res {
        Ok(Ok(html)) => Html(html).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, Html(page("Not found", &format!("<p>{}</p>", esc(&format!("{e:#}")))))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn index(Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    with_db(move |conn| {
        let t = queries::totals(conn)?;
        let types = queries::list_types(conn)?;
        let tag_types = crate::tags::list_tag_types(conn)?;
        let tags = crate::tags::project_tags(conn)?;
        let mut body = format!(
            r#"<p class="muted">{} projects · {} sessions · {} messages · ${:.2} total Claude Code spend</p>{}"#,
            t.projects, t.sessions, t.messages, t.cost_usd, search_form("", false)
        );

        // Tag filters: `tag<type id>=<option id>`, or `-` for "not set".
        let tag_filter: Vec<(i64, String)> = tag_types
            .iter()
            .filter_map(|tt| q.get(&format!("tag{}", tt.id)).filter(|v| !v.is_empty()).map(|v| (tt.id, v.clone())))
            .collect();
        let tag_qs: String = tag_filter.iter().map(|(id, v)| format!("&tag{id}={}", url_encode(v))).collect();
        let projects: Vec<Project> = queries::list_projects(conn)?
            .into_iter()
            .filter(|p| {
                tag_filter.iter().all(|(tid, v)| {
                    let have = tags.get(&p.id).and_then(|m| m.get(tid));
                    if v == "-" { have.is_none() } else { have.map(|o| o.to_string()).as_deref() == Some(v.as_str()) }
                })
            })
            .collect();

        // Filter chips: All, each type, Untyped (counts within the current tag filter).
        let untyped = projects.iter().filter(|p| p.type_name.is_none()).count();
        let sel = q.get("type").map(String::as_str).unwrap_or("");
        let chip = |label: &str, value: &str, n: usize| {
            let qs = if value.is_empty() { tag_qs.trim_start_matches('&').to_string() } else { format!("type={}{tag_qs}", url_encode(value)) };
            let href = if qs.is_empty() { "/".to_string() } else { format!("/?{qs}") };
            let on = if sel == value { " on" } else { "" };
            format!(r#"<a class="chip{on}" href="{}">{} <span class="muted">{n}</span></a>"#, esc(&href), esc(label))
        };
        body.push_str(r#"<nav class="chips">"#);
        body.push_str(&chip("All", "", projects.len()));
        for ty in &types {
            let n = projects.iter().filter(|p| p.type_name.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(&ty.name))).count();
            body.push_str(&chip(&ty.name, &ty.name, n));
        }
        if !types.is_empty() {
            body.push_str(&chip("Untyped", "-", untyped));
        }
        body.push_str(r#"<a class="chip ghost" href="/types">Edit types…</a></nav>"#);
        if !tag_types.is_empty() {
            body.push_str(r#"<form class="filters" method="get" action="/">"#);
            if !sel.is_empty() {
                body.push_str(&format!(r#"<input type="hidden" name="type" value="{}">"#, esc(sel)));
            }
            for tt in &tag_types {
                let cur = q.get(&format!("tag{}", tt.id)).map(String::as_str).unwrap_or("");
                let mut opts = format!(r#"<option value="">{}: any</option>"#, esc(&tt.name));
                for o in &tt.options {
                    let s = if cur == o.id.to_string() { " selected" } else { "" };
                    opts += &format!(r#"<option value="{}"{s}>{}: {}</option>"#, o.id, esc(&tt.name), esc(&o.name));
                }
                let s = if cur == "-" { " selected" } else { "" };
                opts += &format!(r#"<option value="-"{s}>{}: not set</option>"#, esc(&tt.name));
                body.push_str(&format!(
                    r#"<select name="tag{}" onchange="this.form.submit()" class="{}">{opts}</select>"#,
                    tt.id,
                    if cur.is_empty() { "" } else { "on" }
                ));
            }
            let clear = if sel.is_empty() { "/".to_string() } else { format!("/?type={}", url_encode(sel)) };
            if !tag_filter.is_empty() {
                body.push_str(&format!(r#"<a class="muted" href="{}">clear tag filters</a>"#, esc(&clear)));
            }
            body.push_str(r#"<noscript><button>Filter</button></noscript><a class="chip ghost" href="/tags">Edit tags…</a></form>"#);
        }

        let grid = |ps: Vec<&Project>| {
            let mut g = String::from(r#"<div class="grid">"#);
            for p in ps {
                g.push_str(&card(p, &crate::tags::tag_chips(&crate::tags::tags_of(&tag_types, &tags, p.id))));
            }
            g + "</div>"
        };
        let of_type = |name: Option<&str>| -> Vec<&Project> {
            projects
                .iter()
                .filter(|p| match (name, p.type_name.as_deref()) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    _ => false,
                })
                .collect()
        };
        if sel == "-" {
            body.push_str(&grid(of_type(None)));
        } else if !sel.is_empty() {
            body.push_str(&grid(of_type(Some(sel))));
        } else if types.is_empty() || !tag_filter.is_empty() {
            body.push_str(&grid(projects.iter().collect()));
        } else {
            // Grouped by type, then the untyped ones.
            for ty in &types {
                let ps = of_type(Some(&ty.name));
                if !ps.is_empty() {
                    body.push_str(&format!(r#"<h2 class="group">{} <span class="muted">{}</span></h2>"#, esc(&ty.name), ps.len()));
                    body.push_str(&grid(ps));
                }
            }
            let ps = of_type(None);
            if !ps.is_empty() {
                body.push_str(&format!(r#"<h2 class="group">Untyped <span class="muted">{}</span></h2>"#, ps.len()));
                body.push_str(&grid(ps));
            }
        }
        Ok(page("Projects", &body))
    })
    .await
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn card(p: &Project, tags: &str) -> String {
    let s = p.summary.as_ref();
    let get = |k: &str| s.and_then(|s| s[k].as_str()).unwrap_or("");
    let state = if s.is_some() { get("state") } else { "unsummarized" };
    format!(
        r#"<a class="card" href="/project/{slug}">
  <div class="row"><h3>{name}</h3><span class="badge {state}">{state}</span></div>
  <p>{purpose}</p><p class="muted">{status}</p>{tags}
  <div class="foot">{ty}{last} · {n} sessions</div></a>"#,
        ty = p.type_name.as_deref().map(|t| format!("{} · ", esc(t))).unwrap_or_default(),
        slug = esc(&p.slug),
        name = esc(&p.name),
        state = esc(state),
        purpose = esc(get("purpose")),
        status = esc(get("status")),
        last = esc(&day(p.last_activity.as_deref())),
        n = p.session_count,
    )
}

async fn project(Path(slug): Path<String>) -> Response {
    with_db(move |conn| {
        let p = queries::find_project(conn, &slug)?;
        let get = |k: &str| p.summary.as_ref().and_then(|s| s[k].as_str()).unwrap_or("").to_owned();
        let mut body = format!(
            r#"<p class="muted">{path}</p>"#,
            path = esc(p.path.as_deref().unwrap_or(""))
        );
        let types = queries::list_types(conn)?;
        body.push_str(&format!(
            r#"<form method="post" action="/project/{slug}/type" class="inline"><label>Type</label>
<select name="type_id" onchange="this.form.submit()">{opts}</select><noscript><button>Save</button></noscript>
<a class="muted" href="/types">edit types</a></form>"#,
            slug = esc(&p.slug),
            opts = crate::types::type_options(&types, p.type_name.as_deref()),
        ));
        let tag_types = crate::tags::list_tag_types(conn)?;
        if !tag_types.is_empty() {
            let tags = crate::tags::project_tags(conn)?;
            let mine = tags.get(&p.id);
            let mut pickers = String::new();
            for tt in &tag_types {
                pickers += &format!(
                    r#"<label>{name}</label><select name="tag{id}" onchange="this.form.submit()">{opts}</select>"#,
                    name = esc(&tt.name),
                    id = tt.id,
                    opts = crate::tags::tag_options_html(tt, mine.and_then(|m| m.get(&tt.id)).copied()),
                );
            }
            body.push_str(&format!(
                r#"<form method="post" action="/project/{slug}/tags" class="inline wrap">{pickers}<noscript><button>Save</button></noscript>
<a class="muted" href="/tags">edit tags</a></form>"#,
                slug = esc(&p.slug),
            ));
        }
        // Summary and sessions side by side on wide screens.
        body.push_str(r#"<div class="split"><div>"#);
        if p.summary.is_some() {
            body.push_str(&format!(
                r#"<div class="panel"><div class="row"><h3>Purpose</h3><span class="badge {st}">{st}</span></div><p>{}</p>
<h3>Status</h3><p>{}</p><h3>Last worked on</h3><p>{}</p>"#,
                esc(&get("purpose")),
                esc(&get("status")),
                esc(&get("last_worked_on")),
                st = esc(&get("state")),
            ));
            let steps: Vec<String> = p.summary.as_ref().and_then(|s| s["next_steps"].as_array()).into_iter().flatten()
                .filter_map(Value::as_str).map(|x| format!("<li>{}</li>", esc(x))).collect();
            if !steps.is_empty() {
                body.push_str(&format!("<h3>Next steps</h3><ul>{}</ul>", steps.join("")));
            }
            body.push_str(&format!(r#"<p class="muted">Summary generated {}</p></div>"#, esc(p.summary_at.as_deref().unwrap_or("?"))));
        } else {
            body.push_str(r#"<div class="panel"><p>No summary yet. Run <code>secretary summarize</code>.</p></div>"#);
        }
        body.push_str(&search_form_project(&p.name));
        body.push_str("</div><div><h2>Sessions</h2><table><tr><th>Last active</th><th>Title</th><th>Branch</th><th>Prompts</th><th>Cost</th></tr>");
        for s in queries::project_sessions(conn, p.id, 500)? {
            body.push_str(&format!(
                r#"<tr><td>{}</td><td><a href="/session/{}">{}</a></td><td>{}</td><td>{}</td><td>{}</td></tr>"#,
                esc(&day(s.ended_at.as_deref())),
                esc(&s.id),
                esc(s.title.as_deref().unwrap_or("untitled")),
                esc(s.git_branch.as_deref().unwrap_or("")),
                s.prompts,
                s.cost_usd.map(|c| format!("${c:.2}")).unwrap_or_default()
            ));
        }
        body.push_str("</table></div></div>");
        Ok(page(&p.name, &body))
    })
    .await
}

#[derive(Deserialize)]
struct SessionQuery {
    tools: Option<String>,
}

async fn session(Path(id): Path<String>, Query(q): Query<SessionQuery>) -> Response {
    with_db(move |conn| {
        let tools = q.tools.is_some();
        let s = queries::find_session(conn, &id)?;
        let p = queries::find_project(conn, &s.project).ok();
        let mut body = format!(
            r#"<p class="muted"><a href="/project/{}">{}</a> · {} → {} · {}</p><p><a href="?{}">{}</a></p>"#,
            esc(p.as_ref().map(|p| p.slug.as_str()).unwrap_or("")),
            esc(&s.project),
            esc(s.started_at.as_deref().unwrap_or("?")),
            esc(s.ended_at.as_deref().unwrap_or("?")),
            esc(&s.id),
            if tools { "" } else { "tools=1" },
            if tools { "Hide tool calls" } else { "Show tool calls" },
        );
        for m in queries::session_messages(conn, &s.id, tools)? {
            body.push_str(&format!(
                r#"<div class="msg {kind}{side}"><div class="who">{label} <span class="muted">{ts}</span></div><pre>{text}</pre></div>"#,
                kind = esc(&m.kind),
                side = if m.sidechain { " side" } else { "" },
                label = match m.kind.as_str() { "prompt" => "You", "response" => "Claude", "tool_use" => "Tool call", _ => "Tool output" },
                ts = esc(m.timestamp.as_deref().unwrap_or("")),
                text = esc(&m.text),
            ));
        }
        Ok(page(s.title.as_deref().unwrap_or("Session"), &body))
    })
    .await
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
    project: Option<String>,
    tools: Option<String>,
}

async fn search(Query(q): Query<SearchQuery>) -> Response {
    with_db(move |conn| {
        let text = q.q.unwrap_or_default();
        let tools = q.tools.is_some();
        let project = q.project.filter(|p| !p.is_empty());
        let mut body = search_form(&text, tools);
        if let Some(p) = &project {
            body.push_str(&format!(r#"<p class="muted">In project: {}</p>"#, esc(p)));
        }
        let hits = queries::search(conn, &text, project.as_deref(), tools, 100)?;
        body.push_str(&format!(r#"<p class="muted">{} results</p>"#, hits.len()));
        for h in hits {
            body.push_str(&format!(
                r#"<a class="hit" href="/session/{id}{tq}"><div class="muted">{proj} · {title} · {kind} · {day}</div><div>{snip}</div></a>"#,
                id = esc(&h.session_id),
                tq = if tools { "?tools=1" } else { "" },
                proj = esc(&h.project),
                title = esc(h.session_title.as_deref().unwrap_or("untitled")),
                kind = esc(&h.kind),
                day = esc(&day(h.timestamp.as_deref())),
                snip = queries::highlight(&esc(&h.snippet), "<mark>", "</mark>"),
            ));
        }
        Ok(page("Search", &body))
    })
    .await
}

async fn api_projects() -> Response {
    match tokio::task::spawn_blocking(|| crate::db::open().and_then(|c| queries::list_projects(&c))).await {
        Ok(Ok(p)) => Json(p).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn search_form(q: &str, tools: bool) -> String {
    format!(
        r#"<form action="/search" class="search"><input name="q" value="{}" placeholder="Search all chats…" autofocus>
<label><input type="checkbox" name="tools" {}> include tool calls</label><button>Search</button></form>"#,
        esc(q),
        if tools { "checked" } else { "" }
    )
}

fn search_form_project(name: &str) -> String {
    format!(
        r#"<form action="/search" class="search"><input type="hidden" name="project" value="{}"><input name="q" placeholder="Search this project's chats…"><button>Search</button></form>"#,
        esc(name)
    )
}

fn day(ts: Option<&str>) -> String {
    ts.map(|t| t.chars().take(10).collect()).unwrap_or_else(|| "?".into())
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{t} · Secretary</title><style>{CSS}</style></head>
<body><header><div class="row"><a href="/" class="brand">Secretary</a><span class="nav"><a href="/types" class="muted">Types</a><a href="/tags" class="muted">Tags</a><a href="/connect" class="muted">Add a computer</a></span></div><h1>{t}</h1></header><main>{body}</main></body></html>"#,
        t = esc(title)
    )
}

const CSS: &str = r#"
:root { --bg:#f7f7f5; --fg:#1d1d1b; --muted:#6b6b66; --card:#fff; --line:#e4e4df; --accent:#c96442; }
@media (prefers-color-scheme: dark) { :root { --bg:#191918; --fg:#ecebe7; --muted:#9a9993; --card:#242422; --line:#363633; } }
* { box-sizing:border-box } body { margin:0; font:15px/1.5 system-ui,-apple-system,sans-serif; background:var(--bg); color:var(--fg) }
header { padding:20px 32px 0 } .brand { color:var(--accent); font-weight:600; text-decoration:none } h1 { margin:4px 0 0; font-size:26px }
main { padding:16px 32px 48px } a { color:inherit } .muted { color:var(--muted) } h3 { margin:12px 0 4px; font-size:15px }
.grid { display:grid; grid-template-columns:repeat(auto-fill,minmax(320px,1fr)); gap:14px; margin-top:16px }
.card, .panel, .hit { display:block; background:var(--card); border:1px solid var(--line); border-radius:10px; padding:14px 16px; text-decoration:none }
.card:hover, .hit:hover { border-color:var(--accent) } .card h3 { margin:0 } .card p { margin:6px 0; font-size:14px }
.row { display:flex; justify-content:space-between; align-items:center; gap:8px } .foot { font-size:12px; color:var(--muted); margin-top:8px }
.badge { font-size:11px; padding:2px 8px; border-radius:99px; border:1px solid var(--line); white-space:nowrap }
.badge.active { background:#2e7d3222; border-color:#2e7d32; } .badge.paused { background:#b2800022; border-color:#b28000 }
.badge.finished { background:#1565c022; border-color:#1565c0 } .badge.abandoned { opacity:.6 }
.search { display:flex; gap:8px; align-items:center; margin:16px 0 } .search input[name=q] { flex:1; padding:8px 10px; border-radius:8px; border:1px solid var(--line); background:var(--card); color:var(--fg); font:inherit }
button { padding:8px 14px; border-radius:8px; border:0; background:var(--accent); color:#fff; font:inherit; cursor:pointer } label { font-size:13px; color:var(--muted) }
table { width:100%; border-collapse:collapse; font-size:14px } td, th { text-align:left; padding:6px 8px; border-bottom:1px solid var(--line) }
.msg { margin:10px 0; padding:10px 14px; border-radius:10px; background:var(--card); border:1px solid var(--line) } .msg.prompt { border-left:3px solid var(--accent) }
.msg.tool_use, .msg.tool_result { font-size:12px; opacity:.75 } .msg.side { margin-left:32px } .who { font-size:12px; font-weight:600; margin-bottom:4px }
pre { white-space:pre-wrap; word-wrap:break-word; margin:0; font:inherit } .msg.tool_use pre, .msg.tool_result pre { font-family:ui-monospace,monospace }
.split { display:grid; grid-template-columns:minmax(320px,1fr) minmax(0,2fr); gap:20px; align-items:start; margin-top:12px }
.split h2 { margin-top:0 } @media (max-width:900px) { .split { grid-template-columns:1fr } }
.nav { display:flex; gap:16px } .chips { display:flex; flex-wrap:wrap; gap:8px; margin:4px 0 8px }
.chip { padding:4px 12px; border-radius:99px; border:1px solid var(--line); background:var(--card); text-decoration:none; font-size:13px }
.chip.on { border-color:var(--accent); background:#c9644222 } .chip:hover { border-color:var(--accent) } .chip.ghost { background:none }
h2.group { font-size:17px; margin:28px 0 0 } h2.group + .grid { margin-top:10px }
form.inline { display:inline-flex; gap:8px; align-items:center; margin:4px 0 } select, form.inline input { padding:6px 8px; border-radius:8px; border:1px solid var(--line); background:var(--card); color:var(--fg); font:inherit }
button.ghost { background:none; color:var(--fg); border:1px solid var(--line); padding:5px 10px } button.danger { color:#c62828 }
ul.types { list-style:none; padding:0; margin:12px 0 0 } ul.types li { padding:6px 0; border-bottom:1px solid var(--line); flex-wrap:wrap }
pre.cmd { font-family:ui-monospace,monospace; background:var(--bg); border:1px solid var(--line); border-radius:8px; padding:10px 12px; margin:8px 0 }
.tags { display:flex; flex-wrap:wrap; gap:6px; margin-top:8px } .tag { font-size:12px; padding:1px 8px; border-radius:99px; border:1px solid var(--line); background:var(--bg) }
.filters { display:flex; flex-wrap:wrap; gap:8px; align-items:center; margin:4px 0 8px } .filters select { font-size:13px; padding:4px 8px } .filters select.on { border-color:var(--accent); background:#c9644222 }
form.inline.wrap { flex-wrap:wrap; margin-left:16px } form.stack { display:flex; flex-direction:column; gap:8px } form.stack input { padding:8px 10px; border-radius:8px; border:1px solid var(--line); background:var(--bg); color:var(--fg); font:inherit }
.tagdef { margin-top:14px } .tagdef input.strong { font-weight:600 } .scroll { overflow-x:auto }
.hit { margin:8px 0 } mark { background:#c9644255; color:inherit; border-radius:3px }
"#;
