//! Project import / export: one ZIP with `manifest.json` (the project's rows) and `files/…` (its
//! media). Accounts, keys, the ledger and run history stay behind. Import gives every row a new
//! id and fixes the references; input hashes are id-free (`generations.uid`), so an imported
//! project is exactly as fresh as it was when exported.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::model::Project;
use crate::{Studio, db, storage};

const FORMAT_VERSION: i64 = 1;
/// Largest manifest accepted on import.
const MAX_MANIFEST: u64 = 64 << 20;

const SHOTS: &str = "SELECT s.id FROM shots s JOIN scenes c ON c.id = s.scene_id JOIN episodes e ON e.id = c.episode_id WHERE e.project_id = ?1";
const SCENES: &str =
    "SELECT c.id FROM scenes c JOIN episodes e ON e.id = c.episode_id WHERE e.project_id = ?1";

/// Tables in import order, with the rows that belong to one project (`?1`).
fn tables() -> Vec<(&'static str, String)> {
    vec![
        ("projects", "id = ?1".into()),
        ("sources", "project_id = ?1".into()),
        ("nodes", "project_id = ?1".into()),
        ("edges", "project_id = ?1".into()),
        ("story_steps", "project_id = ?1".into()),
        ("episodes", "project_id = ?1".into()),
        ("characters", "project_id = ?1".into()),
        ("locations", "project_id = ?1".into()),
        ("props", "project_id = ?1".into()),
        ("costumes", "character_id IN (SELECT id FROM characters WHERE project_id = ?1)".into()),
        ("segments", "project_id = ?1".into()),
        ("scenes", format!("id IN ({SCENES})")),
        ("shots", format!("id IN ({SHOTS})")),
        ("generations", "project_id = ?1".into()),
        ("qa_reports", "generation_id IN (SELECT id FROM generations WHERE project_id = ?1)".into()),
        ("reviews", "generation_id IN (SELECT id FROM generations WHERE project_id = ?1)".into()),
        (
            "revisions",
            format!(
                "(entity_kind = 'shot' AND entity_id IN ({SHOTS})) OR (entity_kind = 'scene' AND entity_id IN ({SCENES}))
                 OR (entity_kind = 'episode' AND entity_id IN (SELECT id FROM episodes WHERE project_id = ?1))"
            ),
        ),
        // Only the baselines the planner compares against, so nothing gets rewritten after import.
        (
            "jobs",
            "project_id = ?1 AND status = 'succeeded' AND (kind LIKE 'writer.%' OR kind IN ('art.design', 'director.shots'))".into(),
        ),
        ("agent_messages", "project_id = ?1".into()),
        // Shared by all projects; imported only where the key and version are new.
        ("pipelines", "?1 IS NOT NULL".into()),
        ("prompt_templates", "?1 IS NOT NULL".into()),
    ]
}

/// Plain id references: column → table.
const REFS: &[(&str, &str)] = &[
    ("project_id", "projects"),
    ("episode_id", "episodes"),
    ("scene_id", "scenes"),
    ("character_id", "characters"),
    ("location_id", "locations"),
    ("generation_id", "generations"),
    ("parent_id", "generations"),
    ("source_id", "sources"),
    ("from_id", "nodes"),
    ("to_id", "nodes"),
];

/// Machine- or history-specific columns, cleared on import.
const CLEARED: &[&str] = &[
    "job_id",
    "account_id",
    "run_id",
    "depends_on_json",
    "idempotency_key",
    "external_task_id",
];

fn owner_table(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "project" => "projects",
        "character" => "characters",
        "costume" => "costumes",
        "location" => "locations",
        "prop" => "props",
        "shot" => "shots",
        "scene" => "scenes",
        "episode" => "episodes",
        "segment" => "segments",
        "node" => "nodes",
        _ => return None,
    })
}

fn to_json(v: ValueRef) -> Value {
    match v {
        ValueRef::Null | ValueRef::Blob(_) => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
    }
}

fn to_sql(v: &Value) -> Sql {
    match v {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(*b as i64),
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0)), Sql::Integer),
        Value::String(s) => Sql::Text(s.clone()),
        other => Sql::Text(other.to_string()),
    }
}

fn dump(conn: &Connection, table: &str, filter: &str, project_id: i64) -> Result<Vec<Value>> {
    let order = if columns(conn, table)?.contains("id") {
        " ORDER BY id"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table} WHERE {filter}{order}"))?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let rows = stmt
        .query_map([project_id], |r| {
            let mut o = Map::new();
            for (i, n) in names.iter().enumerate() {
                o.insert(n.clone(), to_json(r.get_ref(i)?));
            }
            Ok(Value::Object(o))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(cols)
}

/// Every file under `dir`, relative, skipping render caches (rebuilt on demand).
fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let p = e?.path();
            if p.is_dir() {
                // `*.frames`: the player's frame cache (`media::frames`).
                let cache = p.file_name().is_some_and(|n| n == "cache")
                    || p.extension()
                        .is_some_and(|e| e == "frames" || e == "partial");
                if !cache {
                    stack.push(p);
                }
            } else {
                out.push(p.strip_prefix(dir)?.to_path_buf());
            }
        }
    }
    out.sort();
    Ok(out)
}

type IdMap = HashMap<&'static str, HashMap<i64, i64>>;

fn remap(ids: &IdMap, table: &str, old: &Value) -> Result<Value> {
    match old.as_i64() {
        None => Ok(Value::Null),
        Some(o) => ids
            .get(table)
            .and_then(|m| m.get(&o))
            .map(|n| json!(n))
            .with_context(|| t!("export.incomplete", table = table, id = o)),
    }
}

/// Ids inside a shot's spec / dialogue JSON (and the same inside shot revisions).
fn remap_shot_json(ids: &IdMap, spec: &mut Value, dialogue: &mut Value) -> Result<()> {
    if let Some(blocking) = spec["blocking"].as_array_mut() {
        for b in blocking {
            b["character_id"] = remap(ids, "characters", &b["character_id"])?;
            if !b["costume_id"].is_null() {
                b["costume_id"] = remap(ids, "costumes", &b["costume_id"])?;
            }
        }
    }
    if !spec["location_id"].is_null() {
        spec["location_id"] = remap(ids, "locations", &spec["location_id"])?;
    }
    if let Some(lines) = dialogue.as_array_mut() {
        for l in lines {
            if !l["character_id"].is_null() {
                l["character_id"] = remap(ids, "characters", &l["character_id"])?;
            }
        }
    }
    Ok(())
}

fn json_col(row: &Value, col: &str) -> Value {
    row[col]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

impl Studio {
    /// Writes `project_id` to `out` (a `.zip`).
    pub fn export_project(&self, project_id: i64, out: &Path) -> Result<()> {
        let project = self.get_project(project_id)?;
        let mut data = Map::new();
        {
            let conn = self.conn();
            for (table, filter) in tables() {
                data.insert(
                    table.into(),
                    Value::Array(dump(&conn, table, &filter, project_id)?),
                );
            }
        }
        let manifest = json!({
            "format_version": FORMAT_VERSION,
            "app_version": env!("CARGO_PKG_VERSION"),
            "exported_at": db::now(),
            "tables": data,
        });
        let file = std::fs::File::create(out)
            .with_context(|| t!("export.cannot_write", path = out.display()))?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", opts)?;
        zip.write_all(serde_json::to_string(&manifest)?.as_bytes())?;
        let dir = self.project_dir(&project);
        for rel in files(&dir)? {
            let name = format!("files/{}", rel.to_string_lossy().replace('\\', "/"));
            zip.start_file(name, opts)?;
            std::io::copy(&mut std::fs::File::open(dir.join(&rel))?, &mut zip)?;
        }
        zip.finish()?;
        Ok(())
    }

    /// Reads a `.zip` from [`export_project`](Self::export_project) as a new project.
    pub fn import_project(&self, zip_path: &Path) -> Result<Project> {
        let file = std::fs::File::open(zip_path)
            .with_context(|| t!("export.cannot_open", path = zip_path.display()))?;
        let mut zip = zip::ZipArchive::new(file).context(t!("export.not_project"))?;
        let manifest: Value = {
            let mut entry = zip
                .by_name("manifest.json")
                .context(t!("export.no_manifest"))?;
            if entry.size() > MAX_MANIFEST {
                bail!(t!("export.manifest_too_big"));
            }
            let mut text = String::new();
            entry
                .by_ref()
                .take(MAX_MANIFEST)
                .read_to_string(&mut text)?;
            serde_json::from_str(&text).context(t!("export.manifest_not_json"))?
        };
        if manifest["format_version"].as_i64() != Some(FORMAT_VERSION) {
            bail!(t!("export.unsupported_version"));
        }
        // Every path must stay inside the project folder (zip slip).
        let mut entries = vec![];
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            let name = entry.name().to_string();
            if name == "manifest.json" || entry.is_dir() {
                continue;
            }
            let rel = entry
                .enclosed_name()
                .and_then(|p| p.strip_prefix("files").ok().map(Path::to_path_buf))
                .filter(|p| !p.as_os_str().is_empty())
                .with_context(|| t!("export.unsafe_path", name = name))?;
            entries.push((i, rel));
        }

        let data = &manifest["tables"];
        let source = data["projects"][0].clone();
        let title = source["title"]
            .as_str()
            .context(t!("export.no_project"))?
            .to_string();
        let mut ids: IdMap = HashMap::new();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut project_dir = None;
        for (table, _) in tables() {
            let cols = columns(&tx, table)?;
            for row in data[table].as_array().into_iter().flatten() {
                let mut row = row.as_object().context(t!("export.bad_manifest"))?.clone();
                if let Some(bad) = row.keys().find(|k| !cols.contains(*k)) {
                    bail!(t!("export.unknown_field", field = format!("{table}.{bad}")));
                }
                let old_id = row.remove("id").and_then(|v| v.as_i64());
                for c in CLEARED {
                    if row.contains_key(*c) {
                        row.insert((*c).into(), Value::Null);
                    }
                }
                for (col, target) in REFS {
                    if let Some(v) = row.get(*col).cloned() {
                        row.insert((*col).into(), remap(&ids, target, &v)?);
                    }
                }
                let poly = match table {
                    "generations" => Some(("owner_kind", "owner_id")),
                    "revisions" => Some(("entity_kind", "entity_id")),
                    "jobs" => Some(("target_kind", "target_id")),
                    _ => None,
                };
                if let Some((kind, id)) = poly {
                    let kind = row[kind].as_str().unwrap_or_default().to_string();
                    let t = owner_table(&kind)
                        .with_context(|| t!("export.unknown_kind", kind = kind))?;
                    let v = row[id].clone();
                    row.insert(id.into(), remap(&ids, t, &v)?);
                }
                match table {
                    "projects" => {
                        row.insert("folder".into(), json!(storage::folder_name(&title)));
                        row.insert("updated_at".into(), json!(db::now()));
                    }
                    "shots" => {
                        let whole = Value::Object(row.clone());
                        let (mut spec, mut dialogue) = (
                            json_col(&whole, "spec_json"),
                            json_col(&whole, "dialogue_json"),
                        );
                        remap_shot_json(&ids, &mut spec, &mut dialogue)?;
                        row.insert("spec_json".into(), json!(spec.to_string()));
                        if !dialogue.is_null() {
                            row.insert("dialogue_json".into(), json!(dialogue.to_string()));
                        }
                    }
                    "revisions" if row["entity_kind"] == "shot" => {
                        let mut snap = json_col(&Value::Object(row.clone()), "snapshot_json");
                        let (mut spec, mut dialogue) =
                            (snap["spec"].take(), snap["dialogue"].take());
                        remap_shot_json(&ids, &mut spec, &mut dialogue)?;
                        snap["spec"] = spec;
                        snap["dialogue"] = dialogue;
                        row.insert("snapshot_json".into(), json!(snap.to_string()));
                    }
                    "generations" => {
                        let refs: Vec<Value> = serde_json::from_value(json_col(
                            &Value::Object(row.clone()),
                            "refs_json",
                        ))
                        .unwrap_or_default();
                        let refs = refs
                            .iter()
                            .map(|r| remap(&ids, "generations", r))
                            .collect::<Result<Vec<_>>>()?;
                        row.insert("refs_json".into(), json!(Value::Array(refs).to_string()));
                    }
                    _ => {}
                }
                let names: Vec<&String> = row.keys().collect();
                let verb = if old_id.is_none() {
                    "INSERT OR IGNORE"
                } else {
                    "INSERT"
                };
                tx.execute(
                    &format!(
                        "{verb} INTO {table} ({}) VALUES ({})",
                        names
                            .iter()
                            .map(|n| n.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                        (1..=names.len())
                            .map(|i| format!("?{i}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    params_from_iter(row.values().map(to_sql)),
                )?;
                if let Some(old) = old_id {
                    let new = tx.last_insert_rowid();
                    ids.entry(table).or_default().insert(old, new);
                    if table == "projects" {
                        project_dir = Some(storage::project_dir(
                            self.projects_root(),
                            new,
                            row["folder"].as_str().unwrap_or_default(),
                        ));
                    }
                }
            }
        }
        let dir = project_dir.context(t!("export.no_project"))?;
        // Media first, then the rows: a failed copy leaves nothing behind.
        let copied = (|| -> Result<()> {
            for (i, rel) in &entries {
                let target = dir.join(rel);
                std::fs::create_dir_all(target.parent().context("bad path")?)?;
                let mut entry = zip.by_index(*i)?;
                std::io::copy(&mut entry, &mut std::fs::File::create(&target)?)?;
            }
            Ok(())
        })();
        if let Err(e) = copied {
            std::fs::remove_dir_all(&dir).ok();
            return Err(e.context(t!("export.copy_failed")));
        }
        tx.commit()?;
        drop(conn);
        let id = ids["projects"]
            .values()
            .next()
            .copied()
            .context(t!("export.no_project"))?;
        self.emit(None);
        self.get_project(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_slip_is_refused() {
        let root = crate::testutil::temp_root("slip");
        let s = Studio::open_ephemeral(&root).unwrap();
        let path = root.join("evil.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(json!({ "format_version": 1, "tables": { "projects": [{ "id": 1, "title": "x", "format": "drama", "folder": "x" }] } }).to_string().as_bytes()).unwrap();
        zip.start_file("files/../../escaped.txt", opts).unwrap();
        zip.write_all(b"no").unwrap();
        zip.finish().unwrap();
        let err = s.import_project(&path).unwrap_err();
        assert!(format!("{err:#}").contains("unsafe path"), "{err:#}");
        assert!(!root.parent().unwrap().join("escaped.txt").exists());
        assert!(s.list_projects().unwrap().is_empty(), "nothing imported");
        std::fs::remove_dir_all(root).ok();
    }
}
