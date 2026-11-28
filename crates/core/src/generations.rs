//! Generated outputs: versions per `owner + slot`, one of them selected.

use std::path::PathBuf;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::{Studio, db};

#[derive(Clone, Debug, Serialize)]
pub struct Generation {
    pub id: i64,
    pub project_id: i64,
    pub owner_kind: String,
    pub owner_id: i64,
    pub media: String,
    pub slot: String,
    pub input_hash: String,
    pub template_key: Option<String>,
    pub template_version: Option<i64>,
    pub model: Option<String>,
    pub reason: String,
    pub status: String,
    /// Relative to the project directory.
    pub file: Option<String>,
    pub selected: bool,
    pub created_at: String,
    /// Kind-specific extras, e.g. per-line timings of a dialogue track.
    pub params: serde_json::Value,
    pub duration_ms: Option<u32>,
    /// Stable across export / import, unlike `id`; input hashes refer to it.
    pub uid: String,
}

const SELECT: &str = "SELECT id, project_id, owner_kind, owner_id, media, slot, input_hash, template_key, template_version,
    model, reason, status, file, selected, coalesce(created_at, ''), params_json, duration_ms, coalesce(uid, '') FROM generations";

fn gen_row(r: &Row) -> rusqlite::Result<Generation> {
    Ok(Generation {
        id: r.get(0)?,
        project_id: r.get(1)?,
        owner_kind: r.get(2)?,
        owner_id: r.get(3)?,
        media: r.get(4)?,
        slot: r.get(5)?,
        input_hash: r.get(6)?,
        template_key: r.get(7)?,
        template_version: r.get(8)?,
        model: r.get(9)?,
        reason: r.get(10)?,
        status: r.get(11)?,
        file: r.get(12)?,
        selected: r.get::<_, Option<i64>>(13)?.unwrap_or(0) != 0,
        created_at: r.get(14)?,
        params: r
            .get::<_, Option<String>>(15)?
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or_default(),
        duration_ms: r.get(16)?,
        uid: r.get(17)?,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct NewGeneration<'a> {
    pub project_id: i64,
    pub owner_kind: &'a str,
    pub owner_id: i64,
    pub media: &'a str,
    pub slot: &'a str,
    pub input_hash: &'a str,
    pub template_key: &'a str,
    pub template_version: i64,
    pub prompt: &'a str,
    pub refs: &'a [i64],
    pub account_id: Option<i64>,
    pub model: &'a str,
    /// `None` for manual results (e.g. a linked tail frame).
    pub job_id: Option<i64>,
    pub parent_id: Option<i64>,
    /// initial | stale | manual | qa_rework | degraded
    pub reason: &'a str,
}

/// The hash a selected version counts as. A picture the user imported stays current whatever
/// the description says, so the run button never paints over it.
pub(crate) fn current_hash(g: Generation, wanted: &str) -> String {
    if g.template_key.as_deref() == Some("import") {
        wanted.to_string()
    } else {
        g.input_hash
    }
}

/// Inserts a succeeded generation, makes it the selected version, and returns its id.
/// The caller writes the file to the path it then records with [`set_file`].
pub(crate) fn insert(conn: &Connection, g: &NewGeneration) -> Result<i64> {
    conn.execute(
        "UPDATE generations SET selected = 0 WHERE owner_kind = ?1 AND owner_id = ?2 AND slot = ?3",
        params![g.owner_kind, g.owner_id, g.slot],
    )?;
    conn.execute(
        "INSERT INTO generations (project_id, owner_kind, owner_id, media, slot, input_hash, template_key,
           template_version, prompt, refs_json, account_id, model, job_id, parent_id, reason, status, selected, created_at, uid)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'succeeded', 1, ?16, lower(hex(randomblob(8))))",
        params![g.project_id, g.owner_kind, g.owner_id, g.media, g.slot, g.input_hash, g.template_key,
            g.template_version, g.prompt, serde_json::to_string(g.refs)?, g.account_id, g.model, g.job_id,
            g.parent_id, g.reason, db::now()],
    )?;
    Ok(conn.last_insert_rowid())
}

pub(crate) fn set_file(conn: &Connection, id: i64, file: &str, w: u32, h: u32) -> Result<()> {
    conn.execute(
        "UPDATE generations SET file = ?1, width = ?2, height = ?3 WHERE id = ?4",
        params![file, w, h, id],
    )?;
    Ok(())
}

pub(crate) fn set_attempt(conn: &Connection, id: i64, attempt: i64) -> Result<()> {
    conn.execute(
        "UPDATE generations SET attempt = ?1 WHERE id = ?2",
        params![attempt, id],
    )?;
    Ok(())
}

pub(crate) fn set_params(conn: &Connection, id: i64, params: &serde_json::Value) -> Result<()> {
    conn.execute(
        "UPDATE generations SET params_json = ?1 WHERE id = ?2",
        params![params.to_string(), id],
    )?;
    Ok(())
}

pub(crate) fn set_duration(conn: &Connection, id: i64, ms: u32) -> Result<()> {
    conn.execute(
        "UPDATE generations SET duration_ms = ?1 WHERE id = ?2",
        params![ms, id],
    )?;
    Ok(())
}

impl Studio {
    pub fn get_generation(&self, id: i64) -> Result<Generation> {
        self.conn()
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], gen_row)
            .optional()?
            .with_context(|| t!("error.no_version", id = id))
    }

    pub fn selected_generation(
        &self,
        owner_kind: &str,
        owner_id: i64,
        slot: &str,
    ) -> Result<Option<Generation>> {
        Ok(self
            .conn()
            .query_row(
                &format!("{SELECT} WHERE owner_kind = ?1 AND owner_id = ?2 AND slot = ?3 AND selected = 1"),
                params![owner_kind, owner_id, slot],
                gen_row,
            )
            .optional()?)
    }

    /// Every version, newest first.
    pub fn list_generations(
        &self,
        owner_kind: &str,
        owner_id: i64,
        slot: &str,
    ) -> Result<Vec<Generation>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE owner_kind = ?1 AND owner_id = ?2 AND slot = ?3 ORDER BY id DESC"
        ))?;
        let rows = stmt
            .query_map(params![owner_kind, owner_id, slot], gen_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Selects one version; the rest of its owner + slot are deselected in the same transaction.
    pub fn select_version(&self, generation_id: i64) -> Result<Generation> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let g = tx
            .query_row(&format!("{SELECT} WHERE id = ?1"), [generation_id], gen_row)
            .optional()?
            .with_context(|| t!("error.no_version", id = generation_id))?;
        tx.execute(
            "UPDATE generations SET selected = (id = ?1) WHERE owner_kind = ?2 AND owner_id = ?3 AND slot = ?4",
            params![generation_id, g.owner_kind, g.owner_id, g.slot],
        )?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(g.project_id));
        Ok(Generation {
            selected: true,
            ..g
        })
    }

    /// A picture for the project's card on the home page: a shot's first frame if there is one,
    /// else any current image (reference sheets).
    pub fn project_cover(&self, project_id: i64) -> Option<PathBuf> {
        let g = self
            .conn()
            .query_row(
                &format!(
                    "{SELECT} WHERE project_id = ?1 AND media = 'image' AND selected = 1 AND file IS NOT NULL
                     ORDER BY (slot = 'first') DESC, id LIMIT 1"
                ),
                [project_id],
                gen_row,
            )
            .optional()
            .ok()??;
        self.media_path(&g).ok().filter(|p| p.is_file())
    }

    /// Absolute path of a generation's file.
    pub fn media_path(&self, g: &Generation) -> Result<PathBuf> {
        let project = self.get_project(g.project_id)?;
        Ok(self
            .project_dir(&project)
            .join(g.file.as_deref().context(t!("error.version_no_file"))?))
    }
}
