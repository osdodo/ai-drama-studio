//! Version snapshots of editable entities: every change writes one, undo restores one.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::{Studio, db};

/// Who made a change. Counts toward human interventions when `User`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    User,
    Agent,
    Mcp,
    System,
}

impl Actor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Mcp => "mcp",
            Self::System => "system",
        }
    }
}

/// Stores `snapshot` (the state after the change) as the next version. Returns that version.
pub(crate) fn record(
    conn: &Connection,
    kind: &str,
    id: i64,
    snapshot: &Value,
    actor: Actor,
    reason: Option<&str>,
) -> Result<i64> {
    let version: i64 = conn.query_row(
        "SELECT coalesce(max(version), 0) + 1 FROM revisions WHERE entity_kind = ?1 AND entity_id = ?2",
        params![kind, id],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO revisions (entity_kind, entity_id, version, snapshot_json, actor, reason, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![kind, id, version, snapshot.to_string(), actor.as_str(), reason, db::now()],
    )?;
    Ok(version)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Revision {
    pub version: i64,
    pub actor: String,
    pub reason: Option<String>,
    pub created_at: String,
}

impl Studio {
    pub fn revisions(&self, kind: &str, id: i64) -> Result<Vec<Revision>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT version, actor, reason, coalesce(created_at, '') FROM revisions
             WHERE entity_kind = ?1 AND entity_id = ?2 ORDER BY version DESC",
        )?;
        let rows = stmt
            .query_map(params![kind, id], |r| {
                Ok(Revision {
                    version: r.get(0)?,
                    actor: r.get(1)?,
                    reason: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Restores `version` of an episode, scene or shot, itself recorded as a new version.
    pub fn undo(&self, kind: &str, id: i64, version: i64, actor: Actor) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let snapshot: String = tx
            .query_row(
                "SELECT snapshot_json FROM revisions WHERE entity_kind = ?1 AND entity_id = ?2 AND version = ?3",
                params![kind, id, version],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| t!("error.no_revision", n = version))?;
        let s: Value = serde_json::from_str(&snapshot)?;
        let text = |k: &str| s[k].as_str().map(str::to_string);
        let json = |k: &str| (!s[k].is_null()).then(|| s[k].to_string());
        let n = match kind {
            "episode" => tx.execute(
                "UPDATE episodes SET title = ?1, script = ?2, updated_at = ?3 WHERE id = ?4",
                params![text("title"), text("script"), db::now(), id],
            )?,
            "scene" => tx.execute(
                "UPDATE scenes SET location = ?1, time_of_day = ?2, interior = ?3, summary = ?4, cast_json = ?5,
                   beats_json = ?6, continuity_json = ?7, updated_at = ?8 WHERE id = ?9 AND locked = 0",
                params![text("location"), text("time_of_day"), text("interior"), text("summary"),
                    json("cast"), json("beats"), json("continuity"), db::now(), id],
            )?,
            "shot" => tx.execute(
                "UPDATE shots SET spec_json = ?1, dialogue_json = ?2, narration = ?3, updated_at = ?4 WHERE id = ?5 AND locked = 0",
                params![json("spec"), json("dialogue"), text("narration"), db::now(), id],
            )?,
            _ => bail!(t!("error.cannot_undo", kind = kind)),
        };
        if n == 0 {
            bail!(t!("error.missing_or_locked"));
        }
        let reason: String = t!("revision.restore", n = version).into();
        let v = record(&tx, kind, id, &s, actor, Some(&reason))?;
        tx.commit()?;
        drop(conn);
        self.emit(None);
        Ok(v)
    }
}
