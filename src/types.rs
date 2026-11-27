//! User-defined project types: the Types page (add, rename, delete, assign) and the handlers behind it.

use crate::queries;
use crate::web::{esc, page, with_db};
use axum::{
    extract::{Form, Path},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Json,
};
use rusqlite::{params, Connection};
use serde::Deserialize;

/// `<option>`s for a type picker, with `selected` marked. The empty value means "no type".
pub fn type_options(types: &[queries::ProjectType], selected: Option<&str>) -> String {
    let mut out = String::from(r#"<option value="">— no type —</option>"#);
    for t in types {
        let sel = if selected.is_some_and(|s| s.eq_ignore_ascii_case(&t.name)) { " selected" } else { "" };
        out += &format!(r#"<option value="{}"{sel}>{}</option>"#, t.id, esc(&t.name));
    }
    out
}

pub async fn types_page() -> Response {
    with_db(|conn| {
        let types = queries::list_types(conn)?;
        let projects = queries::list_projects(conn)?;
        let mut list = String::new();
        for t in &types {
            list += &format!(
                r#"<li class="row"><form method="post" action="/types/{id}/rename" class="inline">
<input name="name" value="{name}" aria-label="Type name"><button class="ghost">Rename</button></form>
<span class="muted">{n} project{s}</span>
<form method="post" action="/types/{id}/delete" class="inline" onsubmit="return confirm('Delete the type “{js}”? Its projects become untyped.')">
<button class="ghost danger">Delete</button></form></li>"#,
                id = t.id,
                name = esc(&t.name),
                js = esc(&t.name.replace('\\', "").replace('\'', "")),
                n = t.projects,
                s = if t.projects == 1 { "" } else { "s" },
            );
        }
        if list.is_empty() {
            list = r#"<li class="muted">No types yet. Add one, such as “Web app”, “CLI tool” or “Experiment”.</li>"#.into();
        }
        let mut rows = String::new();
        for p in &projects {
            rows += &format!(
                r#"<tr><td><a href="/project/{slug}">{name}</a></td><td class="muted">{last}</td>
<td><select data-slug="{slug}" onchange="setType(this)">{opts}</select> <span class="saved muted">{auto}</span></td></tr>"#,
                slug = esc(&p.slug),
                name = esc(&p.name),
                last = esc(&p.last_activity.as_deref().unwrap_or("").chars().take(10).collect::<String>()),
                opts = type_options(&types, p.type_name.as_deref()),
                auto = if p.type_auto { "auto" } else { "" },
            );
        }
        let body = format!(
            r#"<div class="split"><div class="panel">
<h3>Types</h3>
<form method="post" action="/types/add" class="inline"><input name="name" placeholder="New type, e.g. Web app" required maxlength="60"><button>Add type</button></form>
<ul class="types">{list}</ul>
<h3 style="margin-top:20px">Automatic sorting</h3>
<p class="muted">Projects without a type are sorted into these types automatically, using their descriptions. This happens on
the next sync from a computer that has Claude Code and the <code>secretary</code> binary (every 15 minutes, using that
computer's Claude login). Types picked this way are marked <em>auto</em>. Your own choices are never changed, and a project
you set to “no type” stays that way.</p>
<form method="post" action="/types/redo-auto" class="inline" onsubmit="return confirm('Remove all automatic types? The next sync sorts those projects again.')"><button class="ghost">Redo automatic sorting</button></form>
<p class="muted">Tip: add, rename or remove a type and untyped projects are looked at again.</p>
</div><div>
<h2>Assign projects</h2>
<p class="muted">Changes save as soon as you pick a type.</p>
<table><tr><th>Project</th><th>Last active</th><th>Type</th></tr>{rows}</table>
</div></div>
<script>
async function setType(sel) {{
  const note = sel.nextElementSibling;
  note.textContent = "saving…";
  const r = await fetch("/api/project-type", {{ method: "POST", headers: {{ "Content-Type": "application/json" }},
    body: JSON.stringify({{ slug: sel.dataset.slug, type_id: sel.value ? Number(sel.value) : null }}) }});
  note.textContent = r.ok ? "saved" : "failed";
}}
</script>"#
        );
        Ok(page("Types", &body))
    })
    .await
}

#[derive(Deserialize)]
pub struct NameForm {
    name: String,
}

pub(crate) fn clean_name(name: &str) -> Option<String> {
    let n = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!n.is_empty() && n.chars().count() <= 60).then_some(n)
}

/// Runs a write and redirects back to `to`; a duplicate name or similar error is shown as a plain page.
pub(crate) async fn write_then<F>(to: &'static str, f: F) -> Response
where
    F: FnOnce(&Connection) -> anyhow::Result<()> + Send + 'static,
{
    match tokio::task::spawn_blocking(move || crate::db::open().and_then(|c| f(&c))).await {
        Ok(Ok(())) => Redirect::to(to).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub async fn add(Form(f): Form<NameForm>) -> Response {
    let Some(name) = clean_name(&f.name) else { return Redirect::to("/types").into_response() };
    write_then("/types", move |c| {
        c.execute("INSERT OR IGNORE INTO types(name) VALUES (?)", [name])?;
        Ok(())
    })
    .await
}

pub async fn rename(Path(id): Path<i64>, Form(f): Form<NameForm>) -> Response {
    let Some(name) = clean_name(&f.name) else { return Redirect::to("/types").into_response() };
    write_then("/types", move |c| {
        c.execute("UPDATE types SET name = ? WHERE id = ?", params![name, id])
            .map_err(|_| anyhow::anyhow!("A type with that name already exists."))?;
        Ok(())
    })
    .await
}

pub async fn delete(Path(id): Path<i64>) -> Response {
    write_then("/types", move |c| {
        c.execute("DELETE FROM project_types WHERE type_id = ?", [id])?;
        c.execute("DELETE FROM types WHERE id = ?", [id])?;
        Ok(())
    })
    .await
}

/// Undoes every automatic choice so the next sync sorts those projects again. Types picked by hand,
/// and projects set to "no type" by hand, are kept.
pub async fn redo_auto() -> Response {
    write_then("/types", |c| {
        c.execute(
            "DELETE FROM project_types WHERE EXISTS (SELECT 1 FROM auto_types a
             WHERE a.project_id = project_types.project_id AND a.type_id = project_types.type_id)",
            [],
        )?;
        c.execute("DELETE FROM auto_types", [])?;
        c.execute("DELETE FROM categorize_seen WHERE key <> 'manual'", [])?;
        Ok(())
    })
    .await
}

fn set_type(c: &Connection, slug: &str, type_id: Option<i64>) -> anyhow::Result<()> {
    let pid: i64 = c.query_row("SELECT id FROM projects WHERE slug = ?", [slug], |r| r.get(0))?;
    c.execute("DELETE FROM auto_types WHERE project_id = ?", [pid])?;
    // Clearing a type by hand shouldn't make the categorizer put one straight back.
    if type_id.is_none() {
        c.execute("INSERT OR REPLACE INTO categorize_seen(project_id, key) VALUES (?, 'manual')", [pid])?;
    }
    match type_id {
        Some(t) => {
            c.execute(
                "INSERT INTO project_types(project_id, type_id) VALUES (?1, ?2)
                 ON CONFLICT(project_id) DO UPDATE SET type_id = excluded.type_id",
                params![pid, t],
            )?;
        }
        None => {
            c.execute("DELETE FROM project_types WHERE project_id = ?", [pid])?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct SetType {
    slug: String,
    type_id: Option<i64>,
}

pub async fn api_set_type(Json(b): Json<SetType>) -> Response {
    match tokio::task::spawn_blocking(move || crate::db::open().and_then(|c| set_type(&c, &b.slug, b.type_id))).await {
        Ok(Ok(())) => "ok".into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct TypeForm {
    type_id: String,
}

/// The picker on a project page (a plain form, so it works without JavaScript).
pub async fn project_set_type(Path(slug): Path<String>, Form(f): Form<TypeForm>) -> Response {
    let type_id = f.type_id.parse::<i64>().ok();
    let back = format!("/project/{}", slug);
    match tokio::task::spawn_blocking(move || crate::db::open().and_then(|c| set_type(&c, &slug, type_id))).await {
        Ok(Ok(())) => Redirect::to(&back).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
