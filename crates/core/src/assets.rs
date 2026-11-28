//! Characters / locations / props, one flat view for the UI, the compiler and tools.

use anyhow::{Context, Result, bail};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::Value;

use crate::Studio;

pub const KINDS: [&str; 3] = ["character", "location", "prop"];

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Asset {
    /// character | location | prop
    pub kind: String,
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    /// Lead / supporting … (characters only)
    pub role_type: Option<String>,
    /// What it looks like, ready to paste into an image prompt.
    pub description: String,
    /// Immutable identity features (characters only).
    pub anchors: Vec<String>,
}

impl Asset {
    pub fn is_lead(&self) -> bool {
        self.role_type.as_deref().is_some_and(|r| r.contains('主'))
    }
}

fn table(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "character" => "characters",
        "location" => "locations",
        "prop" => "props",
        _ => bail!(t!("error.unknown_asset_kind", kind = kind)),
    })
}

fn select(kind: &str) -> Result<String> {
    Ok(match kind {
        "character" => "SELECT id, project_id, name, role_type, coalesce(profile_json, '{}'), coalesce(anchors_json, '{}') FROM characters".into(),
        _ => format!("SELECT id, project_id, name, NULL, coalesce(description, ''), '{{}}' FROM {}", table(kind)?),
    })
}

fn row(kind: &str, r: &rusqlite::Row) -> rusqlite::Result<Asset> {
    let raw: String = r.get(4)?;
    let anchors: Value = serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
    let description = if kind == "character" {
        let p: Value = serde_json::from_str(&raw).unwrap_or_default();
        ["identity", "age", "appearance", "costume"]
            .iter()
            .filter_map(|k| p[k].as_str().filter(|s| !s.is_empty()))
            .collect::<Vec<_>>()
            .join("，")
    } else {
        raw
    };
    Ok(Asset {
        kind: kind.into(),
        id: r.get(0)?,
        project_id: r.get(1)?,
        name: r.get(2)?,
        role_type: r.get(3)?,
        description,
        anchors: serde_json::from_value(anchors["anchors"].clone()).unwrap_or_default(),
    })
}

impl Studio {
    pub fn list_assets(&self, project_id: i64) -> Result<Vec<Asset>> {
        let conn = self.conn();
        let mut all = vec![];
        for kind in KINDS {
            let order = if kind == "character" {
                "sort, id"
            } else {
                "id"
            };
            let mut stmt = conn.prepare(&format!(
                "{} WHERE project_id = ?1 ORDER BY {order}",
                select(kind)?
            ))?;
            let rows = stmt.query_map([project_id], |r| row(kind, r))?;
            for r in rows {
                all.push(r?);
            }
        }
        Ok(all)
    }

    pub fn get_asset(&self, kind: &str, id: i64) -> Result<Asset> {
        self.conn()
            .query_row(&format!("{} WHERE id = ?1", select(kind)?), [id], |r| {
                row(kind, r)
            })
            .optional()?
            .with_context(|| t!("error.no_asset", kind = kind, id = id))
    }
}
