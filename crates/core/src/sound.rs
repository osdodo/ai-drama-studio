//! Voice-over: one `audio.tts` job per shot turns its lines (dialogue, then narration) into a
//! single dialogue track, each line in its speaker's voice. Per-line durations are kept in
//! `params_json` for subtitle timing.
//
// shortcut: no voice cloning, lip sync, SFX or per-line acting notes yet; voices are vendor
// voice names from `characters.voice_json` ({"voice": "alloy"}, set in the character's large
// view), else the vendor default.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::engine::{ClaimedJob, CostLine, hash};
use crate::generations::{self, NewGeneration};
use crate::model::Project;
use crate::production::{reason, shot_dir};
use crate::providers::speech::SpeechRequest;
use crate::providers::{self, ProviderError};
use crate::router::{Need, Ranking};
use crate::shots::Shot;
use crate::{Studio, media};

/// One spoken line: (voice, text).
type Line = (Option<String>, String);

fn tts_need() -> Need {
    Need {
        capability: "tts".into(),
        mode: String::new(),
        duration_ms: 0,
        aspect: String::new(),
        class: String::new(),
        refs: 0,
        pin: None,
    }
}

impl Studio {
    /// Character voice: the vendor voice name a character speaks with; empty = the vendor default.
    /// Its lines go stale and are voiced again on the next run.
    pub fn set_voice(&self, character_id: i64, voice: &str) -> Result<()> {
        let voice = voice.trim();
        let json = (!voice.is_empty()).then(|| json!({ "voice": voice }).to_string());
        let n = self.conn().execute(
            "UPDATE characters SET voice_json = ?1 WHERE id = ?2",
            params![json, character_id],
        )?;
        if n == 0 {
            bail!(t!("error.no_character"));
        }
        self.emit(None);
        Ok(())
    }

    pub fn voice(&self, character_id: i64) -> Result<Option<String>> {
        self.voice_of(Some(character_id))
    }

    fn voice_of(&self, character_id: Option<i64>) -> Result<Option<String>> {
        let Some(id) = character_id else {
            return Ok(None);
        };
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT voice_json FROM characters WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(json
            .and_then(|j| serde_json::from_str::<Value>(&j).ok())
            .and_then(|v| v["voice"].as_str().map(String::from)))
    }

    /// Lines a shot speaks, in order. Empty = silent shot.
    pub(crate) fn spoken_lines(&self, shot: &Shot) -> Result<Vec<Line>> {
        let mut lines = vec![];
        for l in shot.dialogue.iter().filter(|l| !l.text.trim().is_empty()) {
            lines.push((self.voice_of(l.character_id)?, l.text.trim().to_string()));
        }
        if let Some(n) = shot.narration.as_deref().filter(|n| !n.trim().is_empty()) {
            lines.push((None, n.trim().to_string()));
        }
        Ok(lines)
    }

    /// Hash of what the dialogue track says and in which voices; `None` for a silent shot.
    pub fn dialogue_input_hash(&self, shot: &Shot) -> Result<Option<String>> {
        let lines = self.spoken_lines(shot)?;
        if lines.is_empty() {
            return Ok(None);
        }
        Ok(Some(hash(&["tts", &serde_json::to_string(&lines)?])))
    }

    pub fn route_tts(&self, project: &Project) -> Result<Ranking> {
        self.route(project, &tts_need())
    }
}

pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let shot = studio.get_shot(job.target_id)?;
    let project = studio.get_project(job.project_id)?;
    let lines = studio.spoken_lines(&shot)?;
    let input_hash = studio
        .dialogue_input_hash(&shot)?
        .context(t!("error.no_lines"))?;
    let pdir = studio.project_dir(&project);
    let dir = shot_dir(studio, &shot)?;
    std::fs::create_dir_all(pdir.join(&dir))?;
    let tmp = |i: usize| pdir.join(format!("{dir}/line_job{}_{i}", job.id));

    let ranking = studio.route_tts(&project)?;
    let mut last_err = anyhow::anyhow!(t!("error.no_tts_model"));
    for cand in ranking.ranked {
        let client = {
            let account = studio.get_account(cand.account_id)?;
            let key = match &account.key_ref {
                Some(r) => studio.secrets.get(r)?,
                None => None,
            };
            providers::speech_model(&account, key)?
        };
        let mut files = vec![];
        let spoken: Result<(), ProviderError> =
            lines.iter().enumerate().try_for_each(|(i, (voice, text))| {
                let bytes = client.speak(&SpeechRequest {
                    model: cand.model.clone(),
                    text: text.clone(),
                    voice: voice.clone(),
                    speed: 1.0,
                })?;
                std::fs::write(tmp(i), bytes).map_err(|e| ProviderError::Other(e.to_string()))?;
                files.push(tmp(i));
                Ok(())
            });
        studio.record_call(cand.account_id, &cand.model, spoken.as_ref().err())?;
        if let Err(e) = spoken {
            log::warn!("tts {} failed: {e}", cand.model);
            for f in &files {
                std::fs::remove_file(f).ok();
            }
            last_err = e.into();
            continue;
        }
        let durations = files
            .iter()
            .map(|f| media::duration_ms(f))
            .collect::<Result<Vec<_>>>()?;
        let track = pdir.join(format!("{dir}/dialogue_job{}.wav", job.id));
        let joined = media::concat_audio(
            &files.iter().map(|p| p.as_path()).collect::<Vec<_>>(),
            &track,
        );
        for f in &files {
            std::fs::remove_file(f).ok();
        }
        joined?;
        let total = media::duration_ms(&track)?;
        let params = json!({
            "lines": lines.iter().zip(&durations).map(|((_, text), ms)| json!({ "text": text, "ms": ms })).collect::<Vec<_>>()
        });
        let chars: usize = lines.iter().map(|(_, t)| t.chars().count()).sum();
        let lineage = crate::qa::lineage(&job.payload);
        let why = match lineage {
            Some((_, why, _)) => why,
            None => reason(studio, "shot", shot.id, "dialogue")?,
        };
        let costs = vec![CostLine {
            account_id: cand.account_id,
            model: cand.model.clone(),
            unit: "char",
            units: chars as f64,
        }];
        let result = studio.commit_job(job, costs, |tx| {
            let id = generations::insert(
                tx,
                &NewGeneration {
                    project_id: project.id,
                    owner_kind: "shot",
                    owner_id: shot.id,
                    media: "audio",
                    slot: "dialogue",
                    input_hash: &input_hash,
                    template_key: "audio.tts",
                    template_version: 1,
                    prompt: &serde_json::to_string(&lines)?,
                    refs: &[],
                    account_id: Some(cand.account_id),
                    model: &cand.model,
                    job_id: Some(job.id),
                    parent_id: lineage.map(|l| l.0),
                    reason: why,
                },
            )?;
            let rel = format!("{dir}/dialogue_{id}.wav");
            std::fs::rename(&track, pdir.join(&rel))?;
            tx.execute(
                "UPDATE generations SET file = ?1 WHERE id = ?2",
                params![rel, id],
            )?;
            generations::set_duration(tx, id, total)?;
            generations::set_params(tx, id, &params)?;
            Ok(json!({ "generation_id": id }))
        });
        std::fs::remove_file(&track).ok(); // only left when cancelled
        return result;
    }
    if lines.is_empty() {
        bail!(t!("error.no_lines"));
    }
    Err(last_err)
}
