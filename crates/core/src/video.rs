//! `video.shot`: route late, submit, persist the vendor task id, poll, download,
//! trim to the shot's length. Failures move on to the next candidate; when none is left the
//! shot gets a still-frame push-in marked `degraded` and sent for review. Every step lands in
//! `jobs.route_json`, so "why this model" can be answered afterwards.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::compiler::{Compiled, video_size};
use crate::engine::{ClaimedJob, CostLine};
use crate::generations::{self, NewGeneration};
use crate::model::Project;
use crate::production::{reason, shot_dir};
use crate::providers::video::{PollState, VideoModel, VideoRequest};
use crate::providers::{self, ProviderError};
use crate::router::{Candidate, Need, Ranking, Rejected};
use crate::shots::Shot;
use crate::{Studio, db, media};

/// Longest Retry-After worth waiting for before trying another candidate.
const MAX_RATE_WAIT: Duration = Duration::from_secs(120);
const POLL_EVERY: Duration = Duration::from_secs(5);
const POLL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub account_id: i64,
    pub model: String,
    /// `ok` or a `ProviderError::kind`
    pub outcome: String,
    #[serde(default)]
    pub note: String,
}

/// `jobs.route_json`
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RouteLog {
    pub need: Need,
    /// Ranking at dispatch time, best first.
    pub candidates: Vec<Candidate>,
    pub rejected: Vec<Rejected>,
    pub attempts: Vec<Attempt>,
    pub chosen: Option<Candidate>,
    pub degraded: bool,
}

impl RouteLog {
    /// Why it gave up, for the queue: the last attempt's error, or that no model fits.
    pub fn why(&self) -> String {
        match self.attempts.last() {
            Some(a) if !a.note.is_empty() => format!("{}: {}", a.model, a.note),
            Some(_) => t!("provider.generation_failed").into(),
            None if self.candidates.is_empty() => {
                let rejected: Vec<String> = self
                    .rejected
                    .iter()
                    .map(|r| format!("{} {}", r.model, r.reason))
                    .collect();
                if rejected.is_empty() {
                    t!("video.no_model").into()
                } else {
                    t!("video.no_suitable", reasons = rejected.join("; ")).into()
                }
            }
            None => t!("video.no_attempt").into(),
        }
    }
}

/// Sleeps, except in tests.
fn pause(d: Duration) {
    if !cfg!(test) {
        std::thread::sleep(d);
    }
}

pub(crate) fn need(studio: &Studio, project: &Project, shot: &Shot) -> Result<Need> {
    let template_model = studio
        .pipeline_for(shot)?
        .node("video")
        .and_then(|(_, n)| n.params["model"].as_str().map(String::from))
        .filter(|m| m != "auto");
    Ok(Need {
        capability: "video".into(),
        // shortcut: image-to-video only; first_last / multi_ref / t2v routes come with the pipeline templates (M4).
        mode: "i2v".into(),
        duration_ms: shot.spec.duration_ms,
        aspect: project.aspect_ratio.clone(),
        class: crate::compiler::vocab::key_of(&shot.spec.class),
        refs: 1,
        pin: shot.model_pin.clone().or(template_model),
    })
}

impl Studio {
    fn video_client(&self, account_id: i64) -> Result<Box<dyn VideoModel>> {
        let account = self.get_account(account_id)?;
        let key = match &account.key_ref {
            Some(r) => self.secrets.get(r)?,
            None => None,
        };
        Ok(providers::video_model(&account, key)?)
    }

    /// Last-frame chaining: the last frame of this shot's selected video becomes the next shot's first
    /// frame, so the cut flows. Recorded as a manual version of the next shot's `first`, fresh
    /// for its current spec; the next shot's video goes stale and is regenerated from it.
    pub fn link_tail_frame(&self, shot_id: i64) -> Result<generations::Generation> {
        let shot = self.get_shot(shot_id)?;
        let video = self
            .selected_generation("shot", shot.id, "video")?
            .with_context(|| t!("error.link_no_video", address = shot.address()))?;
        let shots = self.list_shots(shot.episode_id)?;
        let next = shots
            .iter()
            .skip_while(|s| s.id != shot.id)
            .nth(1)
            .with_context(|| t!("error.last_shot", address = shot.address()))?;
        if next.locked {
            bail!(t!("error.shot_locked", address = next.address()));
        }
        let project = self.get_project(video.project_id)?;
        let pdir = self.project_dir(&project);
        let dir = shot_dir(self, next)?;
        let tmp = pdir.join(format!("{dir}/first_tail_{}.png", video.id));
        std::fs::create_dir_all(tmp.parent().context("bad path")?)?;
        media::last_frame(&self.media_path(&video)?, &tmp)?;
        let (w, h) = image::image_dimensions(&tmp)?;
        let input_hash = self.frame_input_hash(next)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let id = generations::insert(
            &tx,
            &NewGeneration {
                project_id: project.id,
                owner_kind: "shot",
                owner_id: next.id,
                media: "image",
                slot: "first",
                input_hash: &input_hash,
                template_key: "tail_link",
                template_version: 1,
                prompt: "",
                refs: &[video.id],
                account_id: None,
                model: "tail_link",
                job_id: None,
                parent_id: Some(video.id),
                reason: "manual",
            },
        )?;
        let rel = format!("{dir}/first_{id}.png");
        std::fs::rename(&tmp, pdir.join(&rel))?;
        generations::set_file(&tx, id, &rel, w, h)?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(project.id));
        self.selected_generation("shot", next.id, "first")?
            .context(t!("error.link_failed"))
    }

    /// Ranking a shot's video would get now; for plan estimates.
    pub fn route_video(&self, project: &Project, shot: &Shot) -> Result<Ranking> {
        self.route(project, &need(self, project, shot)?)
    }

    fn cancel_requested(&self, job_id: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT cancel_requested FROM jobs WHERE id = ?1",
            [job_id],
            |r| r.get(0),
        )?)
    }

    fn write_route(&self, job_id: i64, log: &RouteLog) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET route_json = ?1 WHERE id = ?2",
            params![serde_json::to_string(log)?, job_id],
        )?;
        Ok(())
    }

    /// Persists the vendor task before polling, so a restart polls instead of paying again.
    fn mark_external(&self, job_id: i64, c: &Candidate, task: Option<&str>) -> Result<()> {
        let status = if task.is_some() {
            "waiting_external"
        } else {
            "running"
        };
        self.conn().execute(
            "UPDATE jobs SET external_task_id = ?1, account_id = ?2, model = ?3, status = ?4 WHERE id = ?5",
            params![task, c.account_id, c.model, status, job_id],
        )?;
        self.emit(None);
        Ok(())
    }
}

pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let shot = studio.get_shot(job.target_id)?;
    if shot.locked {
        bail!(t!("error.shot_locked", address = shot.address()));
    }
    let c = studio
        .compile_video(&shot)?
        .context(t!("error.no_frame_yet"))?;
    let project = studio.get_project(job.project_id)?;
    let dir = shot_dir(studio, &shot)?;
    let raw = studio
        .project_dir(&project)
        .join(format!("{dir}/video_job{}_raw.mp4", job.id));
    std::fs::create_dir_all(raw.parent().context("bad path")?)?;

    let request = |cand: &Candidate| {
        let (w, h) = video_size(&cand.aspect);
        VideoRequest {
            model: cand.model.clone(),
            prompt: c.prompt.clone(),
            first_frame: c.refs.first().map(|r| r.path.clone()),
            duration_s: cand.duration_s,
            aspect: cand.aspect.clone(),
            width: w,
            height: h,
            ..Default::default()
        }
    };
    let mut log = match generate(
        studio,
        job,
        &project,
        need(studio, &project, &shot)?,
        request,
    )? {
        Outcome::Cancelled => return Ok(()),
        Outcome::Generated(cand, bytes, log) => {
            std::fs::write(&raw, bytes)?;
            return save(studio, job, &project, &shot, &c, Some(&cand), &raw, log);
        }
        Outcome::Exhausted(log) => log,
    };

    // Every candidate failed (or there were none): a still-frame push-in keeps the cut going.
    // shortcut: skips the lower-resolution / shorter-duration rungs of the fallback chain.
    let first = &c.refs.first().context(t!("error.no_frame_fallback"))?.path;
    let (w, h) = video_size(&project.aspect_ratio);
    media::still_motion(first, &raw, shot.spec.duration_ms, w, h)?;
    log.chosen = None;
    log.degraded = true;
    save(studio, job, &project, &shot, &c, None, &raw, log)
}

pub(crate) enum Outcome {
    Generated(Candidate, Vec<u8>, RouteLog),
    /// No candidate (left) produced a result.
    Exhausted(RouteLog),
    Cancelled,
}

/// Late-bound routing with retries and rerouting, shared by every submit/poll job:
/// rank candidates for `need`, try them in order with `request(candidate)`, keep `route_json`
/// up to date, and resume a vendor task after a restart instead of paying for a new one.
pub(crate) fn generate(
    studio: &Studio,
    job: &ClaimedJob,
    project: &Project,
    need: Need,
    request: impl Fn(&Candidate) -> VideoRequest,
) -> Result<Outcome> {
    let saved: Option<String> =
        studio
            .conn()
            .query_row("SELECT route_json FROM jobs WHERE id = ?1", [job.id], |r| {
                r.get(0)
            })?;
    let mut log = saved
        .and_then(|s| serde_json::from_str::<RouteLog>(&s).ok())
        .unwrap_or_else(|| RouteLog {
            need,
            candidates: vec![],
            rejected: vec![],
            attempts: vec![],
            chosen: None,
            degraded: false,
        });
    let mut tried: Vec<(i64, String)> = log
        .attempts
        .iter()
        .map(|a| (a.account_id, a.model.clone()))
        .collect();
    let mut resume = job.external_task_id.clone().zip(log.chosen.clone());
    loop {
        if studio.cancel_requested(job.id)? {
            studio.commit_job(job, vec![], |_| Ok(json!({})))?;
            return Ok(Outcome::Cancelled);
        }
        let (cand, task) = match resume.take() {
            Some((task, cand)) => (cand, Some(task)),
            None => {
                let ranking = studio.route(project, &log.need)?;
                if log.candidates.is_empty() {
                    log.candidates = ranking.ranked.clone();
                    log.rejected = ranking.rejected;
                }
                // A `switch_model` rework stays off the model that made the rejected result.
                let avoid = job.payload["avoid_model"].as_str();
                let Some(cand) = ranking
                    .ranked
                    .into_iter()
                    .filter(|c| Some(c.model.as_str()) != avoid)
                    .find(|c| !tried.contains(&(c.account_id, c.model.clone())))
                else {
                    return Ok(Outcome::Exhausted(log));
                };
                (cand, None)
            }
        };
        tried.push((cand.account_id, cand.model.clone()));
        log.chosen = Some(cand.clone());
        studio.write_route(job.id, &log)?;
        let mut req = request(&cand);
        let mut r = attempt(studio, job, &cand, &req, task, &mut log);
        // A rejected prompt gets one LLM safe rewrite on the same model before moving on.
        if matches!(r, Err(ProviderError::ContentRejected(_))) && !req.prompt.trim().is_empty() {
            match safe_rewrite(studio, &req.prompt) {
                Ok(prompt) => {
                    log.attempts.push(Attempt {
                        account_id: cand.account_id,
                        model: cand.model.clone(),
                        outcome: "rewrite".into(),
                        note: t!("video.rewrite_note", from = req.prompt, to = prompt).into(),
                    });
                    req.prompt = prompt;
                    r = attempt(studio, job, &cand, &req, None, &mut log);
                }
                Err(e) => log::warn!("safe rewrite failed: {e:#}"),
            }
        }
        if let Ok(bytes) = r {
            return Ok(Outcome::Generated(cand, bytes, log));
        }
    }
}

/// Rewrites a video prompt the vendor refused so it keeps the shot but drops what a content
/// filter trips on.
fn safe_rewrite(studio: &Studio, prompt: &str) -> Result<String> {
    let tc = studio.text_client("agent.director")?;
    let reply = tc.client.chat(&providers::ChatRequest {
        model: tc.model.clone(),
        messages: vec![
            providers::ChatMessage::system(
                "The video prompt below was refused by the vendor's content moderation. Keep the shot, characters, action and mood, and rephrase sensitive content (violence, gore, nudity, politics, brands, real people's names) in a subtler way. Output only the rewritten prompt.",
            ),
            providers::ChatMessage::user(prompt),
        ],
        temperature: Some(0.3),
        ..Default::default()
    })?;
    let out = reply.content.trim();
    if out.is_empty() || out == prompt.trim() {
        bail!(t!("error.rewrite_unchanged"));
    }
    Ok(out.to_string())
}

/// One candidate, with its retries for that candidate. Errors mean "try the next one".
fn attempt(
    studio: &Studio,
    job: &ClaimedJob,
    cand: &Candidate,
    req: &VideoRequest,
    mut task: Option<String>,
    log: &mut RouteLog,
) -> Result<Vec<u8>, ProviderError> {
    let client = studio
        .video_client(cand.account_id)
        .map_err(|e| ProviderError::Other(format!("{e:#}")))?;
    let mut retries = 0;
    loop {
        let r = submit_and_poll(studio, job, &*client, cand, req, task.take());
        if let Err(e) = studio.record_call(cand.account_id, &cand.model, r.as_ref().err()) {
            log::error!("could not record provider call: {e:#}");
        }
        log.attempts.push(Attempt {
            account_id: cand.account_id,
            model: cand.model.clone(),
            outcome: r.as_ref().err().map_or("ok", ProviderError::kind).into(),
            note: r.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
        });
        studio.write_route(job.id, log).ok();
        let wait = match &r {
            Ok(_) => return r,
            Err(ProviderError::RateLimited { retry_after }) if retries < 3 => {
                retry_after.unwrap_or(Duration::from_secs(2 << retries))
            }
            Err(ProviderError::Unavailable(_) | ProviderError::Timeout) if retries < 2 => {
                Duration::from_secs(2)
            }
            Err(_) => return r,
        };
        if wait > MAX_RATE_WAIT {
            return r;
        }
        pause(wait);
        retries += 1;
    }
}

fn submit_and_poll(
    studio: &Studio,
    job: &ClaimedJob,
    client: &dyn VideoModel,
    cand: &Candidate,
    req: &VideoRequest,
    resume: Option<String>,
) -> Result<Vec<u8>, ProviderError> {
    let db_err = |e: anyhow::Error| ProviderError::Other(format!("{e:#}"));
    let task = match resume {
        Some(t) => t,
        None => client.submit(req)?,
    };
    studio
        .mark_external(job.id, cand, Some(&task))
        .map_err(db_err)?;
    let started = Instant::now();
    let mut glitches = 0;
    loop {
        match client.poll(&task) {
            Ok(PollState::Done(bytes)) => {
                studio
                    .conn()
                    .execute(
                        "UPDATE jobs SET external_done_at = ?1 WHERE id = ?2",
                        params![db::now(), job.id],
                    )
                    .map_err(|e| db_err(e.into()))?;
                return Ok(bytes);
            }
            Ok(PollState::Pending) => {}
            // A hiccup while polling is not a failed generation: keep the paid task.
            Err(
                ProviderError::Unavailable(_)
                | ProviderError::Timeout
                | ProviderError::RateLimited { .. },
            ) if glitches < 5 => glitches += 1,
            Err(e) => {
                studio.mark_external(job.id, cand, None).map_err(db_err)?;
                return Err(e);
            }
        }
        if studio.cancel_requested(job.id).map_err(db_err)? {
            client.cancel(&task).ok();
            return Err(ProviderError::Other(t!("job.cancelled").into()));
        }
        if started.elapsed() > POLL_TIMEOUT {
            studio.mark_external(job.id, cand, None).map_err(db_err)?;
            return Err(ProviderError::Timeout);
        }
        pause(POLL_EVERY);
    }
}

#[allow(clippy::too_many_arguments)]
fn save(
    studio: &Studio,
    job: &ClaimedJob,
    project: &Project,
    shot: &Shot,
    c: &Compiled,
    cand: Option<&Candidate>,
    raw: &Path,
    log: RouteLog,
) -> Result<()> {
    let pdir = studio.project_dir(project);
    let dir = shot_dir(studio, shot)?;
    let trimmed = pdir.join(format!("{dir}/video_job{}.mp4", job.id));
    let cut = media::trim(raw, &trimmed, shot.spec.duration_ms);
    std::fs::remove_file(raw).ok();
    cut?;
    let duration = media::duration_ms(&trimmed).unwrap_or(shot.spec.duration_ms);
    let lineage = crate::qa::lineage(&job.payload);
    let why = match (log.degraded, lineage) {
        (true, _) => "degraded",
        (_, Some((_, why, _))) => why,
        _ => reason(studio, "shot", shot.id, "video")?,
    };
    studio.write_route(job.id, &log)?;
    let costs = cand
        .map(|c| CostLine {
            account_id: c.account_id,
            model: c.model.clone(),
            unit: "second",
            units: c.duration_s as f64,
        })
        .into_iter()
        .collect();
    let (w, h) = video_size(&cand.map_or(project.aspect_ratio.clone(), |c| c.aspect.clone()));
    let ref_ids: Vec<i64> = c.refs.iter().map(|r| r.generation_id).collect();
    let result = studio.commit_job(job, costs, |tx| {
        let id = generations::insert(
            tx,
            &NewGeneration {
                project_id: project.id,
                owner_kind: "shot",
                owner_id: shot.id,
                media: "video",
                slot: "video",
                input_hash: &c.input_hash,
                template_key: c.template_key,
                template_version: c.template_version,
                prompt: &c.prompt,
                refs: &ref_ids,
                account_id: cand.map(|c| c.account_id),
                model: cand.map_or("still_motion", |c| c.model.as_str()),
                job_id: Some(job.id),
                parent_id: lineage.map(|l| l.0),
                reason: why,
            },
        )?;
        if let Some((_, _, attempt)) = lineage {
            generations::set_attempt(tx, id, attempt)?;
        }
        let rel = format!("{dir}/video_{id}.mp4");
        std::fs::rename(&trimmed, pdir.join(&rel))?;
        generations::set_file(tx, id, &rel, w, h)?;
        generations::set_duration(tx, id, duration)?;
        if log.degraded {
            tx.execute(
                "INSERT INTO reviews (generation_id, status, note, created_at) VALUES (?1, 'pending', ?2, ?3)",
                params![id, t!("video.all_failed"), db::now()],
            )?;
        }
        Ok(json!({ "generation_id": id, "degraded": log.degraded }))
    });
    std::fs::remove_file(&trimmed).ok(); // left over only when the job was cancelled
    result
}
