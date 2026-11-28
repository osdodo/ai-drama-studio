//! Shots: read, address (`S03-02`), patch with impact, lock.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::compiler::{spec::ShotSpec, vocab};
use crate::revisions::{self, Actor};
use crate::{Studio, db};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Line {
    /// `None` = narrator / unknown speaker
    pub character_id: Option<i64>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Shot {
    pub id: i64,
    pub scene_id: i64,
    pub episode_id: i64,
    pub scene_number: i64,
    pub number: i64,
    pub spec: ShotSpec,
    pub dialogue: Vec<Line>,
    pub narration: Option<String>,
    pub locked: bool,
    /// Only this model may generate the shot's video.
    pub model_pin: Option<String>,
    /// Pipeline template key to use instead of the one matching the shot's class.
    pub pipeline_pin: Option<String>,
    /// Pipeline node ids this shot skips.
    pub skip: Vec<String>,
}

impl Shot {
    /// `S03-02`
    pub fn address(&self) -> String {
        format!("S{:02}-{:02}", self.scene_number, self.number)
    }
}

/// What a patch did to downstream work.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Impact {
    pub revision: i64,
    /// Slots whose current version no longer matches, e.g. `first`.
    pub stale: Vec<String>,
    /// Foreseeable problems, e.g. the dialogue track is now longer than the shot.
    pub conflicts: Vec<String>,
}

const SELECT: &str =
    "SELECT s.id, s.scene_id, c.episode_id, c.number, s.number, s.spec_json, s.dialogue_json,
    s.narration, s.locked, s.model_pin, s.pipeline_pin, s.skip_json FROM shots s JOIN scenes c ON c.id = s.scene_id";

fn shot_row(r: &Row) -> rusqlite::Result<Shot> {
    Ok(Shot {
        id: r.get(0)?,
        scene_id: r.get(1)?,
        episode_id: r.get(2)?,
        scene_number: r.get(3)?,
        number: r.get(4)?,
        spec: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
        dialogue: r
            .get::<_, Option<String>>(6)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        narration: r.get(7)?,
        locked: r.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        model_pin: r.get(9)?,
        pipeline_pin: r.get(10)?,
        skip: r
            .get::<_, Option<String>>(11)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
    })
}

/// Parses `S03-02` / `s3-2` / `3-2` into (scene, shot).
pub fn parse_address(addr: &str) -> Option<(i64, i64)> {
    let a = addr.trim().trim_start_matches(['S', 's']);
    let (scene, shot) = a.split_once('-')?;
    Some((scene.trim().parse().ok()?, shot.trim().parse().ok()?))
}

impl Studio {
    pub fn list_shots(&self, episode_id: i64) -> Result<Vec<Shot>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE c.episode_id = ?1 ORDER BY c.number, s.number"
        ))?;
        let rows = stmt
            .query_map([episode_id], shot_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_shot(&self, id: i64) -> Result<Shot> {
        self.conn()
            .query_row(&format!("{SELECT} WHERE s.id = ?1"), [id], shot_row)
            .optional()?
            .with_context(|| t!("error.no_shot", id = id))
    }

    pub fn find_shot(&self, episode_id: i64, address: &str) -> Result<Shot> {
        let (scene, shot) =
            parse_address(address).with_context(|| t!("error.bad_address", address = address))?;
        self.conn()
            .query_row(
                &format!("{SELECT} WHERE c.episode_id = ?1 AND c.number = ?2 AND s.number = ?3"),
                params![episode_id, scene, shot],
                shot_row,
            )
            .optional()?
            .with_context(|| t!("error.no_address", address = address))
    }

    /// Merges `patch` (top-level ShotSpec fields) into the shot. Enum fields also accept
    /// natural language through the vocab (「仰拍」 → `low`). Locked shots refuse.
    pub fn patch_shot(&self, id: i64, patch: &Value, actor: Actor) -> Result<Impact> {
        let shot = self.get_shot(id)?;
        if shot.locked {
            bail!(t!("error.locked_edit", address = shot.address()));
        }
        let before = self.frame_input_hash(&shot).ok();
        let video_before = self.video_input_hash(&shot).ok().flatten();
        let mut spec = serde_json::to_value(&shot.spec)?;
        for (k, v) in patch.as_object().context(t!("error.patch_object"))? {
            if spec.get(k).is_none() {
                bail!(t!("error.no_field", field = k));
            }
            let v = match v.as_str() {
                Some(text)
                    if vocab::vocab().contains_key(k) && !vocab::vocab()[k].contains_key(text) =>
                {
                    json!(vocab::parse(k, text).with_context(|| t!(
                        "error.unknown_value",
                        field = k,
                        text = text
                    ))?)
                }
                _ => v.clone(),
            };
            spec[k] = v;
        }
        let mut spec: ShotSpec = serde_json::from_value(spec)
            .map_err(|e| anyhow::anyhow!(t!("error.bad_param", error = e)))?;
        spec.normalize(!shot.dialogue.is_empty());
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE shots SET spec_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![serde_json::to_string(&spec)?, db::now(), id],
        )?;
        let snapshot =
            json!({ "spec": spec, "dialogue": shot.dialogue, "narration": shot.narration });
        let revision = revisions::record(
            &tx,
            "shot",
            id,
            &snapshot,
            actor,
            Some(&t!("revision.shot")),
        )?;
        tx.commit()?;
        drop(conn);
        let patched = self.get_shot(id)?;
        let after = self.frame_input_hash(&patched).ok();
        let video_after = self.video_input_hash(&patched).ok().flatten();
        let mut stale = vec![];
        if let Some(g) = self.selected_generation("shot", id, "first")?
            && before != after
            && Some(&g.input_hash) != after.as_ref()
        {
            stale.push("first".into());
        }
        // A new first frame means a new video too.
        if let Some(g) = self.selected_generation("shot", id, "video")?
            && (!stale.is_empty()
                || (video_before != video_after && Some(&g.input_hash) != video_after.as_ref()))
        {
            stale.push("video".into());
        }
        let mut conflicts = vec![];
        if let Some(h) = self.dialogue_input_hash(&patched)?
            && let Some(g) = self.selected_generation("shot", id, "dialogue")?
            && g.input_hash == h
            && let Some(ms) = g.duration_ms.filter(|ms| *ms > patched.spec.duration_ms)
        {
            let (a, b) = (ms as f64 / 1000.0, patched.spec.duration_ms as f64 / 1000.0);
            conflicts.push(
                t!(
                    "conflict.dialogue_long",
                    a = format!("{a:.1}"),
                    b = format!("{b:.1}"),
                    fit = if a / b > 1.2 {
                        t!("conflict.still_over")
                    } else {
                        t!("conflict.fits")
                    }
                )
                .into(),
            );
        }
        let project_id = self.get_episode(shot.episode_id)?.project_id;
        self.emit(Some(project_id));
        Ok(Impact {
            revision,
            stale,
            conflicts,
        })
    }

    /// Removes a shot and its versions' rows (files stay on disk). Locked shots refuse.
    pub fn delete_shot(&self, id: i64) -> Result<()> {
        let shot = self.get_shot(id)?;
        if shot.locked {
            bail!(t!("error.locked_delete", address = shot.address()));
        }
        let conn = self.conn();
        conn.execute(
            "DELETE FROM generations WHERE owner_kind = 'shot' AND owner_id = ?1",
            [id],
        )?;
        conn.execute("DELETE FROM shots WHERE id = ?1", [id])?;
        drop(conn);
        self.emit(Some(self.get_episode(shot.episode_id)?.project_id));
        Ok(())
    }

    /// Pin template: produce this shot with pipeline `key`; `None` picks one by the shot's class.
    pub fn set_pipeline_pin(&self, id: i64, key: Option<&str>) -> Result<()> {
        let shot = self.get_shot(id)?;
        if shot.locked {
            bail!(t!("error.shot_locked", address = shot.address()));
        }
        if let Some(k) = key
            && !self.pipelines()?.iter().any(|p| p.key == k)
        {
            bail!(t!("error.no_template", key = k));
        }
        self.conn().execute(
            "UPDATE shots SET pipeline_pin = ?1 WHERE id = ?2",
            params![key, id],
        )?;
        self.emit(Some(self.get_episode(shot.episode_id)?.project_id));
        Ok(())
    }

    /// Skip a step: a skipped pipeline node (and what depends on it) is not planned for this shot.
    pub fn set_skip(&self, id: i64, node: &str, skip: bool) -> Result<()> {
        let mut shot = self.get_shot(id)?;
        if shot.locked {
            bail!(t!("error.shot_locked", address = shot.address()));
        }
        shot.skip.retain(|n| n != node);
        if skip {
            shot.skip.push(node.to_string());
        }
        let json = (!shot.skip.is_empty())
            .then(|| serde_json::to_string(&shot.skip))
            .transpose()?;
        self.conn().execute(
            "UPDATE shots SET skip_json = ?1 WHERE id = ?2",
            params![json, id],
        )?;
        self.emit(Some(self.get_episode(shot.episode_id)?.project_id));
        Ok(())
    }

    pub fn lock_shot(&self, id: i64, locked: bool) -> Result<()> {
        let shot = self.get_shot(id)?;
        self.conn().execute(
            "UPDATE shots SET locked = ?1 WHERE id = ?2",
            params![locked, id],
        )?;
        self.emit(Some(self.get_episode(shot.episode_id)?.project_id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn addresses() {
        assert_eq!(super::parse_address("S03-02"), Some((3, 2)));
        assert_eq!(super::parse_address("s3-12"), Some((3, 12)));
        assert_eq!(super::parse_address("第三场"), None);
    }
}
