//! Writer agent: concept → series design → episode scripts → scenes.

use std::fmt::Write as _;

use anyhow::{Context, Result, bail};
use rusqlite::{Transaction, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{TextClient, render, structured};
use crate::engine::ClaimedJob;
use crate::providers::{ChatMessage, Usage};
use crate::revisions::{self, Actor};
use crate::{Studio, db};

const CREATIVE_TPL: &str = include_str!("../../prompts/story.creative/generic.en.v1.md");
const DESIGN_TPL: &str = include_str!("../../prompts/story.design/generic.en.v1.md");
const EPISODE_TPL: &str = include_str!("../../prompts/story.episode/generic.en.v1.md");
const SCENES_TPL: &str = include_str!("../../prompts/scene.split/generic.en.v1.md");

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Creative {
    pub title: String,
    /// One-line logline
    pub logline: String,
    pub genre: String,
    /// Opening hook
    pub hook: String,
    #[serde(default)]
    pub selling_points: Vec<String>,
    #[serde(default)]
    pub tone: String,
    pub episode_count: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SeriesDesign {
    pub characters: Vec<CharacterSketch>,
    pub world: World,
    pub episodes: Vec<EpisodeOutline>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CharacterSketch {
    pub name: String,
    /// 主角 (lead) / 配角 (supporting) / 反派 (villain) …
    #[serde(default)]
    pub role_type: String,
    #[serde(default)]
    pub age: String,
    #[serde(default)]
    pub identity: String,
    #[serde(default)]
    pub personality: String,
    /// Appearance as concrete, drawable features
    #[serde(default)]
    pub appearance: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct World {
    /// Era
    #[serde(default)]
    pub era: String,
    #[serde(default)]
    pub setting: String,
    #[serde(default)]
    pub rules: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct EpisodeOutline {
    pub number: u32,
    pub title: String,
    #[serde(default)]
    pub hook: String,
    pub summary: String,
    /// Closing cliffhanger
    #[serde(default)]
    pub cliffhanger: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct EpisodeScript {
    pub title: String,
    pub script: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SceneList {
    pub scenes: Vec<SceneBeat>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SceneBeat {
    pub number: u32,
    pub location: String,
    /// day | night | dawn | dusk
    #[serde(default)]
    pub time_of_day: Option<String>,
    #[serde(default)]
    pub interior: bool,
    pub summary: String,
    #[serde(default)]
    pub cast: Vec<String>,
    #[serde(default)]
    pub beats: Vec<String>,
    /// State that must carry across shots
    #[serde(default)]
    pub continuity: Vec<String>,
}

fn schema_of<T: JsonSchema>() -> String {
    serde_json::to_string_pretty(&schemars::schema_for!(T)).unwrap_or_default()
}

fn ask<T: DeserializeOwned + JsonSchema>(
    tc: &TextClient,
    output: &'static str,
    template: &str,
    vars: &[(&str, &str)],
) -> Result<(T, Vec<Usage>)> {
    let schema = schema_of::<T>();
    let mut all = vars.to_vec();
    all.push(("schema", &schema));
    let prompt = render(template, &all)?;
    structured(tc, output, vec![ChatMessage::user(prompt)])
}

pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let tc = studio.text_client("agent.writer")?;
    let note = job.payload["note"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    let pid = job.project_id;
    match job.kind.as_str() {
        "writer.creative" => {
            let p = studio.get_project(pid)?;
            let previous = match (note, studio.latest_step(pid, "creative")?) {
                (Some(_), Some(s)) => creative_md(&parse(&s.output)?),
                _ => "none".into(),
            };
            let (mut c, usages): (Creative, _) = ask(
                &tc,
                "creative",
                CREATIVE_TPL,
                &[
                    ("title", &p.title),
                    (
                        "logline",
                        p.logline
                            .as_deref()
                            .unwrap_or("(not given; use your judgment)"),
                    ),
                    ("source", p.source_text.as_deref().unwrap_or("none")),
                    ("previous", &previous),
                    ("note", note.unwrap_or("none")),
                ],
            )?;
            if c.title.trim().is_empty() {
                c.title = p.title.clone();
            }
            c.episode_count = c.episode_count.clamp(1, 100);
            studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
                let id = insert_step(tx, pid, "creative", &json!(c), job.id)?;
                Ok(json!({ "story_step_id": id }))
            })
        }
        "writer.design" => {
            let creative = studio
                .confirmed_step(pid, "creative")?
                .context(t!("error.creative_not_confirmed"))?;
            let creative: Creative = parse(&creative.output)?;
            let previous = match (note, studio.latest_step(pid, "design")?) {
                (Some(_), Some(s)) => design_md(&parse(&s.output)?),
                _ => "none".into(),
            };
            let (mut d, usages): (SeriesDesign, _) = ask(
                &tc,
                "design",
                DESIGN_TPL,
                &[
                    ("creative", &creative_md(&creative)),
                    (
                        "source",
                        studio
                            .get_project(pid)?
                            .source_text
                            .as_deref()
                            .unwrap_or("none"),
                    ),
                    ("previous", &previous),
                    ("note", note.unwrap_or("none")),
                ],
            )?;
            d.characters.retain(|c| !c.name.trim().is_empty());
            d.characters.dedup_by(|a, b| a.name.trim() == b.name.trim());
            d.episodes.sort_by_key(|e| e.number);
            for (i, e) in d.episodes.iter_mut().enumerate() {
                e.number = i as u32 + 1;
            }
            if d.characters.is_empty() || d.episodes.is_empty() {
                bail!(t!("error.design_incomplete"));
            }
            studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
                let id = insert_step(tx, pid, "design", &json!(d), job.id)?;
                Ok(json!({ "story_step_id": id }))
            })
        }
        "writer.episode" => {
            let episode = studio.get_episode(job.target_id)?;
            let design = studio
                .confirmed_step(pid, "design")?
                .context(t!("error.design_not_confirmed"))?;
            let design: SeriesDesign = parse(&design.output)?;
            let outline: EpisodeOutline =
                serde_json::from_value(episode.outline.clone()).context(t!("error.no_outline"))?;
            let previous = match (note, &episode.script) {
                (Some(_), Some(s)) => s.clone(),
                _ => "none".into(),
            };
            let (s, usages): (EpisodeScript, _) = ask(
                &tc,
                "episode",
                EPISODE_TPL,
                &[
                    ("number", &episode.number.to_string()),
                    ("design", &design_md(&design)),
                    ("outline", &outline_md(&outline)),
                    ("previous", &previous),
                    ("note", note.unwrap_or("none")),
                ],
            )?;
            if s.script.trim().is_empty() {
                bail!(t!("error.empty_model_script"));
            }
            let title = Some(s.title.trim())
                .filter(|t| !t.is_empty())
                .unwrap_or(&outline.title)
                .to_string();
            studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
                tx.execute(
                    "UPDATE episodes SET title = ?1, script = ?2, status = 'draft', confirmed_at = NULL, updated_at = ?3 WHERE id = ?4",
                    params![title, s.script, db::now(), episode.id],
                )?;
                let v = revisions::record(
                    tx,
                    "episode",
                    episode.id,
                    &json!({ "title": title, "script": s.script }),
                    Actor::Agent,
                    Some(&t!("revision.writer")),
                )?;
                Ok(json!({ "episode_id": episode.id, "revision": v }))
            })
        }
        "writer.scenes" => {
            let episode = studio.get_episode(job.target_id)?;
            let script = episode.script.clone().context(t!("error.no_script"))?;
            let cast = studio.cast_names(pid)?;
            let (list, usages): (SceneList, _) = ask(
                &tc,
                "scenes",
                SCENES_TPL,
                &[
                    ("script", &script),
                    ("cast", &cast.join(", ")),
                    ("note", note.unwrap_or("none")),
                ],
            )?;
            if list.scenes.is_empty() {
                bail!(t!("error.no_scenes"));
            }
            studio.commit_job(job, super::tokens(&tc, &usages), |tx| {
                let locked: i64 = tx.query_row(
                    "SELECT count(*) FROM scenes WHERE episode_id = ?1 AND locked = 1",
                    [episode.id],
                    |r| r.get(0),
                )?;
                if locked > 0 {
                    bail!(t!("error.locked_scenes", n = episode.number));
                }
                // Update scenes in place by number so their shots survive (they go stale through
                // the director's input hash instead); only scenes past the new count are removed.
                let now = db::now();
                for (i, beat) in list.scenes.iter().enumerate() {
                    let scene = clean_scene(beat, i as u32 + 1, &cast);
                    tx.execute(
                        "INSERT INTO scenes (episode_id, number, location, time_of_day, interior, summary, cast_json,
                           beats_json, continuity_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
                         ON CONFLICT(episode_id, number) DO UPDATE SET location = excluded.location,
                           time_of_day = excluded.time_of_day, interior = excluded.interior, summary = excluded.summary,
                           cast_json = excluded.cast_json, beats_json = excluded.beats_json,
                           continuity_json = excluded.continuity_json, updated_at = excluded.updated_at",
                        params![episode.id, scene["number"].as_i64(), scene["location"].as_str(),
                            scene["time_of_day"].as_str(), scene["interior"].as_str(), scene["summary"].as_str(),
                            scene["cast"].to_string(), scene["beats"].to_string(), scene["continuity"].to_string(), now],
                    )?;
                    let id: i64 = tx.query_row(
                        "SELECT id FROM scenes WHERE episode_id = ?1 AND number = ?2",
                        params![episode.id, i as i64 + 1],
                        |r| r.get(0),
                    )?;
                    revisions::record(tx, "scene", id, &scene, Actor::Agent, Some(&t!("revision.scenes")))?;
                }
                tx.execute(
                    "DELETE FROM scenes WHERE episode_id = ?1 AND number > ?2",
                    params![episode.id, list.scenes.len() as i64],
                )?;
                tx.execute(
                    "UPDATE episodes SET status = 'script_confirmed', updated_at = ?1 WHERE id = ?2",
                    params![now, episode.id],
                )?;
                Ok(json!({ "episode_id": episode.id, "scenes": list.scenes.len() }))
            })
        }
        other => bail!(t!("error.writer_unknown_job", kind = other)),
    }
}

/// Drops cast members the design does not know (agents may not invent characters).
fn clean_scene(beat: &SceneBeat, number: u32, cast: &[String]) -> Value {
    let (known, unknown): (Vec<&String>, Vec<&String>) =
        beat.cast.iter().partition(|c| cast.contains(c));
    if !unknown.is_empty() {
        log::warn!("scene {number}: dropped unknown cast {unknown:?}");
    }
    let tod = beat
        .time_of_day
        .as_deref()
        .filter(|t| ["day", "night", "dawn", "dusk"].contains(t));
    json!({
        "number": number,
        "location": beat.location.trim(),
        "time_of_day": tod,
        "interior": if beat.interior { "interior" } else { "exterior" },
        "summary": beat.summary.trim(),
        "cast": known,
        "beats": beat.beats,
        "continuity": beat.continuity,
    })
}

fn parse<T: DeserializeOwned>(v: &Value) -> Result<T> {
    serde_json::from_value(v.clone()).context(t!("error.bad_saved"))
}

impl crate::Studio {
    /// Edit the concept in place: a hand edit becomes the next version, waiting for confirmation like a generated one;
    /// once confirmed the design is redone from it.
    pub fn edit_creative(&self, project_id: i64, c: &Creative) -> Result<i64> {
        if c.title.trim().is_empty() || c.logline.trim().is_empty() {
            bail!(t!("error.creative_required"));
        }
        if !(1..=200).contains(&c.episode_count) {
            bail!(t!("error.episode_range"));
        }
        if self
            .in_flight(project_id)?
            .iter()
            .any(|(k, _, _)| k == "writer.creative")
        {
            bail!(t!("error.creative_busy"));
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let version: i64 = tx.query_row(
            "SELECT coalesce(max(version), 0) + 1 FROM story_steps WHERE project_id = ?1 AND step = 'creative'",
            [project_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO story_steps (project_id, step, version, status, output_json, job_id, created_at)
             VALUES (?1, 'creative', ?2, 'ready', ?3, NULL, ?4)",
            params![project_id, version, json!(c).to_string(), db::now()],
        )?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(project_id));
        Ok(version)
    }
}

fn insert_step(tx: &Transaction, pid: i64, step: &str, output: &Value, job_id: i64) -> Result<i64> {
    let version: i64 = tx.query_row(
        "SELECT coalesce(max(version), 0) + 1 FROM story_steps WHERE project_id = ?1 AND step = ?2",
        params![pid, step],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO story_steps (project_id, step, version, status, output_json, job_id, created_at)
         VALUES (?1, ?2, ?3, 'ready', ?4, ?5, ?6)",
        params![pid, step, version, output.to_string(), job_id, db::now()],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn creative_md(c: &Creative) -> String {
    let mut s = format!("# {}\n\n{}\n\n", c.title, c.logline);
    let _ = writeln!(s, "- **题材**：{}", c.genre);
    let _ = writeln!(s, "- **钩子**：{}", c.hook);
    if !c.tone.is_empty() {
        let _ = writeln!(s, "- **基调**：{}", c.tone);
    }
    if !c.selling_points.is_empty() {
        let _ = writeln!(s, "- **看点**：{}", c.selling_points.join("、"));
    }
    let _ = writeln!(s, "- **集数**：{}", c.episode_count);
    s
}

pub fn design_md(d: &SeriesDesign) -> String {
    let mut s = String::from("## 人物\n\n");
    for c in &d.characters {
        let _ = writeln!(
            s,
            "- **{}**（{}{}）{}。{}。外貌：{}",
            c.name,
            c.role_type,
            if c.age.is_empty() {
                String::new()
            } else {
                format!(" · {}", c.age)
            },
            c.identity,
            c.personality,
            c.appearance
        );
    }
    let _ = write!(s, "\n## 世界观\n\n{} · {}\n", d.world.era, d.world.setting);
    for r in &d.world.rules {
        let _ = writeln!(s, "- {r}");
    }
    s.push_str("\n## 逐集大纲\n\n");
    for e in &d.episodes {
        s.push_str(&outline_md(e));
        s.push('\n');
    }
    s
}

pub fn outline_md(e: &EpisodeOutline) -> String {
    let mut s = format!("**第 {} 集 {}**：{}", e.number, e.title, e.summary);
    if !e.hook.is_empty() {
        let _ = write!(s, " 钩子：{}。", e.hook);
    }
    if !e.cliffhanger.is_empty() {
        let _ = write!(s, " 结尾悬念：{}。", e.cliffhanger);
    }
    s.push('\n');
    s
}
