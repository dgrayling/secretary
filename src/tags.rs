//! Tags: user-defined tag types (e.g. "Status", "Language"), each with a fixed list of options
//! (e.g. Idea / In progress / Done). A project has at most one option per tag type.

use crate::types::{clean_name, write_then};
use crate::web::{esc, page, with_db};
use axum::{
    extract::{Form, Path},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::collections::HashMap;

pub struct TagOption {
    pub id: i64,
    pub name: String,
    pub projects: i64,
}

pub struct TagType {
    pub id: i64,
    pub name: String,
    pub options: Vec<TagOption>,
}

/// project id → (tag type id → option id)
pub type ProjectTags = HashMap<i64, HashMap<i64, i64>>;

pub fn list_tag_types(c: &Connection) -> anyhow::Result<Vec<TagType>> {
    let mut types: Vec<TagType> = c
        .prepare("SELECT id, name FROM tag_types ORDER BY name COLLATE NOCASE")?
        .query_map([], |r| Ok(TagType { id: r.get(0)?, name: r.get(1)?, options: vec![] }))?
        .collect::<Result<_, _>>()?;
    let mut stmt = c.prepare(
        "SELECT o.id, o.name, (SELECT COUNT(*) FROM project_tags pt WHERE pt.option_id = o.id)
         FROM tag_options o WHERE o.tag_type_id = ? ORDER BY o.position, o.id",
    )?;
    for t in &mut types {
        t.options = stmt
            .query_map([t.id], |r| Ok(TagOption { id: r.get(0)?, name: r.get(1)?, projects: r.get(2)? }))?
            .collect::<Result<_, _>>()?;
    }
    Ok(types)
}

pub fn project_tags(c: &Connection) -> anyhow::Result<ProjectTags> {
    let mut out: ProjectTags = HashMap::new();
    let mut stmt = c.prepare("SELECT project_id, tag_type_id, option_id FROM project_tags")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?;
    for row in rows {
        let (p, t, o) = row?;
        out.entry(p).or_default().insert(t, o);
    }
    Ok(out)
}

/// The project's tags as (tag type, option) names, in tag-type order.
pub fn tags_of<'a>(types: &'a [TagType], tags: &ProjectTags, project_id: i64) -> Vec<(&'a str, &'a str)> {
    let Some(mine) = tags.get(&project_id) else { return vec![] };
    types
        .iter()
        .filter_map(|t| {
            let oid = mine.get(&t.id)?;
            let o = t.options.iter().find(|o| o.id == *oid)?;
            Some((t.name.as_str(), o.name.as_str()))
        })
        .collect()
}

/// `<option>`s for one tag type's picker; the empty value means "not set".
pub fn tag_options_html(t: &TagType, selected: Option<i64>) -> String {
    let mut out = String::from(r#"<option value="">—</option>"#);
    for o in &t.options {
        let sel = if selected == Some(o.id) { " selected" } else { "" };
        out += &format!(r#"<option value="{}"{sel}>{}</option>"#, o.id, esc(&o.name));
    }
    out
}

/// Small chips for a project card.
pub fn tag_chips(tags: &[(&str, &str)]) -> String {
    if tags.is_empty() {
        return String::new();
    }
    let chips: String = tags
        .iter()
        .map(|(t, o)| format!(r#"<span class="tag" title="{t}"><span class="muted">{t}:</span> {o}</span>"#, t = esc(t), o = esc(o)))
        .collect();
    format!(r#"<div class="tags">{chips}</div>"#)
}

pub async fn tags_page() -> Response {
    with_db(|conn| {
        let types = list_tag_types(conn)?;
        let tags = project_tags(conn)?;
        let projects = crate::queries::list_projects(conn)?;

        let mut defs = String::new();
        for t in &types {
            let mut opts = String::new();
            for o in &t.options {
                opts += &format!(
                    r#"<li class="row"><form method="post" action="/tag-options/{id}/rename" class="inline">
<input name="name" value="{name}" aria-label="Option name"><button class="ghost">Rename</button></form>
<span class="muted">{n} project{s}</span>
<form method="post" action="/tag-options/{id}/delete" class="inline" onsubmit="return confirm('Delete this option? Projects using it lose this tag.')">
<button class="ghost danger">Delete</button></form></li>"#,
                    id = o.id,
                    name = esc(&o.name),
                    n = o.projects,
                    s = if o.projects == 1 { "" } else { "s" },
                );
            }
            if opts.is_empty() {
                opts = r#"<li class="muted">No options yet.</li>"#.into();
            }
            defs += &format!(
                r#"<div class="panel tagdef"><div class="row">
<form method="post" action="/tags/{id}/rename" class="inline"><input name="name" value="{name}" aria-label="Tag type name" class="strong"><button class="ghost">Rename</button></form>
<form method="post" action="/tags/{id}/delete" class="inline" onsubmit="return confirm('Delete the tag type and all its options? Projects lose this tag.')"><button class="ghost danger">Delete</button></form></div>
<ul class="types">{opts}</ul>
<form method="post" action="/tags/{id}/options/add" class="inline"><input name="name" placeholder="New option (or several, comma-separated)" required size="34"><button>Add</button></form>
</div>"#,
                id = t.id,
                name = esc(&t.name),
            );
        }
        if defs.is_empty() {
            defs = r#"<p class="muted">No tag types yet. A tag type is a question with a fixed set of answers, such as
“Status: Idea, In progress, Done” or “Language: Rust, Python, TypeScript”.</p>"#
                .into();
        }

        let mut head = String::from("<tr><th>Project</th>");
        for t in &types {
            head += &format!("<th>{}</th>", esc(&t.name));
        }
        head += "</tr>";
        let mut rows = String::new();
        for p in &projects {
            rows += &format!(r#"<tr><td><a href="/project/{}">{}</a></td>"#, esc(&p.slug), esc(&p.name));
            let mine = tags.get(&p.id);
            for t in &types {
                rows += &format!(
                    r#"<td><select data-slug="{slug}" data-tag="{tid}" onchange="setTag(this)">{opts}</select> <span class="saved muted"></span></td>"#,
                    slug = esc(&p.slug),
                    tid = t.id,
                    opts = tag_options_html(t, mine.and_then(|m| m.get(&t.id)).copied()),
                );
            }
            rows += "</tr>";
        }
        let table = if types.is_empty() {
            String::new()
        } else {
            format!(
                r#"<h2>Tag projects</h2><p class="muted">Changes save as soon as you pick an option.</p>
<div class="scroll"><table>{head}{rows}</table></div>"#
            )
        };

        let body = format!(
            r#"<div class="split"><div>
<div class="panel"><h3>New tag type</h3>
<form method="post" action="/tags/add" class="stack">
<input name="name" placeholder="Name, e.g. Status" required maxlength="60">
<input name="options" placeholder="Options, comma-separated, e.g. Idea, In progress, Done">
<button>Add tag type</button></form></div>
{defs}
</div><div>{table}</div></div>
<script>
async function setTag(sel) {{
  const note = sel.nextElementSibling;
  note.textContent = "saving…";
  const r = await fetch("/api/project-tag", {{ method: "POST", headers: {{ "Content-Type": "application/json" }},
    body: JSON.stringify({{ slug: sel.dataset.slug, tag_type_id: Number(sel.dataset.tag), option_id: sel.value ? Number(sel.value) : null }}) }});
  note.textContent = r.ok ? "saved" : "failed";
}}
</script>"#
        );
        Ok(page("Tags", &body))
    })
    .await
}

fn split_names(s: &str) -> Vec<String> {
    let mut seen: Vec<String> = vec![];
    for n in s.split(',').filter_map(clean_name) {
        if !seen.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
            seen.push(n);
        }
    }
    seen
}

fn add_options(c: &Connection, tag_type_id: i64, names: &[String]) -> anyhow::Result<()> {
    for n in names {
        c.execute(
            "INSERT OR IGNORE INTO tag_options(tag_type_id, name, position)
             VALUES (?1, ?2, (SELECT COALESCE(MAX(position), 0) + 1 FROM tag_options WHERE tag_type_id = ?1))",
            params![tag_type_id, n],
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct NewTagType {
    name: String,
    #[serde(default)]
    options: String,
}

pub async fn add(Form(f): Form<NewTagType>) -> Response {
    let Some(name) = clean_name(&f.name) else { return Redirect::to("/tags").into_response() };
    let options = split_names(&f.options);
    write_then("/tags", move |c| {
        c.execute("INSERT OR IGNORE INTO tag_types(name) VALUES (?)", [&name])?;
        let id: i64 = c.query_row("SELECT id FROM tag_types WHERE name = ?", [&name], |r| r.get(0))?;
        add_options(c, id, &options)
    })
    .await
}

#[derive(Deserialize)]
pub struct NameForm {
    name: String,
}

pub async fn rename(Path(id): Path<i64>, Form(f): Form<NameForm>) -> Response {
    let Some(name) = clean_name(&f.name) else { return Redirect::to("/tags").into_response() };
    write_then("/tags", move |c| {
        c.execute("UPDATE tag_types SET name = ? WHERE id = ?", params![name, id])
            .map_err(|_| anyhow::anyhow!("A tag type with that name already exists."))?;
        Ok(())
    })
    .await
}

pub async fn delete(Path(id): Path<i64>) -> Response {
    write_then("/tags", move |c| {
        c.execute("DELETE FROM project_tags WHERE tag_type_id = ?", [id])?;
        c.execute("DELETE FROM tag_options WHERE tag_type_id = ?", [id])?;
        c.execute("DELETE FROM tag_types WHERE id = ?", [id])?;
        Ok(())
    })
    .await
}

pub async fn option_add(Path(id): Path<i64>, Form(f): Form<NameForm>) -> Response {
    let names = split_names(&f.name);
    write_then("/tags", move |c| add_options(c, id, &names)).await
}

pub async fn option_rename(Path(id): Path<i64>, Form(f): Form<NameForm>) -> Response {
    let Some(name) = clean_name(&f.name) else { return Redirect::to("/tags").into_response() };
    write_then("/tags", move |c| {
        c.execute("UPDATE tag_options SET name = ? WHERE id = ?", params![name, id])
            .map_err(|_| anyhow::anyhow!("That tag type already has an option with that name."))?;
        Ok(())
    })
    .await
}

pub async fn option_delete(Path(id): Path<i64>) -> Response {
    write_then("/tags", move |c| {
        c.execute("DELETE FROM project_tags WHERE option_id = ?", [id])?;
        c.execute("DELETE FROM tag_options WHERE id = ?", [id])?;
        Ok(())
    })
    .await
}

fn set_tag(c: &Connection, slug: &str, tag_type_id: i64, option_id: Option<i64>) -> anyhow::Result<()> {
    let pid: i64 = c.query_row("SELECT id FROM projects WHERE slug = ?", [slug], |r| r.get(0))?;
    match option_id {
        Some(o) => {
            // The option must belong to this tag type.
            c.query_row("SELECT 1 FROM tag_options WHERE id = ? AND tag_type_id = ?", [o, tag_type_id], |_| Ok(()))
                .optional()?
                .ok_or_else(|| anyhow::anyhow!("that option doesn't belong to this tag type"))?;
            c.execute(
                "INSERT INTO project_tags(project_id, tag_type_id, option_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT(project_id, tag_type_id) DO UPDATE SET option_id = excluded.option_id",
                params![pid, tag_type_id, o],
            )?;
        }
        None => {
            c.execute("DELETE FROM project_tags WHERE project_id = ? AND tag_type_id = ?", params![pid, tag_type_id])?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct SetTag {
    slug: String,
    tag_type_id: i64,
    option_id: Option<i64>,
}

pub async fn api_set_tag(Json(b): Json<SetTag>) -> Response {
    let res = tokio::task::spawn_blocking(move || {
        crate::db::open().and_then(|c| set_tag(&c, &b.slug, b.tag_type_id, b.option_id))
    })
    .await;
    match res {
        Ok(Ok(())) => "ok".into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The pickers on a project page: one form with a `tag<id>` field per tag type.
pub async fn project_set_tags(Path(slug): Path<String>, Form(f): Form<HashMap<String, String>>) -> Response {
    let back = format!("/project/{slug}");
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let c = crate::db::open()?;
        for (k, v) in &f {
            let Some(tid) = k.strip_prefix("tag").and_then(|t| t.parse::<i64>().ok()) else { continue };
            set_tag(&c, &slug, tid, v.parse::<i64>().ok())?;
        }
        Ok(())
    })
    .await;
    match res {
        Ok(Ok(())) => Redirect::to(&back).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
