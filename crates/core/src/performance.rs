//! Performance-reference shots: film yourself acting a shot, and the character does it.
//! The keyframe gives the look (character in the scene), the performance video gives motion and
//! expression; its own sound can serve as the line, already in sync with the mouth.

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::compiler::spec::GenMode;
use crate::compiler::video_size;
use crate::engine::{ClaimedJob, CostLine, hash};
use crate::generations::{self, Generation, NewGeneration};
use crate::production::shot_dir;
use crate::providers::video::VideoRequest;
use crate::revisions::Actor;
use crate::router::{Candidate, Need};
use crate::shots::Shot;
use crate::video::{Outcome, generate};
use crate::{Studio, media};

impl Studio {
    /// Set as performance reference: copies `path` into the shot as its performance and switches the shot to
    /// `motion_ref`, so it is produced by the performance-driven template.
    pub fn set_performance(&self, shot_id: i64, path: &std::path::Path) -> Result<Generation> {
        let shot = self.get_shot(shot_id)?;
        if shot.locked {
            bail!(t!("error.shot_locked", address = shot.address()));
        }
        let duration = media::duration_ms(path).context(t!("error.no_duration"))?;
        if duration < 500 {
            bail!(t!("error.performance_short"));
        }
        let project = self.get_project(self.get_episode(shot.episode_id)?.project_id)?;
        let pdir = self.project_dir(&project);
        let dir = shot_dir(self, &shot)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        let tmp = pdir.join(format!("{dir}/performance_upload.{ext}"));
        std::fs::create_dir_all(tmp.parent().context("bad path")?)?;
        std::fs::copy(path, &tmp)
            .with_context(|| t!("error.copy_failed", path = path.display()))?;
        let id = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let id = generations::insert(
                &tx,
                &NewGeneration {
                    project_id: project.id,
                    owner_kind: "shot",
                    owner_id: shot.id,
                    media: "video",
                    slot: "performance",
                    input_hash: "",
                    template_key: "upload",
                    template_version: 1,
                    prompt: "",
                    refs: &[],
                    account_id: None,
                    model: "upload",
                    job_id: None,
                    parent_id: None,
                    reason: "manual",
                },
            )?;
            let rel = format!("{dir}/performance_{id}.{ext}");
            std::fs::rename(&tmp, pdir.join(&rel))?;
            generations::set_file(&tx, id, &rel, 0, 0)?;
            generations::set_duration(&tx, id, duration)?;
            tx.commit()?;
            id
        };
        if shot.spec.mode != GenMode::motion_ref {
            self.patch_shot(shot.id, &json!({ "mode": "motion_ref" }), Actor::User)?;
        }
        self.get_generation(id)
    }

    /// Back to a normal image-to-video shot; the performance versions stay on record.
    pub fn clear_performance(&self, shot_id: i64) -> Result<()> {
        self.patch_shot(shot_id, &json!({ "mode": "i2v" }), Actor::User)?;
        Ok(())
    }

    pub fn performance(&self, shot: &Shot) -> Result<Option<Generation>> {
        self.selected_generation("shot", shot.id, "performance")
    }

    /// What a performance-driven clip is made from: keyframe version, performance version, length.
    fn motion_hash(&self, shot: &Shot) -> Result<Option<String>> {
        let (Some(first), Some(perf)) = (
            self.selected_generation("shot", shot.id, "first")?,
            self.performance(shot)?,
        ) else {
            return Ok(None);
        };
        Ok(Some(hash(&[
            "motion",
            &first.uid,
            &perf.uid,
            &shot.spec.duration_ms.to_string(),
        ])))
    }

    /// The input hash the shot's current video should carry, whichever template makes it.
    pub fn video_input_hash(&self, shot: &Shot) -> Result<Option<String>> {
        if self.pipeline_for(shot)?.node("motion").is_some() {
            return self.motion_hash(shot);
        }
        Ok(self.compile_video(shot)?.map(|c| c.input_hash))
    }

    pub(crate) fn motion_need(&self, shot: &Shot, aspect: &str) -> Need {
        Need {
            capability: "remake".into(),
            mode: "animate".into(),
            duration_ms: shot.spec.duration_ms,
            aspect: aspect.into(),
            class: crate::compiler::vocab::key_of(&shot.spec.class),
            refs: 1,
            pin: shot.model_pin.clone(),
        }
    }
}

/// `video.motion`: drive the keyframe with the performance (an `animate` model).
pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let shot = studio.get_shot(job.target_id)?;
    if shot.locked {
        bail!(t!("error.shot_locked", address = shot.address()));
    }
    let input_hash = studio
        .motion_hash(&shot)?
        .context(t!("error.no_frame_or_performance"))?;
    let first = studio
        .selected_generation("shot", shot.id, "first")?
        .context(t!("error.no_frame"))?;
    let perf = studio
        .performance(&shot)?
        .context(t!("error.no_performance"))?;
    let project = studio.get_project(job.project_id)?;
    let pdir = studio.project_dir(&project);
    let dir = shot_dir(studio, &shot)?;
    // The performance, cut to the shot's length.
    let drive = pdir.join(format!("{dir}/drive_job{}.mp4", job.id));
    media::ffmpeg(&[
        "-i",
        media::path(&studio.media_path(&perf)?)?,
        "-t",
        &media::secs(shot.spec.duration_ms),
        "-pix_fmt",
        "yuv420p",
        media::path(&drive)?,
    ])?;
    let face = studio.media_path(&first)?;
    let request = |c: &Candidate| {
        let (w, h) = video_size(&c.aspect);
        VideoRequest {
            model: c.model.clone(),
            prompt: "The character in the first frame performs the reference video's motion and expressions; background, costume and camera stay as in the first frame".into(),
            first_frame: Some(face.clone()),
            duration_s: c.duration_s,
            aspect: c.aspect.clone(),
            width: w,
            height: h,
            drive_video: Some(drive.clone()),
            mode: Some("animate".into()),
        }
    };
    let outcome = generate(
        studio,
        job,
        &project,
        studio.motion_need(&shot, &project.aspect_ratio),
        request,
    );
    std::fs::remove_file(&drive).ok();
    let (cand, bytes) = match outcome? {
        Outcome::Cancelled => return Ok(()),
        Outcome::Exhausted(log) => {
            bail!(t!("error.motion_failed", why = log.why()))
        }
        Outcome::Generated(c, b, _) => (c, b),
    };
    let raw = pdir.join(format!("{dir}/video_job{}.mp4", job.id));
    std::fs::write(&raw, bytes)?;
    let got = media::duration_ms(&raw)?;
    let lineage = crate::qa::lineage(&job.payload);
    let why = match lineage {
        Some((_, why, _)) => why,
        None => crate::production::reason(studio, "shot", shot.id, "video")?,
    };
    let costs = vec![CostLine {
        account_id: cand.account_id,
        model: cand.model.clone(),
        unit: "second",
        units: cand.duration_s as f64,
    }];
    let (w, h) = video_size(&cand.aspect);
    let result = studio.commit_job(job, costs, |tx| {
        let id = generations::insert(
            tx,
            &NewGeneration {
                project_id: project.id,
                owner_kind: "shot",
                owner_id: shot.id,
                media: "video",
                slot: "video",
                input_hash: &input_hash,
                template_key: "video.motion",
                template_version: 1,
                prompt: "",
                refs: &[first.id, perf.id],
                account_id: Some(cand.account_id),
                model: &cand.model,
                job_id: Some(job.id),
                parent_id: lineage.map(|l| l.0),
                reason: why,
            },
        )?;
        if let Some((_, _, attempt)) = lineage {
            generations::set_attempt(tx, id, attempt)?;
        }
        let rel = format!("{dir}/video_{id}.mp4");
        std::fs::rename(&raw, pdir.join(&rel))?;
        generations::set_file(tx, id, &rel, w, h)?;
        generations::set_duration(tx, id, got)?;
        Ok(json!({ "generation_id": id }))
    });
    std::fs::remove_file(&raw).ok();
    result
}
