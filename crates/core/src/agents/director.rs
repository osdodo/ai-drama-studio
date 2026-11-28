//! Storyboard director agent: one episode's scenes → shots.

use std::fmt::Write as _;

use anyhow::{Context, Result, bail};
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{render, structured};
use crate::compiler::spec::{Blocking, ShotSpec};
use crate::engine::ClaimedJob;
use crate::providers::ChatMessage;
use crate::revisions::{self, Actor};
use crate::shots::Line;
use crate::{Studio, db};

const TPL: &str = include_str!("../../prompts/shot.split/generic.en.v1.md");

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ShotList {
    pub shots: Vec<ShotDraft>,
}

/// The model names characters; ids are filled in on save. `spec.blocking` and
/// `spec.location_id` are ignored (people go in `cast`, the place comes from the scene).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ShotDraft {
    /// Scene number
    pub scene: u32,
    #[serde(default)]
    pub spec: ShotSpec,
    #[serde(default)]
    pub cast: Vec<CastDraft>,
    #[serde(default)]
    pub dialogue: Vec<LineDraft>,
    #[serde(default)]
    pub narration: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CastDraft {
    pub character: String,
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub expression: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct LineDraft {
    pub speaker: String,
    pub text: String,
}

pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let episode = studio.get_episode(job.target_id)?;
    let script = episode.script.clone().context(t!("error.no_script"))?;
    let scenes = studio.list_scenes(episode.id)?;
    if scenes.is_empty() {
        bail!(t!("error.no_scene_split"));
    }
    let characters: Vec<(i64, String)> = studio
        .list_assets(job.project_id)?
        .into_iter()
        .filter(|a| a.kind == "character")
        .map(|a| (a.id, a.name))
        .collect();
    let id_of = |name: &str| {
        characters
            .iter()
            .find(|(_, n)| n == name.trim())
            .map(|(id, _)| *id)
    };
    let mut scene_text = String::new();
    for s in &scenes {
        let _ = writeln!(
            scene_text,
            "Scene {}: {} · {}. {} Cast: {}",
            s.number,
            s.location.clone().unwrap_or_default(),
            s.time_of_day.clone().unwrap_or_default(),
            s.summary.clone().unwrap_or_default(),
            s.cast.join(", ")
        );
    }
    let names: Vec<&str> = characters.iter().map(|(_, n)| n.as_str()).collect();
    let tc = studio.text_client("agent.director")?;
    let prompt = render(
        TPL,
        &[
            ("cast", &names.join(", ")),
            (
                "schema",
                &serde_json::to_string_pretty(&schemars::schema_for!(ShotList))?,
            ),
            ("scenes", &scene_text),
            ("script", &script),
            ("note", job.payload["note"].as_str().unwrap_or("none")),
        ],
    )?;
    let (list, usages): (ShotList, _) = structured(&tc, "shots", vec![ChatMessage::user(prompt)])?;
    if list.shots.is_empty() {
        bail!(t!("error.no_shots_split"));
    }

    studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
        let mut total = 0;
        for scene in &scenes {
            let drafts: Vec<&ShotDraft> = list.shots.iter().filter(|d| d.scene as i64 == scene.number).collect();
            if drafts.is_empty() {
                continue;
            }
            let locked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM shots WHERE scene_id = ?1 AND locked = 1)",
                [scene.id],
                |r| r.get(0),
            )?;
            if locked {
                log::info!("scene {} has locked shots; left as is", scene.number);
                continue;
            }
            tx.execute(
                "DELETE FROM generations WHERE owner_kind = 'shot' AND owner_id IN (SELECT id FROM shots WHERE scene_id = ?1)",
                [scene.id],
            )?;
            tx.execute("DELETE FROM shots WHERE scene_id = ?1", [scene.id])?;
            for (i, d) in drafts.iter().enumerate() {
                let mut spec = d.spec.clone();
                spec.blocking = d
                    .cast
                    .iter()
                    .filter_map(|c| {
                        let id = id_of(&c.character);
                        if id.is_none() {
                            log::warn!("dropped unknown character {}", c.character);
                        }
                        Some(Blocking {
                            character_id: id?,
                            costume_id: None,
                            position: c.position.clone(),
                            action: c.action.clone(),
                            expression: c.expression.clone(),
                        })
                    })
                    .collect();
                spec.location_id = scene.location_id;
                let dialogue: Vec<Line> = d
                    .dialogue
                    .iter()
                    .filter(|l| !l.text.trim().is_empty())
                    .map(|l| Line { character_id: id_of(&l.speaker), text: l.text.trim().into() })
                    .collect();
                spec.normalize(!dialogue.is_empty());
                tx.execute(
                    "INSERT INTO shots (scene_id, number, spec_json, dialogue_json, narration, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![scene.id, i as i64 + 1, serde_json::to_string(&spec)?, serde_json::to_string(&dialogue)?,
                        d.narration, db::now()],
                )?;
                let id = tx.last_insert_rowid();
                let snapshot = json!({ "spec": spec, "dialogue": dialogue, "narration": d.narration });
                revisions::record(tx, "shot", id, &snapshot, Actor::Agent, Some(&t!("revision.director")))?;
                total += 1;
            }
        }
        Ok(json!({ "episode_id": episode.id, "shots": total }))
    })
}
