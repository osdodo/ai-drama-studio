//! The drama script stage: concept → series design → episodes → scenes. Works out which stage is current,
//! what is stale, and what the run button should do.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::agents::writer::{SeriesDesign, design_md};
use crate::engine::{JobSpec, PlanDraft, Scope, hash};
use crate::model::Project;
use crate::revisions::{self, Actor};
use crate::{Studio, db};

pub const STAGES: [&str; 4] = ["creative", "design", "episodes", "scenes"];

/// A script stage's display name.
pub fn stage_name(key: &str) -> String {
    t!(format!("stage.{key}")).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageState {
    /// Earlier stage not confirmed yet.
    Locked,
    /// Missing or stale: the run button will generate it.
    Todo,
    Running,
    /// Generated, waiting for confirmation.
    Review,
    Done,
}

#[derive(Clone, Debug, Serialize)]
pub struct StoryStep {
    pub id: i64,
    pub version: i64,
    pub output: Value,
    pub confirmed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Episode {
    pub id: i64,
    pub project_id: i64,
    pub number: i64,
    pub title: Option<String>,
    pub outline: Value,
    pub script: Option<String>,
    /// draft | script_confirmed | scenes_confirmed
    pub status: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Scene {
    pub id: i64,
    pub episode_id: i64,
    pub number: i64,
    pub location: Option<String>,
    pub time_of_day: Option<String>,
    pub interior: Option<String>,
    pub summary: Option<String>,
    pub cast: Vec<String>,
    pub beats: Vec<String>,
    pub continuity: Vec<String>,
    pub locked: bool,
    /// Set once the art agent has created the location asset.
    pub location_id: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScriptView {
    pub states: [StageState; 4],
    /// First stage not done; `4` when all are.
    pub current: usize,
    pub creative: Option<StoryStep>,
    pub design: Option<StoryStep>,
    pub episodes: Vec<(Episode, Vec<Scene>)>,
}

const EPISODE_SELECT: &str = "SELECT id, project_id, number, title, outline_json, script, coalesce(status, 'draft') FROM episodes";

fn episode_row(r: &Row) -> rusqlite::Result<Episode> {
    Ok(Episode {
        id: r.get(0)?,
        project_id: r.get(1)?,
        number: r.get(2)?,
        title: r.get(3)?,
        outline: r
            .get::<_, Option<String>>(4)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        script: r.get(5)?,
        status: r.get(6)?,
    })
}

const SCENE_SELECT: &str =
    "SELECT id, episode_id, number, location, time_of_day, interior, summary, cast_json,
    beats_json, continuity_json, locked, location_id FROM scenes";

fn scene_row(r: &Row) -> rusqlite::Result<Scene> {
    Ok(Scene {
        id: r.get(0)?,
        episode_id: r.get(1)?,
        number: r.get(2)?,
        location: r.get(3)?,
        time_of_day: r.get(4)?,
        interior: r.get(5)?,
        summary: r.get(6)?,
        cast: json_list(r.get(7)?),
        beats: json_list(r.get(8)?),
        continuity: json_list(r.get(9)?),
        locked: r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
        location_id: r.get(11)?,
    })
}

fn json_list(s: Option<String>) -> Vec<String> {
    s.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn hash_value(tag: &str, parts: &[&str]) -> String {
    let mut all = vec![tag];
    all.extend_from_slice(parts);
    hash(&all)
}

impl Studio {
    pub fn latest_step(&self, project_id: i64, step: &str) -> Result<Option<StoryStep>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, version, output_json, confirmed_at IS NOT NULL FROM story_steps
                 WHERE project_id = ?1 AND step = ?2 ORDER BY version DESC LIMIT 1",
                params![project_id, step],
                |r| {
                    Ok(StoryStep {
                        id: r.get(0)?,
                        version: r.get(1)?,
                        output: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                        confirmed: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// The latest version, if it is the confirmed one.
    pub fn confirmed_step(&self, project_id: i64, step: &str) -> Result<Option<StoryStep>> {
        Ok(self.latest_step(project_id, step)?.filter(|s| s.confirmed))
    }

    pub fn get_episode(&self, id: i64) -> Result<Episode> {
        self.conn()
            .query_row(
                &format!("{EPISODE_SELECT} WHERE id = ?1"),
                [id],
                episode_row,
            )
            .optional()?
            .with_context(|| t!("error.no_episode", id = id))
    }

    pub fn list_episodes(&self, project_id: i64) -> Result<Vec<Episode>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{EPISODE_SELECT} WHERE project_id = ?1 ORDER BY number"
        ))?;
        let rows = stmt
            .query_map([project_id], episode_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_scene(&self, id: i64) -> Result<Scene> {
        self.conn()
            .query_row(&format!("{SCENE_SELECT} WHERE id = ?1"), [id], scene_row)
            .optional()?
            .with_context(|| t!("error.no_scene", id = id))
    }

    pub fn list_scenes(&self, episode_id: i64) -> Result<Vec<Scene>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{SCENE_SELECT} WHERE episode_id = ?1 ORDER BY number"
        ))?;
        let rows = stmt
            .query_map([episode_id], scene_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Character names from the confirmed design: the only names scenes may use.
    pub fn cast_names(&self, project_id: i64) -> Result<Vec<String>> {
        Ok(match self.confirmed_step(project_id, "design")? {
            Some(d) => serde_json::from_value::<SeriesDesign>(d.output)?
                .characters
                .into_iter()
                .map(|c| c.name.trim().to_string())
                .collect(),
            None => vec![],
        })
    }

    pub fn script_view(&self, project_id: i64) -> Result<ScriptView> {
        let (states, current, _) = self.analyze_script(project_id, &Scope::default())?;
        let mut episodes = vec![];
        for e in self.list_episodes(project_id)? {
            let scenes = self.list_scenes(e.id)?;
            episodes.push((e, scenes));
        }
        Ok(ScriptView {
            states,
            current,
            creative: self.latest_step(project_id, "creative")?,
            design: self.latest_step(project_id, "design")?,
            episodes,
        })
    }

    /// Stage states, the current stage, and the plan for it.
    fn analyze_script(
        &self,
        project_id: i64,
        scope: &Scope,
    ) -> Result<([StageState; 4], usize, PlanDraft)> {
        use StageState::*;
        let project = self.get_project(project_id)?;
        let flight = self.in_flight(project_id)?;
        let running = |kind: &str| flight.iter().any(|(k, _, _)| k == kind);
        let note = scope.note.clone().filter(|n| !n.trim().is_empty());
        let mut states = [Locked; 4];

        // One project-level step (creative, design): stale when its input hash moved on.
        let project_step =
            |idx: usize, step: &str, input: String| -> Result<(StageState, Option<JobSpec>)> {
                let kind = format!("writer.{step}");
                let latest = self.latest_step(project_id, step)?;
                let fresh = self
                    .last_input_hash(&kind, "project", project_id)?
                    .as_deref()
                    == Some(&input);
                let state = if running(&kind) {
                    Running
                } else if latest.is_none() || !fresh {
                    Todo
                } else if !latest.as_ref().is_some_and(|s| s.confirmed) {
                    Review
                } else {
                    Done
                };
                let wanted = state == Todo || (note.is_some() && state == Review);
                Ok((
                    state,
                    wanted.then(|| JobSpec {
                        kind,
                        lane: "text".into(),
                        target_kind: "project".into(),
                        target_id: project_id,
                        input_hash: input,
                        label: if note.is_some() {
                            t!("story.rewrite", name = stage_name(STAGES[idx]))
                        } else {
                            t!("story.generate", name = stage_name(STAGES[idx]))
                        }
                        .into(),
                        payload: json!({ "note": note, "base": latest.map(|s| s.id) }),
                        estimate: 0.0,
                        deps: vec![],
                    }),
                ))
            };

        let mut parts = vec![
            project.title.as_str(),
            project.logline.as_deref().unwrap_or(""),
        ];
        // Only when present, so projects without a novel keep their old hash.
        parts.extend(project.source_text.as_deref());
        let creative_in = hash_value("creative", &parts);
        let job;
        (states[0], job) = project_step(0, "creative", creative_in)?;
        if states[0] != Done {
            return Ok((states, 0, draft(0, states[0], job)));
        }
        let creative = self
            .confirmed_step(project_id, "creative")?
            .context(t!("error.creative_unconfirmed"))?;
        let job;
        (states[1], job) = project_step(
            1,
            "design",
            hash_value("design", &[&creative.id.to_string()]),
        )?;
        if states[1] != Done {
            return Ok((states, 1, draft(1, states[1], job)));
        }
        let design = self
            .confirmed_step(project_id, "design")?
            .context(t!("error.design_unconfirmed"))?;
        let design_md = design_md(&serde_json::from_value(design.output.clone())?);

        // Per-episode stages: stale per episode; the stage is done when every episode is.
        let episodes: Vec<Episode> = self
            .list_episodes(project_id)?
            .into_iter()
            .filter(|e| scope.episode_ids.is_empty() || scope.episode_ids.contains(&e.id))
            .collect();
        for (idx, kind) in [(2, "writer.episode"), (3, "writer.scenes")] {
            let mut items = vec![];
            let (mut todo, mut review) = (false, false);
            for e in &episodes {
                let input = if idx == 2 {
                    hash_value("episode", &[&design_md, &e.outline.to_string()])
                } else {
                    hash_value("scenes", &[e.script.as_deref().unwrap_or("")])
                };
                let fresh = self.last_input_hash(kind, "episode", e.id)?.as_deref() == Some(&input);
                let locked = idx == 3 && self.list_scenes(e.id)?.iter().any(|s| s.locked);
                let confirmed = if idx == 2 {
                    e.status != "draft"
                } else {
                    e.status == "scenes_confirmed"
                };
                // A stale episode with locked scenes is left alone (locked items never rerun).
                let stale = !fresh && !locked;
                todo |= stale;
                review |= !stale && !confirmed;
                let rewrite = note.is_some() && !scope.episode_ids.is_empty();
                if (stale || rewrite) && !flight.iter().any(|(k, _, id)| k == kind && *id == e.id) {
                    items.push(JobSpec {
                        kind: kind.into(),
                        lane: "text".into(),
                        target_kind: "episode".into(),
                        target_id: e.id,
                        input_hash: input,
                        label: if idx == 2 {
                            t!("story.episode_script", n = e.number)
                        } else {
                            t!("story.episode_scenes", n = e.number)
                        }
                        .into(),
                        payload: json!({ "note": note }),
                        estimate: 0.0,
                        deps: vec![],
                    });
                }
            }
            states[idx] = if running(kind) {
                Running
            } else if todo {
                Todo
            } else if review {
                Review
            } else {
                Done
            };
            if states[idx] != Done || !items.is_empty() {
                let label = match (states[idx], items.len()) {
                    (_, 0) => draft(idx, states[idx], None).label,
                    (_, n) if idx == 2 => t!("story.generate_scripts", n = n).into(),
                    (_, n) => t!("story.split_scenes", n = n).into(),
                };
                return Ok((states, idx, PlanDraft { label, items }));
            }
        }
        Ok((
            states,
            4,
            PlanDraft {
                label: t!("story.up_to_date").into(),
                items: vec![],
            },
        ))
    }

    /// The drama format's planner for the script stage.
    pub(crate) fn plan_script(&self, project: &Project, scope: &Scope) -> Result<PlanDraft> {
        Ok(self.analyze_script(project.id, scope)?.2)
    }

    /// Confirms the current stage. Returns the next stage index.
    pub fn confirm_step(&self, project_id: i64, stage: &str) -> Result<usize> {
        let idx = STAGES
            .iter()
            .position(|k| *k == stage)
            .with_context(|| t!("error.no_stage", stage = stage))?;
        let (states, _, _) = self.analyze_script(project_id, &Scope::default())?;
        if states[idx] != StageState::Review {
            bail!(t!("error.cannot_confirm", name = stage_name(STAGES[idx])));
        }
        let now = db::now();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        match stage {
            "creative" | "design" => {
                tx.execute(
                    "UPDATE story_steps SET confirmed_at = ?1, status = 'confirmed' WHERE id =
                     (SELECT id FROM story_steps WHERE project_id = ?2 AND step = ?3 ORDER BY version DESC LIMIT 1)",
                    params![now, project_id, stage],
                )?;
                if stage == "design" {
                    let output: String = tx.query_row(
                        "SELECT output_json FROM story_steps WHERE project_id = ?1 AND step = 'design' ORDER BY version DESC LIMIT 1",
                        [project_id],
                        |r| r.get(0),
                    )?;
                    let design: SeriesDesign = serde_json::from_str(&output)?;
                    for e in &design.episodes {
                        tx.execute(
                            "INSERT INTO episodes (project_id, number, title, outline_json, status, created_at, updated_at)
                             VALUES (?1, ?2, ?3, ?4, 'draft', ?5, ?5)
                             ON CONFLICT(project_id, number) DO UPDATE SET title = excluded.title,
                               outline_json = excluded.outline_json, updated_at = excluded.updated_at",
                            params![project_id, e.number, e.title, serde_json::to_string(e)?, now],
                        )?;
                    }
                    tx.execute(
                        "DELETE FROM episodes WHERE project_id = ?1 AND number > ?2",
                        params![project_id, design.episodes.len() as i64],
                    )?;
                }
            }
            "episodes" => {
                tx.execute(
                    "UPDATE episodes SET status = 'script_confirmed', confirmed_at = ?1
                     WHERE project_id = ?2 AND status = 'draft' AND script IS NOT NULL",
                    params![now, project_id],
                )?;
            }
            _ => {
                tx.execute(
                    "UPDATE episodes SET status = 'scenes_confirmed' WHERE project_id = ?1
                     AND status = 'script_confirmed' AND EXISTS (SELECT 1 FROM scenes s WHERE s.episode_id = episodes.id)",
                    [project_id],
                )?;
            }
        }
        tx.execute(
            "UPDATE projects SET updated_at = ?1 WHERE id = ?2",
            params![now, project_id],
        )?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(project_id));
        Ok(idx + 1)
    }

    /// Hand edit of one episode's script. Its scenes go stale.
    pub fn update_script(&self, episode_id: i64, script: &str, actor: Actor) -> Result<i64> {
        let e = self.get_episode(episode_id)?;
        if script.trim().is_empty() {
            bail!(t!("error.empty_script"));
        }
        // shortcut: no size cap on hand edits; add one with import limits (M9).
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE episodes SET script = ?1, updated_at = ?2 WHERE id = ?3",
            params![script, db::now(), episode_id],
        )?;
        let v = revisions::record(
            &tx,
            "episode",
            episode_id,
            &json!({ "title": e.title, "script": script }),
            actor,
            Some(&t!("revision.manual")),
        )?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(e.project_id));
        Ok(v)
    }
}

fn draft(idx: usize, state: StageState, job: Option<JobSpec>) -> PlanDraft {
    let name = stage_name(STAGES[idx]);
    let label = match (&job, state) {
        (Some(j), _) => j.label.clone(),
        (None, StageState::Running) => t!("story.generating", name = name).into(),
        (None, StageState::Review) => t!("story.waiting", name = name).into(),
        (None, _) => t!("story.stage_up_to_date", name = name).into(),
    };
    PlanDraft {
        label,
        items: job.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::StageState::*;
    use crate::Studio;
    use crate::engine::Scope;
    use crate::revisions::Actor;
    use crate::testutil::{demo, temp_root};

    fn run(s: &Studio, pid: i64, scope: Scope) -> String {
        let plan = s.plan(pid, scope, "gui").unwrap();
        let label = plan.label.clone();
        s.commit_plan(plan.id, "gui").unwrap();
        s.run_until_idle().unwrap();
        label
    }

    #[test]
    fn script_stage_end_to_end_with_mock() {
        let s = Studio::open_ephemeral(&temp_root("story")).unwrap();
        let p = demo(&s, "mock-text");
        assert!(s.confirm_step(p.id, "creative").is_err());

        assert_eq!(run(&s, p.id, Scope::default()), "Generate Concept");
        assert_eq!(
            s.script_view(p.id).unwrap().states,
            [Review, Locked, Locked, Locked]
        );
        // Revise makes a second version.
        let note = Scope {
            note: Some("更虐一点".into()),
            ..Default::default()
        };
        assert_eq!(run(&s, p.id, note), "Rewrite Concept as asked");
        assert_eq!(s.latest_step(p.id, "creative").unwrap().unwrap().version, 2);
        // A hand edit is version 3, waiting for confirmation; no model call is planned for it.
        let mut c: crate::agents::writer::Creative =
            serde_json::from_value(s.latest_step(p.id, "creative").unwrap().unwrap().output)
                .unwrap();
        c.title = "雨夜".into();
        assert_eq!(s.edit_creative(p.id, &c).unwrap(), 3);
        assert_eq!(s.script_view(p.id).unwrap().states[0], Review);
        assert!(
            s.plan(p.id, Scope::default(), "gui")
                .unwrap()
                .items
                .is_empty()
        );
        c.episode_count = 0;
        assert!(s.edit_creative(p.id, &c).is_err());
        assert_eq!(s.confirm_step(p.id, "creative").unwrap(), 1);
        assert_eq!(
            s.confirmed_step(p.id, "creative").unwrap().unwrap().output["title"],
            "雨夜"
        );

        assert_eq!(run(&s, p.id, Scope::default()), "Generate Series design");
        s.confirm_step(p.id, "design").unwrap();
        let episodes = s.list_episodes(p.id).unwrap();
        assert_eq!(episodes.len(), 2);

        assert_eq!(
            run(&s, p.id, Scope::default()),
            "Generate episode scripts (2)"
        );
        s.confirm_step(p.id, "episodes").unwrap();
        assert_eq!(run(&s, p.id, Scope::default()), "Split scenes (2)");
        let scenes = s.list_scenes(episodes[0].id).unwrap();
        assert_eq!(scenes.len(), 2);
        assert_eq!(scenes[1].cast, ["林夏", "顾言"], "unknown 路人甲 dropped");
        s.confirm_step(p.id, "scenes").unwrap();
        let view = s.script_view(p.id).unwrap();
        assert_eq!((view.states, view.current), ([Done; 4], 4));
        assert_eq!(
            s.plan(p.id, Scope::default(), "gui").unwrap().label,
            "The script is up to date"
        );

        // A hand edit makes only that episode's scenes stale; undo brings the old script back.
        let e = &episodes[0];
        let before = s.get_episode(e.id).unwrap().script.unwrap();
        let v = s
            .update_script(e.id, "【场 1】天台 · 夜\n顾言：走吧。", Actor::User)
            .unwrap();
        assert_eq!(v, 2);
        let plan = s.plan(p.id, Scope::default(), "gui").unwrap();
        assert_eq!(plan.label, "Split scenes (1)");
        assert_eq!(plan.items[0].target_id, e.id);
        s.undo("episode", e.id, 1, Actor::User).unwrap();
        assert_eq!(s.get_episode(e.id).unwrap().script.unwrap(), before);
        assert_eq!(
            s.revisions("episode", e.id).unwrap()[0].reason.as_deref(),
            Some("Restored to version 1")
        );
        assert_eq!(
            s.plan(p.id, Scope::default(), "gui").unwrap().label,
            "The script is up to date"
        );
    }

    #[test]
    fn locked_scenes_are_not_regenerated() {
        let s = Studio::open_ephemeral(&temp_root("locked")).unwrap();
        let p = demo(&s, "mock-text");
        for stage in ["creative", "design", "episodes"] {
            run(&s, p.id, Scope::default());
            s.confirm_step(p.id, stage).unwrap();
        }
        run(&s, p.id, Scope::default());
        let e = &s.list_episodes(p.id).unwrap()[0];
        s.conn()
            .execute("UPDATE scenes SET locked = 1 WHERE episode_id = ?1", [e.id])
            .unwrap();
        s.update_script(e.id, "改过的剧本", Actor::User).unwrap();
        let plan = s.plan(p.id, Scope::default(), "gui").unwrap();
        assert!(plan.items.iter().all(|i| i.target_id != e.id));
    }
}
