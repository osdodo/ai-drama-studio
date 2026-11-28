//! Art agent: visual design of characters / locations / props from the confirmed series design.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::writer::{SeriesDesign, design_md};
use super::{render, structured};
use crate::engine::ClaimedJob;
use crate::providers::ChatMessage;
use crate::{Studio, db};

const TPL: &str = include_str!("../../prompts/asset.design/generic.en.v1.md");

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct AssetDesign {
    #[serde(default)]
    pub characters: Vec<CharacterDesign>,
    #[serde(default)]
    pub locations: Vec<PlaceDesign>,
    #[serde(default)]
    pub props: Vec<PlaceDesign>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CharacterDesign {
    pub name: String,
    /// Facial and body features that never change over the story
    #[serde(default)]
    pub anchors: Vec<String>,
    #[serde(default)]
    pub appearance: String,
    /// Default costume
    #[serde(default)]
    pub costume: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct PlaceDesign {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

impl Studio {
    /// Distinct scene locations across the project, in first-seen order.
    pub fn scene_locations(&self, project_id: i64) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT s.location FROM scenes s JOIN episodes e ON e.id = s.episode_id
             WHERE e.project_id = ?1 AND coalesce(s.location, '') != '' ORDER BY e.number, s.number",
        )?;
        let mut names: Vec<String> = vec![];
        for n in stmt.query_map([project_id], |r| r.get::<_, String>(0))? {
            let n = n?.trim().to_string();
            if !names.contains(&n) {
                names.push(n);
            }
        }
        Ok(names)
    }
}

pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let pid = job.project_id;
    let design = studio
        .confirmed_step(pid, "design")?
        .context(t!("error.design_not_confirmed"))?;
    let design: SeriesDesign = serde_json::from_value(design.output)?;
    let cast: Vec<String> = design
        .characters
        .iter()
        .map(|c| c.name.trim().to_string())
        .collect();
    let locations = studio.scene_locations(pid)?;
    let tc = studio.text_client("agent.art")?;
    let schema = serde_json::to_string_pretty(&schemars::schema_for!(AssetDesign))?;
    let prompt = render(
        TPL,
        &[
            ("cast", &cast.join(", ")),
            (
                "locations",
                &if locations.is_empty() {
                    "(none yet)".into()
                } else {
                    locations.join(", ")
                },
            ),
            ("schema", &schema),
            ("design", &design_md(&design)),
        ],
    )?;
    let (art, usages): (AssetDesign, _) =
        structured(&tc, "assets", vec![ChatMessage::user(prompt)])?;

    studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
        // Every character of the design exists afterwards, art or not; unknown names are dropped.
        for (i, sketch) in design.characters.iter().enumerate() {
            let name = sketch.name.trim();
            let a = art.characters.iter().find(|c| c.name.trim() == name);
            let profile = json!({
                "age": sketch.age, "identity": sketch.identity, "personality": sketch.personality,
                "appearance": a.map(|a| a.appearance.as_str()).filter(|s| !s.is_empty()).unwrap_or(&sketch.appearance),
                "costume": a.map(|a| a.costume.as_str()).unwrap_or(""),
            });
            let anchors = json!({ "anchors": a.map(|a| a.anchors.clone()).unwrap_or_default() });
            upsert(tx, "characters", pid, name, |id| {
                tx.execute(
                    "UPDATE characters SET role_type = ?1, profile_json = ?2, anchors_json = ?3, sort = ?4, updated_at = ?5 WHERE id = ?6",
                    params![sketch.role_type, profile.to_string(), anchors.to_string(), i as i64, db::now(), id],
                )?;
                Ok(())
            })?;
        }
        for name in &locations {
            let d = art.locations.iter().find(|l| l.name.trim() == name).map(|l| l.description.as_str());
            place(tx, "locations", pid, name, d)?;
        }
        for p in art.props.iter().take(5).filter(|p| !p.name.trim().is_empty()) {
            place(tx, "props", pid, p.name.trim(), Some(&p.description))?;
        }
        tx.execute(
            "UPDATE scenes SET location_id = (SELECT l.id FROM locations l WHERE l.project_id = ?1 AND l.name = scenes.location)
             WHERE episode_id IN (SELECT id FROM episodes WHERE project_id = ?1)",
            [pid],
        )?;
        Ok(json!({ "characters": design.characters.len(), "locations": locations.len() }))
    })
}

/// Finds a row by name or inserts it, then lets `update` fill the rest.
fn upsert(
    tx: &Connection,
    table: &str,
    pid: i64,
    name: &str,
    update: impl FnOnce(i64) -> Result<()>,
) -> Result<i64> {
    let id: Option<i64> = tx
        .query_row(
            &format!("SELECT id FROM {table} WHERE project_id = ?1 AND name = ?2"),
            params![pid, name],
            |r| r.get(0),
        )
        .optional()?;
    let id = match id {
        Some(id) => id,
        None => {
            tx.execute(
                &format!("INSERT INTO {table} (project_id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)"),
                params![pid, name, db::now()],
            )?;
            tx.last_insert_rowid()
        }
    };
    update(id)?;
    Ok(id)
}

/// Locations and props keep their old description when the model says nothing new.
fn place(
    tx: &Connection,
    table: &str,
    pid: i64,
    name: &str,
    description: Option<&str>,
) -> Result<i64> {
    upsert(tx, table, pid, name, |id| {
        if let Some(d) = description.map(str::trim).filter(|d| !d.is_empty()) {
            tx.execute(
                &format!("UPDATE {table} SET description = ?1, updated_at = ?2 WHERE id = ?3"),
                params![d, db::now(), id],
            )?;
        }
        Ok(())
    })
}
