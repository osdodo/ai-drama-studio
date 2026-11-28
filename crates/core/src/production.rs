//! ② Characters & locations and ③ Storyboard for dramas: plan what is missing or stale, and run the image jobs.
//!
//! Order within a scope: art design → reference images + shot list → keyframes. Each press of
//! the run button plans what is possible now; the engine re-plans when a run finishes, so one
//! click goes all the way.

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::Studio;
use crate::agents::ImageClient;
use crate::agents::writer::design_md;
use crate::compiler::Compiled;
use crate::engine::{ClaimedJob, CostLine, JobSpec, PlanDraft, Scope, hash};
use crate::generations::{self, NewGeneration};
use crate::media;
use crate::model::Project;
use crate::providers::image::{ImageRequest, encode_png};
use crate::qa::Gate;

fn draft(label: impl Into<String>, items: Vec<JobSpec>) -> PlanDraft {
    PlanDraft {
        label: label.into(),
        items,
    }
}

fn item(
    kind: &str,
    lane: &str,
    target_kind: &str,
    target_id: i64,
    input_hash: String,
    label: impl Into<String>,
) -> JobSpec {
    JobSpec {
        kind: kind.into(),
        lane: lane.into(),
        target_kind: target_kind.into(),
        target_id,
        input_hash,
        label: label.into(),
        payload: json!({}),
        // shortcut: text jobs estimate 0 (token counts unknown before the call); images and videos are priced by the caller.
        estimate: 0.0,
        deps: vec![],
    }
}

impl Studio {
    pub(crate) fn plan_production(&self, project: &Project, scope: &Scope) -> Result<PlanDraft> {
        let pid = project.id;
        let storyboard = scope.stage.as_deref() == Some("storyboard");
        let Some(design) = self.confirmed_step(pid, "design")? else {
            return Ok(draft(t!("plan.confirm_design_first"), vec![]));
        };
        let flight = self.in_flight(pid)?;
        let busy = |kind: &str, tk: &str, id: i64| {
            flight
                .iter()
                .any(|(k, t, i)| k == kind && t == tk && *i == id)
        };
        let busy_kind = |kind: &str| flight.iter().any(|(k, _, _)| k == kind);

        // 1. Asset design.
        let design_text = design_md(&serde_json::from_value(design.output)?);
        let art_in = hash(&["art", &design_text, &self.scene_locations(pid)?.join("\n")]);
        if self
            .last_input_hash("art.design", "project", pid)?
            .as_deref()
            != Some(&art_in)
        {
            return Ok(if busy_kind("art.design") {
                draft(t!("plan.designing_assets"), vec![])
            } else {
                draft(
                    t!("plan.design_assets"),
                    vec![item(
                        "art.design",
                        "text",
                        "project",
                        pid,
                        art_in,
                        t!("plan.design_assets"),
                    )],
                )
            });
        }

        // 2. Reference images.
        let mut items = vec![];
        for a in self.list_assets(pid)? {
            let c = self.compile_asset(&a)?;
            let current = self
                .selected_generation(&a.kind, a.id, "ref_sheet")?
                .map(|g| crate::generations::current_hash(g, &c.input_hash));
            if current.as_ref() != Some(&c.input_hash) && !busy("asset.ref_image", &a.kind, a.id) {
                items.push(item(
                    "asset.ref_image",
                    "image",
                    &a.kind,
                    a.id,
                    c.input_hash,
                    t!("plan.ref_sheet", name = a.name),
                ));
            }
        }
        let image_price = self
            .image_client("image.default")
            .map_or(0.0, |ic| self.price(&ic.model, "image", 1.0));
        for i in &mut items {
            i.estimate = image_price;
        }
        let refs_pending = !items.is_empty() || busy_kind("asset.ref_image");
        if !storyboard {
            let label = match items.len() {
                0 if refs_pending => t!("plan.refs_generating").to_string(),
                0 => t!("plan.refs_up_to_date").to_string(),
                n => t!("plan.generate_refs", n = n).to_string(),
            };
            return Ok(draft(label, items));
        }

        // 3. One episode: shot list, then keyframes.
        let episodes = self.list_episodes(pid)?;
        let episode = match scope.episode_ids.first() {
            Some(id) => episodes
                .iter()
                .find(|e| e.id == *id)
                .context(t!("error.episode_not_in_project"))?,
            None => episodes.first().context(t!("error.no_episodes"))?,
        };
        let n = episode.number;
        if episode.status != "scenes_confirmed" {
            return Ok(draft(t!("plan.confirm_scenes_first", n = n), vec![]));
        }
        // Content only, no row ids: the hash must survive export / import.
        let characters: Vec<String> = self
            .list_assets(pid)?
            .into_iter()
            .filter(|a| a.kind == "character")
            .map(|a| a.name)
            .collect();
        let scenes: Vec<serde_json::Value> = self
            .list_scenes(episode.id)?
            .iter()
            .map(|c| {
                json!([
                    c.number,
                    c.location,
                    c.time_of_day,
                    c.interior,
                    c.summary,
                    c.cast,
                    c.beats,
                    c.continuity,
                    c.locked
                ])
            })
            .collect();
        let scenes = serde_json::to_string(&scenes)?;
        let dir_in = hash(&[
            "director",
            episode.script.as_deref().unwrap_or(""),
            &scenes,
            &characters.join(","),
        ]);
        let shots_fresh = self
            .last_input_hash("director.shots", "episode", episode.id)?
            .as_deref()
            == Some(&dir_in);
        if !shots_fresh && !busy("director.shots", "episode", episode.id) {
            items.push(item(
                "director.shots",
                "text",
                "episode",
                episode.id,
                dir_in,
                t!("plan.episode_shots", n = n),
            ));
        }
        if shots_fresh && !refs_pending {
            let grid = project.policy["keyframe"].as_str() == Some("grid");
            let mut stale: Vec<(i64, i64, String)> = vec![]; // (scene, shot, hash)
            // No TTS model configured = no voices.
            let tts = self.route_tts(project)?.ranked.into_iter().next();
            // Each shot runs its pipeline template: a node is planned once everything upstream
            // of it is fresh; skipped nodes and their dependents are left out.
            for shot in self
                .list_shots(episode.id)?
                .into_iter()
                .filter(|s| !s.locked)
            {
                let p = self.pipeline_for(&shot)?;
                let mut fresh: Vec<String> = vec![];
                for id in p.validate()? {
                    if shot.skip.contains(&id) || !p.upstream(&id).iter().all(|u| fresh.contains(u))
                    {
                        continue;
                    }
                    match p.nodes[&id].kind.as_str() {
                        "keyframe" => {
                            let h = self.frame_input_hash(&shot)?;
                            let current = self
                                .selected_generation("shot", shot.id, "first")?
                                .map(|g| g.input_hash);
                            if current.as_ref() == Some(&h) {
                                fresh.push(id);
                            } else if !busy("frame.image", "shot", shot.id) {
                                stale.push((shot.scene_id, shot.id, h.clone()));
                                if !grid {
                                    let mut it = item(
                                        "frame.image",
                                        "image",
                                        "shot",
                                        shot.id,
                                        h,
                                        t!("plan.first_frame", address = shot.address()),
                                    );
                                    it.estimate = image_price;
                                    items.push(it);
                                }
                            }
                        }
                        "video" => {
                            let Some(c) = self.compile_video(&shot)? else {
                                continue;
                            };
                            let current = self
                                .selected_generation("shot", shot.id, "video")?
                                .map(|g| g.input_hash);
                            if current.as_ref() == Some(&c.input_hash) {
                                fresh.push(id);
                                continue;
                            }
                            if busy("video.shot", "shot", shot.id) {
                                continue;
                            }
                            // No video model configured = no video items.
                            let Some(best) =
                                self.route_video(project, &shot)?.ranked.into_iter().next()
                            else {
                                continue;
                            };
                            let mut it = item(
                                "video.shot",
                                "video",
                                "shot",
                                shot.id,
                                c.input_hash,
                                t!("plan.video", address = shot.address()),
                            );
                            it.estimate = best.cost;
                            items.push(it);
                        }
                        "motion" => {
                            let Some(h) = self.video_input_hash(&shot)? else {
                                continue;
                            };
                            let current = self
                                .selected_generation("shot", shot.id, "video")?
                                .map(|g| g.input_hash);
                            if current.as_ref() == Some(&h) {
                                fresh.push(id);
                                continue;
                            }
                            if busy("video.motion", "shot", shot.id) {
                                continue;
                            }
                            // No motion-transfer model configured = no item.
                            let need = self.motion_need(&shot, &project.aspect_ratio);
                            let Some(best) = self.route(project, &need)?.ranked.into_iter().next()
                            else {
                                continue;
                            };
                            let mut it = item(
                                "video.motion",
                                "video",
                                "shot",
                                shot.id,
                                h,
                                t!("plan.motion", address = shot.address()),
                            );
                            it.estimate = best.cost;
                            items.push(it);
                        }
                        "tts" => {
                            let Some(h) = self.dialogue_input_hash(&shot)? else {
                                continue;
                            };
                            let current = self
                                .selected_generation("shot", shot.id, "dialogue")?
                                .map(|g| g.input_hash);
                            if current.as_ref() == Some(&h) {
                                fresh.push(id);
                                continue;
                            }
                            let Some(tts) =
                                tts.as_ref().filter(|_| !busy("audio.tts", "shot", shot.id))
                            else {
                                continue;
                            };
                            let chars: usize = self
                                .spoken_lines(&shot)?
                                .iter()
                                .map(|(_, t)| t.chars().count())
                                .sum();
                            let mut it = item(
                                "audio.tts",
                                "audio",
                                "shot",
                                shot.id,
                                h,
                                t!("plan.voice", address = shot.address()),
                            );
                            it.estimate = self.price(&tts.model, "char", chars as f64);
                            items.push(it);
                        }
                        "qa_gate" => {
                            let Some(prod) = p.producer(&id) else {
                                continue;
                            };
                            let (Some(slot), Some(t)) = (
                                crate::pipeline::slot_of(&prod.kind),
                                crate::pipeline::node_type(&prod.kind),
                            ) else {
                                continue;
                            };
                            let Some(g) = self.selected_generation("shot", shot.id, slot)? else {
                                continue;
                            };
                            let what = match slot {
                                "first" => t!("node.keyframe"),
                                "video" => t!("node.video"),
                                _ => t!("node.tts"),
                            };
                            match self.gate(project, &g)? {
                                Gate::Passed => fresh.push(id),
                                Gate::Review => {} // needs attention: a person decides
                                Gate::Unchecked => {
                                    if !busy("qa.check", "generation", g.id) {
                                        items.push(item(
                                            "qa.check",
                                            "text",
                                            "generation",
                                            g.id,
                                            g.input_hash.clone(),
                                            t!("plan.qa", address = shot.address(), what = what),
                                        ));
                                    }
                                }
                                Gate::Rework {
                                    action,
                                    attempt,
                                    manual,
                                } => {
                                    if busy(t.job, "shot", shot.id) {
                                        continue;
                                    }
                                    let lane = match t.job {
                                        "frame.image" => "image",
                                        "video.shot" | "video.motion" => "video",
                                        _ => "audio",
                                    };
                                    let mut it = item(
                                        t.job,
                                        lane,
                                        "shot",
                                        shot.id,
                                        g.input_hash.clone(),
                                        t!(
                                            "plan.rework",
                                            address = shot.address(),
                                            what = what,
                                            n = attempt
                                        ),
                                    );
                                    it.payload =
                                        crate::qa::rework_payload(&g, &action, attempt, manual);
                                    it.estimate = match lane {
                                        "image" => image_price,
                                        "video" => self
                                            .route_video(project, &shot)?
                                            .ranked
                                            .first()
                                            .map_or(0.0, |c| c.cost),
                                        _ => 0.0,
                                    };
                                    items.push(it);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if grid {
                let mut scene_ids: Vec<i64> = stale.iter().map(|s| s.0).collect();
                scene_ids.dedup();
                for scene_id in scene_ids
                    .into_iter()
                    .filter(|s| !busy("frame.grid", "scene", *s))
                {
                    let in_scene: Vec<&(i64, i64, String)> =
                        stale.iter().filter(|s| s.0 == scene_id).collect();
                    for chunk in in_scene.chunks(9) {
                        let hashes: Vec<&str> = chunk.iter().map(|s| s.2.as_str()).collect();
                        let mut it = item(
                            "frame.grid",
                            "image",
                            "scene",
                            scene_id,
                            hash(&hashes),
                            t!(
                                "plan.grid",
                                scene = self.get_scene(scene_id)?.number,
                                n = chunk.len()
                            ),
                        );
                        it.payload =
                            json!({ "shots": chunk.iter().map(|s| s.1).collect::<Vec<_>>() });
                        it.estimate = image_price;
                        items.push(it);
                    }
                }
            }
        }
        let waiting = self.list_reviews(pid)?.len();
        let label = match items.len() {
            0 if !flight.is_empty() => t!("plan.episode_generating", n = n),
            0 if waiting > 0 => t!("plan.episode_waiting", n = n, waiting = waiting),
            0 => t!("plan.episode_up_to_date", n = n),
            k => t!("plan.run_episode", n = n, k = k),
        };
        Ok(draft(label, items))
    }
}

/// Image jobs: `asset.ref_image`, `frame.image`, `frame.grid`.
pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let ic = studio.image_client("image.default")?;
    let project = studio.get_project(job.project_id)?;
    match job.kind.as_str() {
        "asset.ref_image" => {
            let a = studio.get_asset(&job.target_kind, job.target_id)?;
            let c = studio.compile_asset(&a)?;
            let (bytes, img) = generate(&ic, &c, job)?;
            let dir = format!("assets/{}s/{}", a.kind, a.id);
            save(
                studio,
                job,
                &ic,
                &project,
                &c,
                (&a.kind, a.id, "ref_sheet"),
                &dir,
                bytes,
                &img,
            )
        }
        "frame.image" => {
            let shot = studio.get_shot(job.target_id)?;
            if shot.locked {
                bail!(t!("error.shot_locked", address = shot.address()));
            }
            let c = studio.compile_frame(&shot)?;
            let (bytes, img) = if job.payload["action"] == "inpaint" {
                inpaint(studio, &ic, &c, job)?
            } else {
                generate(&ic, &c, job)?
            };
            let dir = shot_dir(studio, &shot)?;
            save(
                studio,
                job,
                &ic,
                &project,
                &c,
                ("shot", shot.id, "first"),
                &dir,
                bytes,
                &img,
            )
        }
        "frame.grid" => {
            let ids: Vec<i64> = serde_json::from_value(job.payload["shots"].clone())
                .context(t!("error.grid_no_shots"))?;
            let shots = ids
                .iter()
                .map(|id| studio.get_shot(*id))
                .collect::<Result<Vec<_>>>()?;
            let (rows, cols) = media::grid_shape(shots.len());
            let c = studio.compile_grid(&shots, rows, cols)?;
            let (bytes, img) = generate(&ic, &c, job)?;
            let tiles = media::slice_grid(&img, rows, cols, shots.len());
            let tile_hashes = shots
                .iter()
                .map(|s| studio.frame_input_hash(s))
                .collect::<Result<Vec<_>>>()?;
            let dirs = shots
                .iter()
                .map(|s| shot_dir(studio, s))
                .collect::<Result<Vec<_>>>()?;
            let reasons = shots
                .iter()
                .map(|s| reason(studio, "shot", s.id, "first"))
                .collect::<Result<Vec<_>>>()?;
            let grid_dir = dirs[0]
                .rsplit_once('/')
                .map_or(dirs[0].clone(), |d| d.0.to_string());
            let pdir = studio.project_dir(&project);
            let ref_ids: Vec<i64> = c.refs.iter().map(|r| r.generation_id).collect();
            studio.commit_job(job, vec![image_cost(&ic)], |tx| {
                let grid = NewGeneration {
                    project_id: project.id,
                    owner_kind: "scene",
                    owner_id: job.target_id,
                    media: "image",
                    slot: "grid",
                    input_hash: &c.input_hash,
                    template_key: c.template_key,
                    template_version: c.template_version,
                    prompt: &c.prompt,
                    refs: &ref_ids,
                    account_id: Some(ic.account_id),
                    model: &ic.model,
                    job_id: Some(job.id),
                    parent_id: None,
                    reason: "initial",
                };
                let grid_id = generations::insert(tx, &grid)?;
                let rel = format!("{grid_dir}/grid_{grid_id}.{}", ext(&bytes));
                write(&pdir, &rel, &bytes)?;
                generations::set_file(tx, grid_id, &rel, img.width(), img.height())?;
                for (i, shot) in shots.iter().enumerate() {
                    let tile = NewGeneration {
                        owner_kind: "shot",
                        owner_id: shot.id,
                        slot: "first",
                        input_hash: &tile_hashes[i],
                        parent_id: Some(grid_id),
                        reason: reasons[i],
                        ..grid
                    };
                    let id = generations::insert(tx, &tile)?;
                    let rel = format!("{}/first_{id}.png", dirs[i]);
                    write(&pdir, &rel, &encode_png(&tiles[i])?)?;
                    generations::set_file(tx, id, &rel, tiles[i].width(), tiles[i].height())?;
                }
                Ok(json!({ "grid": grid_id, "tiles": shots.len() }))
            })
        }
        other => bail!(t!("error.unknown_task", kind = other)),
    }
}

fn image_cost(ic: &ImageClient) -> CostLine {
    CostLine {
        account_id: ic.account_id,
        model: ic.model.clone(),
        unit: "image",
        units: 1.0,
    }
}

/// A rework (`payload.attempt`) asks for a different seed, so it is not the same picture again.
fn generate(
    ic: &ImageClient,
    c: &Compiled,
    job: &ClaimedJob,
) -> Result<(Vec<u8>, image::DynamicImage)> {
    let bytes = ic.client.generate(&ImageRequest {
        model: ic.model.clone(),
        prompt: c.prompt.clone(),
        width: c.width,
        height: c.height,
        refs: c
            .refs
            .iter()
            .take(ic.max_refs)
            .map(|r| r.path.clone())
            .collect(),
        seed: job.payload["attempt"].as_i64(),
    })?;
    let img = image::load_from_memory(&bytes).context(t!("error.bad_image"))?;
    Ok((bytes, img))
}

/// Inpainting: the model redraws from the flawed version (sent as the last reference), and only
/// the regions QA flagged are taken from its answer, so the rest stays pixel-identical whatever
/// the model does outside them.
//
// shortcut: hard-edged paste of the box; feather the seam if real models leave visible edges.
fn inpaint(
    studio: &Studio,
    ic: &ImageClient,
    c: &Compiled,
    job: &ClaimedJob,
) -> Result<(Vec<u8>, image::DynamicImage)> {
    let parent = studio.get_generation(
        job.payload["rework_of"]
            .as_i64()
            .context(t!("error.inpaint_no_parent"))?,
    )?;
    let issues: Vec<_> = studio
        .qa_issues(parent.id)?
        .into_iter()
        .filter(|i| i.region.is_some())
        .collect();
    if issues.is_empty() {
        return generate(ic, c, job);
    }
    let base_path = studio.media_path(&parent)?;
    let base = image::open(&base_path).context(t!("error.inpaint_no_base"))?;
    let mut refs: Vec<_> = c.refs.iter().map(|r| r.path.clone()).collect();
    refs.truncate(ic.max_refs.saturating_sub(1));
    refs.push(base_path);
    let fixes = issues
        .iter()
        .map(|i| {
            let [x, y, w, h] = i.region.unwrap_or_default();
            format!(
                "region at {:.0}% from the left, {:.0}% from the top, {:.0}% wide, {:.0}% high: {}",
                x * 100.,
                y * 100.,
                w * 100.,
                h * 100.,
                i.note
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let prompt = format!(
        "{}\n\nUse image {} as the base; keep the composition, characters and lighting unchanged, and fix only these areas: {fixes}",
        c.prompt,
        refs.len()
    );
    let bytes = ic.client.generate(&ImageRequest {
        model: ic.model.clone(),
        prompt,
        width: c.width,
        height: c.height,
        refs,
        seed: job.payload["attempt"].as_i64(),
    })?;
    let redrawn = image::load_from_memory(&bytes)
        .context(t!("error.bad_image"))?
        .resize_exact(
            base.width(),
            base.height(),
            image::imageops::FilterType::Lanczos3,
        );
    let out = patch_regions(&base, &redrawn, issues.iter().filter_map(|i| i.region));
    Ok((encode_png(&out)?, out))
}

/// `base` with each normalized `[x, y, w, h]` box copied from `redrawn` (same size).
fn patch_regions(
    base: &image::DynamicImage,
    redrawn: &image::DynamicImage,
    regions: impl Iterator<Item = [f32; 4]>,
) -> image::DynamicImage {
    let (w, h) = (base.width(), base.height());
    let mut out = base.to_rgba8();
    let src = redrawn.to_rgba8();
    let edge = |v: f32, n: u32| ((v.clamp(0., 1.) * n as f32).round() as u32).min(n);
    for [x, y, rw, rh] in regions {
        for py in edge(y, h)..edge(y + rh, h) {
            for px in edge(x, w)..edge(x + rw, w) {
                out.put_pixel(px, py, *src.get_pixel(px, py));
            }
        }
    }
    image::DynamicImage::ImageRgba8(out)
}

/// `shots/ep01/s03/02`
pub(crate) fn shot_dir(studio: &Studio, shot: &crate::shots::Shot) -> Result<String> {
    let ep = studio.get_episode(shot.episode_id)?;
    Ok(format!(
        "shots/ep{:02}/s{:02}/{:02}",
        ep.number, shot.scene_number, shot.number
    ))
}

pub(crate) fn reason(
    studio: &Studio,
    owner_kind: &str,
    owner_id: i64,
    slot: &str,
) -> Result<&'static str> {
    Ok(
        if studio
            .list_generations(owner_kind, owner_id, slot)?
            .is_empty()
        {
            "initial"
        } else {
            "stale"
        },
    )
}

fn ext(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Jpeg) => "jpg",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => "png",
    }
}

fn write(project_dir: &std::path::Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let path = project_dir.join(rel);
    std::fs::create_dir_all(path.parent().context("bad path")?)?;
    std::fs::write(&path, bytes).with_context(|| t!("error.write_failed", path = path.display()))
}

#[allow(clippy::too_many_arguments)]
fn save(
    studio: &Studio,
    job: &ClaimedJob,
    ic: &ImageClient,
    project: &Project,
    c: &Compiled,
    (owner_kind, owner_id, slot): (&str, i64, &str),
    dir: &str,
    bytes: Vec<u8>,
    img: &image::DynamicImage,
) -> Result<()> {
    let lineage = crate::qa::lineage(&job.payload);
    let why = match lineage {
        Some((_, why, _)) => why,
        None => reason(studio, owner_kind, owner_id, slot)?,
    };
    let pdir = studio.project_dir(project);
    let ref_ids: Vec<i64> = c.refs.iter().map(|r| r.generation_id).collect();
    studio.commit_job(job, vec![image_cost(ic)], |tx| {
        let id = generations::insert(
            tx,
            &NewGeneration {
                project_id: project.id,
                owner_kind,
                owner_id,
                media: "image",
                slot,
                input_hash: &c.input_hash,
                template_key: c.template_key,
                template_version: c.template_version,
                prompt: &c.prompt,
                refs: &ref_ids,
                account_id: Some(ic.account_id),
                model: &ic.model,
                job_id: Some(job.id),
                parent_id: lineage.map(|l| l.0),
                reason: why,
            },
        )?;
        if let Some((_, _, attempt)) = lineage {
            generations::set_attempt(tx, id, attempt)?;
        }
        let rel = format!("{dir}/{slot}_{id}.{}", ext(&bytes));
        write(&pdir, &rel, &bytes)?;
        generations::set_file(tx, id, &rel, img.width(), img.height())?;
        Ok(json!({ "generation_id": id }))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::Studio;
    use crate::engine::Scope;
    use crate::revisions::Actor;
    use crate::testutil::{demo, temp_root};

    fn run(s: &Studio, pid: i64, scope: Scope) -> String {
        let plan = s.plan(pid, scope, "gui").unwrap();
        if !plan.items.is_empty() {
            s.commit_plan(plan.id, "gui").unwrap();
            s.run_until_idle().unwrap();
        }
        plan.label
    }

    fn storyboard(episode: i64) -> Scope {
        Scope {
            stage: Some("storyboard".into()),
            episode_ids: vec![episode],
            ..Default::default()
        }
    }

    fn scripted(tag: &str) -> (Studio, i64, i64) {
        let s = Studio::open_ephemeral(&temp_root(tag)).unwrap();
        let p = demo(&s, "mock-text");
        for stage in ["creative", "design", "episodes", "scenes"] {
            run(&s, p.id, Scope::default());
            s.confirm_step(p.id, stage).unwrap();
        }
        let ep = s.list_episodes(p.id).unwrap()[0].id;
        (s, p.id, ep)
    }

    #[test]
    fn one_click_episode_to_keyframes_and_minimal_staleness() {
        let (s, pid, ep) = scripted("prod");
        // One click: art design → reference images + shot list → keyframes, all in one run.
        assert_eq!(
            run(&s, pid, storyboard(ep)),
            "Design characters and locations"
        );
        let runs: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM runs WHERE scope_json LIKE '%storyboard%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(runs, 1);
        let assets = s.list_assets(pid).unwrap();
        assert_eq!(
            assets.iter().map(|a| a.kind.as_str()).collect::<Vec<_>>(),
            ["character", "character", "location", "prop"]
        );
        for a in &assets {
            let g = s
                .selected_generation(&a.kind, a.id, "ref_sheet")
                .unwrap()
                .unwrap();
            assert!(s.media_path(&g).unwrap().is_file());
        }
        let scene = s.list_scenes(ep).unwrap()[0].clone();
        assert_eq!(scene.location_id, Some(assets[2].id));
        let shots = s.list_shots(ep).unwrap();
        assert_eq!(shots.len(), 4);
        assert_eq!(shots[2].spec.blocking.len(), 1, "unknown 路人甲 dropped");
        for shot in &shots {
            let g = s
                .selected_generation("shot", shot.id, "first")
                .unwrap()
                .unwrap();
            assert!(s.media_path(&g).unwrap().is_file());
            assert_eq!(g.template_key.as_deref(), Some("frame.first"));
        }
        let c = s.compile_frame(&shots[0]).unwrap();
        assert!(
            c.prompt.contains("林夏") && c.prompt.contains("咖啡馆"),
            "{}",
            c.prompt
        );
        assert_eq!(c.refs.len(), 2, "lead + location");
        assert_eq!(
            s.plan(pid, storyboard(ep), "gui").unwrap().label,
            "Episode 1 is up to date"
        );

        // Duration and camera motion do not touch the keyframe…
        let shot = shots[1].id;
        let impact = s
            .patch_shot(
                shot,
                &json!({"duration_ms": 6000, "movement": "推"}),
                Actor::User,
            )
            .unwrap();
        assert!(impact.stale.is_empty());
        assert_eq!(s.get_shot(shot).unwrap().spec.duration_ms, 6000);
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());
        // …the angle makes exactly this shot's first frame stale.
        let impact = s
            .patch_shot(shot, &json!({"angle_v": "仰拍"}), Actor::User)
            .unwrap();
        assert_eq!(impact.stale, ["first"]);
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        assert_eq!(plan.items.len(), 1);
        assert_eq!(
            (plan.items[0].kind.as_str(), plan.items[0].target_id),
            ("frame.image", shot)
        );
        run(&s, pid, storyboard(ep));
        assert_eq!(s.list_generations("shot", shot, "first").unwrap().len(), 2);
        // Undo the angle: the first version matches again, so selecting it makes the shot fresh.
        s.undo("shot", shot, 2, Actor::User).unwrap();
        let old = s.list_generations("shot", shot, "first").unwrap()[1].id;
        s.select_version(old).unwrap();
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());

        // Locked shots are left alone.
        s.lock_shot(shot, true).unwrap();
        assert!(
            s.patch_shot(shot, &json!({"size": "cu"}), Actor::User)
                .is_err()
        );
    }

    fn video_account(s: &Studio, models: &[&str]) {
        s.add_account(crate::model::NewAccount {
            name: "视频".into(),
            protocol: "mock".into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        })
        .unwrap();
    }

    fn video_route(s: &Studio, shot: i64) -> crate::video::RouteLog {
        let json: String = s
            .conn()
            .query_row(
                "SELECT route_json FROM jobs WHERE kind = 'video.shot' AND target_id = ?1 ORDER BY id DESC LIMIT 1",
                [shot],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn rate_limited_model_is_rerouted_and_explained() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("video");
        video_account(&s, &["mock-video-ratelimit", "mock-video"]);
        run(&s, pid, storyboard(ep));
        for shot in s.list_shots(ep).unwrap() {
            let g = s
                .selected_generation("shot", shot.id, "video")
                .unwrap()
                .unwrap();
            assert_eq!(g.model.as_deref(), Some("mock-video"));
            assert!(s.media_path(&g).unwrap().is_file());
            let ms = crate::media::duration_ms(&s.media_path(&g).unwrap()).unwrap();
            assert!(ms.abs_diff(shot.spec.duration_ms) < 100, "trimmed: {ms}");
            let log = video_route(&s, shot.id);
            let tried: Vec<(&str, &str)> = log
                .attempts
                .iter()
                .map(|a| (a.model.as_str(), a.outcome.as_str()))
                .collect();
            assert_eq!(
                tried,
                [
                    ("mock-video-ratelimit", "rate_limited"),
                    ("mock-video", "ok")
                ]
            );
            assert_eq!(log.candidates.len(), 2);
            assert_eq!(
                log.chosen.unwrap().duration_s,
                5,
                "4 s / 3 s round up to 5 s"
            );
        }
        let billed: f64 = s
            .conn()
            .query_row(
                "SELECT sum(units) FROM costs WHERE unit = 'second'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(billed, 20.0);
        // Run details explain the routing of the latest run in words.
        let details = s.run_details(pid).unwrap();
        let video = details
            .iter()
            .find(|d| d.model.as_deref() == Some("mock-video"))
            .unwrap();
        assert_eq!(video.status, "succeeded");
        assert!(
            video.why.contains("of 2 candidates")
                && video
                    .why
                    .ends_with("mock-video-ratelimit rate-limited → mock-video succeeded"),
            "{}",
            video.why
        );
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());
        // Tail link: shot 1's last frame becomes shot 2's first frame; only shot 2's video redoes.
        let shots = s.list_shots(ep).unwrap();
        let linked = s.link_tail_frame(shots[0].id).unwrap();
        assert_eq!(
            (linked.owner_id, linked.model.as_deref()),
            (shots[1].id, Some("tail_link"))
        );
        assert!(s.media_path(&linked).unwrap().is_file());
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let todo: Vec<(&str, i64)> = plan
            .items
            .iter()
            .map(|i| (i.kind.as_str(), i.target_id))
            .collect();
        // The linked frame passes its QA gate first; the same run then redoes the video.
        assert_eq!(todo, [("qa.check", linked.id)]);
        run(&s, pid, storyboard(ep));
        let video = s
            .selected_generation("shot", shots[1].id, "video")
            .unwrap()
            .unwrap();
        assert_eq!(video.reason, "stale");
        assert!(
            s.link_tail_frame(shots[3].id).is_err(),
            "last shot has no next"
        );
        // Duration only touches the video.
        let shot = s.list_shots(ep).unwrap()[0].id;
        let impact = s
            .patch_shot(shot, &json!({"duration_ms": 6000}), Actor::User)
            .unwrap();
        assert_eq!(impact.stale, ["video"]);
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].kind, "video.shot");
    }

    #[test]
    fn one_click_final_cut_with_voice_subtitles_and_bgm() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("final");
        video_account(&s, &["mock-video", "mock-tts"]);
        let bgm = s.root().join("library/bgm/theme.wav");
        std::fs::create_dir_all(bgm.parent().unwrap()).unwrap();
        crate::media::tone(&bgm, 5000, 330).unwrap();
        let final_cut = Scope {
            stage: Some("final".into()),
            episode_ids: vec![ep],
            ..Default::default()
        };
        // One click: art → refs + shots → frames → videos + voices → render.
        run(&s, pid, final_cut.clone());
        let shots = s.list_shots(ep).unwrap();
        let voiced: Vec<bool> = shots
            .iter()
            .map(|sh| {
                s.selected_generation("shot", sh.id, "dialogue")
                    .unwrap()
                    .is_some()
            })
            .collect();
        assert_eq!(voiced, [false, false, true, true]);
        let merged = s
            .selected_generation("episode", ep, "merged")
            .unwrap()
            .expect("merged episode");
        let file = s.media_path(&merged).unwrap();
        let total: u32 = shots.iter().map(|sh| sh.spec.duration_ms).sum();
        let ms = crate::media::duration_ms(&file).unwrap();
        assert!(ms.abs_diff(total) < 100, "{ms} vs {total}");
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&file)
            .output()
            .unwrap();
        let streams: Vec<(String, f64)> = String::from_utf8_lossy(&probe.stdout)
            .lines()
            .map(|l| {
                let (k, d) = l.split_once(',').unwrap();
                (k.to_string(), d.parse().unwrap_or(0.0))
            })
            .collect();
        let kinds: Vec<&str> = streams.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["video", "audio", "subtitle"]);
        // BGM keeps playing after the last line instead of stopping with it.
        assert!(
            (streams[1].1 * 1000.0 - total as f64).abs() < 100.0,
            "{streams:?}"
        );
        let srt = std::fs::read_to_string(file.parent().unwrap().join("subtitles.srt")).unwrap();
        assert!(
            srt.contains("你怎么在这？") && srt.contains("00:00:07,000 -->"),
            "{srt}"
        );
        assert_eq!(
            s.plan(pid, final_cut.clone(), "gui").unwrap().label,
            "Episode 1 final cut is up to date"
        );
        // A missing BGM is reported, not silently dropped.
        let other = bgm.with_file_name("other.wav");
        s.set_policy(pid, &json!({"bgm": other.to_string_lossy()}))
            .unwrap();
        assert!(
            s.plan(pid, final_cut.clone(), "gui")
                .unwrap()
                .label
                .contains("BGM file not found")
        );
        // Another BGM re-renders the episode; the shot clips come from the cache.
        crate::media::tone(&other, 5000, 440).unwrap();
        let plan = s.plan(pid, final_cut, "gui").unwrap();
        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].kind, "edit.render");
    }

    #[test]
    fn editing_a_pipeline_template_stales_only_the_shots_it_covers() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("pipeline");
        video_account(&s, &["mock-video"]);
        run(&s, pid, storyboard(ep));
        let shots = s.list_shots(ep).unwrap();
        let classes: Vec<String> = shots
            .iter()
            .map(|sh| crate::compiler::vocab::key_of(&sh.spec.class))
            .collect();
        assert_eq!(classes, ["dialogue", "camera", "dialogue", "dialogue"]);
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());

        // A template for camera moves that pins the video model: only S01-02's video redoes.
        let mut camera = s.pipelines().unwrap()[0].clone();
        camera.key = "camera".into();
        camera.applies_to.class = vec!["camera".into()];
        camera.nodes.get_mut("video").unwrap().params = json!({ "model": "mock-video" });
        assert_eq!(s.save_pipeline(camera.clone()).unwrap(), 1);
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let todo: Vec<(&str, i64)> = plan
            .items
            .iter()
            .map(|i| (i.kind.as_str(), i.target_id))
            .collect();
        assert_eq!(todo, [("video.shot", shots[1].id)]);
        run(&s, pid, storyboard(ep));
        let route = video_route(&s, shots[1].id);
        assert_eq!(route.need.pin.as_deref(), Some("mock-video"));

        // Pinning a template to a shot uses it whatever the class; unknown templates are refused.
        assert!(s.set_pipeline_pin(shots[3].id, Some("nope")).is_err());
        s.set_pipeline_pin(shots[3].id, Some("camera")).unwrap();
        assert_eq!(
            s.pipeline_for(&s.get_shot(shots[3].id).unwrap())
                .unwrap()
                .key,
            "camera"
        );
        s.set_pipeline_pin(shots[3].id, None).unwrap();
        assert_ne!(
            s.pipeline_for(&s.get_shot(shots[3].id).unwrap())
                .unwrap()
                .key,
            "camera"
        );
        // A skipped node is not planned, even when stale.
        s.set_skip(shots[3].id, "video", true).unwrap();
        s.set_skip(shots[3].id, "video", true).unwrap();
        assert_eq!(s.get_shot(shots[3].id).unwrap().skip, ["video"]);
        s.patch_shot(shots[3].id, &json!({"duration_ms": 5000}), Actor::User)
            .unwrap();
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());
        // The cut then holds that shot's first frame for its (new) length.
        let final_cut = Scope {
            stage: Some("final".into()),
            episode_ids: vec![ep],
            ..Default::default()
        };
        assert_eq!(run(&s, pid, final_cut), "Render episode 1 final cut");
        let merged = s
            .selected_generation("episode", ep, "merged")
            .unwrap()
            .unwrap();
        let ms = crate::media::duration_ms(&s.media_path(&merged).unwrap()).unwrap();
        assert!(ms.abs_diff(4000 + 3000 + 3000 + 5000) < 100, "{ms}");

        // A broken graph is refused.
        camera.nodes.get_mut("video").unwrap().inputs.clear();
        assert!(s.save_pipeline(camera).is_err());
    }

    #[test]
    fn failed_qa_reworks_by_rule_then_waits_for_a_person() {
        let (s, pid, ep) = scripted("qa");
        video_account(&s, &["mock-video"]);
        // The QA model flags a high-severity anatomy problem in every picture.
        s.conn()
            .execute(
                "INSERT INTO role_models (key, account_id, model) VALUES ('agent.qa', 1, 'mock-qa-flaws')",
                [],
            )
            .unwrap();
        run(&s, pid, storyboard(ep));
        let shots = s.list_shots(ep).unwrap();
        for shot in &shots {
            let versions = s.list_generations("shot", shot.id, "first").unwrap();
            let reasons: Vec<&str> = versions.iter().map(|g| g.reason.as_str()).collect();
            // anatomy/high allows 2 automatic reworks, newest first.
            assert_eq!(
                reasons,
                ["qa_rework", "qa_rework", "initial"],
                "{}",
                shot.address()
            );
            // The first rework is inpainting: only the flagged box (x 10–40 %, y 50 %–) changes.
            let px = |g: &crate::generations::Generation, fx: f32, fy: f32| {
                let img = image::open(s.media_path(g).unwrap()).unwrap().to_rgba8();
                let (w, h) = img.dimensions();
                *img.get_pixel((w as f32 * fx) as u32, (h as f32 * fy) as u32)
            };
            let (inpainted, initial) = (&versions[1], &versions[2]);
            assert_eq!(px(inpainted, 0.05, 0.1), px(initial, 0.05, 0.1));
            assert_eq!(px(inpainted, 0.7, 0.9), px(initial, 0.7, 0.9));
            assert_ne!(px(inpainted, 0.25, 0.75), px(initial, 0.25, 0.75));
            assert!(
                s.selected_generation("shot", shot.id, "video")
                    .unwrap()
                    .is_none(),
                "gate holds"
            );
        }
        let reviews = s.list_reviews(pid).unwrap();
        assert_eq!(reviews.len(), 4);
        assert!(
            reviews[0].note.contains("after 2 automatic reworks"),
            "{}",
            reviews[0].note
        );
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        assert!(plan.items.is_empty());
        assert_eq!(plan.label, "Episode 1: 4 need attention");

        // Use this: that shot's video goes ahead.
        s.resolve_review(reviews[0].id, true, &[], None).unwrap();
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let todo: Vec<(&str, i64)> = plan
            .items
            .iter()
            .map(|i| (i.kind.as_str(), i.target_id))
            .collect();
        assert_eq!(todo, [("video.shot", shots[0].id)]);
        // Reject needs a reason, then regenerates as a manual version.
        assert!(s.resolve_review(reviews[1].id, false, &[], None).is_err());
        s.resolve_review(reviews[1].id, false, &["anatomy".into()], Some("手不对"))
            .unwrap();
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let rework = plan
            .items
            .iter()
            .find(|i| i.target_id == shots[1].id)
            .unwrap();
        assert_eq!(
            (rework.kind.as_str(), rework.payload["manual"].as_bool()),
            ("frame.image", Some(true))
        );
        // Inpaint from the panel: only the flagged box is redone.
        s.resolve_review(reviews[2].id, false, &["inpaint".into()], None)
            .unwrap();
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let inpaint = plan
            .items
            .iter()
            .find(|i| i.target_id == shots[2].id)
            .unwrap();
        assert_eq!(inpaint.payload["action"], "inpaint");
        // The numbers behind Stats: every frame reworked twice, nothing usable, two rejections.
        let m = s.metrics(pid).unwrap();
        assert_eq!(
            (m.shots, m.usable, m.reworks, m.interventions),
            (4, 0, 8, 2)
        );
        assert!((m.rework_rate - 8.0 / m.generations as f64).abs() < 1e-9);
    }

    #[test]
    fn changing_a_voice_restales_only_that_speakers_lines() {
        let (s, pid, ep) = scripted("voice");
        run(&s, pid, storyboard(ep));
        let shots = s.list_shots(ep).unwrap();
        let hashes = |s: &Studio| -> Vec<Option<String>> {
            shots
                .iter()
                .map(|sh| s.dialogue_input_hash(&s.get_shot(sh.id).unwrap()).unwrap())
                .collect()
        };
        let before = hashes(&s);
        let gu = s
            .list_assets(pid)
            .unwrap()
            .into_iter()
            .find(|a| a.name == "顾言")
            .unwrap();
        s.set_voice(gu.id, " onyx ").unwrap();
        assert_eq!(s.voice(gu.id).unwrap().as_deref(), Some("onyx"));
        let after = hashes(&s);
        // S02-01 is Gu Yan's line, S02-02 is Lin Xia's; silent shots stay silent.
        assert_ne!(before[2], after[2]);
        assert_eq!(before[3], after[3]);
        assert_eq!((after[0].as_ref(), after[1].as_ref()), (None, None));
        s.set_voice(gu.id, "").unwrap();
        assert_eq!(hashes(&s), before);
        assert!(s.set_voice(9999, "x").is_err());
    }

    #[test]
    fn boxed_region_is_redrawn_even_with_qa_off() {
        let (s, pid, ep) = scripted("boxed");
        s.set_policy(pid, &json!({"qa": "off"})).unwrap();
        run(&s, pid, storyboard(ep));
        let shot = s.list_shots(ep).unwrap()[0].id;
        let before = s
            .selected_generation("shot", shot, "first")
            .unwrap()
            .unwrap();
        assert!(
            s.request_inpaint(before.id, [0.5, 0.5, 0.9, 0.9], "")
                .is_err()
        );
        s.request_inpaint(before.id, [0.5, 0.5, 0.4, 0.4], "手不对")
            .unwrap();
        let plan = s.plan(pid, storyboard(ep), "gui").unwrap();
        let it = plan.items.iter().find(|i| i.target_id == shot).unwrap();
        assert_eq!(
            (it.kind.as_str(), it.payload["action"].as_str()),
            ("frame.image", Some("inpaint"))
        );
        run(&s, pid, storyboard(ep));
        let after = s
            .selected_generation("shot", shot, "first")
            .unwrap()
            .unwrap();
        assert_ne!(after.id, before.id);
        let px = |g: &crate::generations::Generation, fx: f32, fy: f32| {
            let img = image::open(s.media_path(g).unwrap()).unwrap().to_rgba8();
            let (w, h) = img.dimensions();
            *img.get_pixel((w as f32 * fx) as u32, (h as f32 * fy) as u32)
        };
        assert_eq!(px(&after, 0.1, 0.1), px(&before, 0.1, 0.1));
        assert_ne!(px(&after, 0.7, 0.7), px(&before, 0.7, 0.7));
        // QA is off, so the redrawn version goes straight on.
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());
    }

    #[test]
    fn showrunner_walks_the_5_4_example() {
        use crate::agents::showrunner::ChatItem;
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("showrunner");
        video_account(&s, &["mock-video", "mock-tts"]);
        run(&s, pid, storyboard(ep));
        let shot = s.find_shot(ep, "S02-01").unwrap();
        let last_text = |s: &Studio| match s.conversation(pid).unwrap().last().unwrap() {
            ChatItem::Assistant(t) => t.clone(),
            other => panic!("{other:?}"),
        };

        // 1. Address → get_shot → patch_shot; the conflict comes back with options.
        s.showrunner_send(pid, Some(ep), "把第 2 场第 1 镜改成仰拍，时长缩到 1 秒")
            .unwrap();
        let patched = s.get_shot(shot.id).unwrap();
        assert_eq!(
            (
                crate::compiler::vocab::key_of(&patched.spec.angle_v),
                patched.spec.duration_ms
            ),
            ("low".into(), 1000)
        );
        let reply = last_text(&s);
        assert!(
            reply.contains("The dialogue audio is")
                && reply.contains("可撤销到 v")
                && reply.contains("1.15 倍"),
            "{reply}"
        );

        // 2. The person picks an option: plan, then an approval card instead of running.
        let runs = |s: &Studio| -> i64 {
            s.conn()
                .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
                .unwrap()
        };
        let before = runs(&s);
        s.showrunner_send(pid, Some(ep), "语速提到 1.15 倍")
            .unwrap();
        let Some(ChatItem::Approval {
            pending_id,
            summary,
            status,
        }) = s.conversation(pid).unwrap().last().cloned()
        else {
            panic!("approval card expected");
        };
        assert_eq!(status, "pending");
        assert!(summary.contains("Run episode 1"), "{summary}");
        assert_eq!(runs(&s), before, "nothing runs before approval");
        assert!(
            s.showrunner_send(pid, Some(ep), "再说一句").is_err(),
            "card first"
        );
        s.resolve_action(pending_id, true).unwrap();
        assert_eq!(runs(&s), before + 1);
        assert!(last_text(&s).contains("已开始运行"));
        s.run_until_idle().unwrap();
        assert_eq!(
            s.list_generations("shot", shot.id, "first").unwrap().len(),
            2
        );

        // 3. Ids from elsewhere are refused by the tool layer.
        s.showrunner_send(pid, Some(ep), "列出 episode 999 的镜头")
            .unwrap();
        assert!(last_text(&s).contains("not in the current project"));

        // 4. Deleting waits for a person; denied, nothing happens. MCP cannot delete at all.
        s.showrunner_send(pid, Some(ep), "删除第 1 场第 1 镜")
            .unwrap();
        let Some(ChatItem::Approval { pending_id, .. }) =
            s.conversation(pid).unwrap().last().cloned()
        else {
            panic!("approval card expected");
        };
        s.resolve_action(pending_id, false).unwrap();
        assert!(s.find_shot(ep, "S01-01").is_ok());
        assert!(last_text(&s).contains("denied"));
        let mcp = crate::tools::Caller {
            origin: crate::tools::Origin::Mcp,
            project_id: Some(pid),
        };
        let err = crate::tools::call(
            &s,
            &mcp,
            "delete_shot",
            json!({ "episode_id": ep, "address": "S01-01" }),
        )
        .unwrap_err();
        assert!(err.to_string().contains("confirmed in the app"));

        // 5. Undo restores the shot as it was before the patch.
        s.showrunner_send(pid, Some(ep), "撤销").unwrap();
        let back = s.get_shot(shot.id).unwrap();
        assert_eq!(
            (back.spec.angle_v, back.spec.duration_ms),
            (shot.spec.angle_v, shot.spec.duration_ms)
        );
    }

    #[test]
    fn exported_project_imports_complete_and_fresh_elsewhere() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("export");
        video_account(&s, &["mock-video", "mock-tts"]);
        let final_cut = |ep: i64| Scope {
            stage: Some("final".into()),
            episode_ids: vec![ep],
            ..Default::default()
        };
        run(&s, pid, final_cut(ep));
        s.add_account(crate::model::NewAccount {
            name: "带密钥".into(),
            protocol: "mock".into(),
            api_key: Some("sk-should-not-leak".into()),
            models: vec!["mock-text".into()],
            ..Default::default()
        })
        .unwrap();
        let zip = s.root().join("out.zip");
        s.export_project(pid, &zip).unwrap();
        let raw = std::fs::read(&zip).unwrap();
        assert!(
            !raw.windows(18).any(|w| w == b"sk-should-not-leak"),
            "no secrets in exports"
        );

        // "Another machine": a fresh data dir, an unrelated project first so ids differ.
        let other = Studio::open_ephemeral(&temp_root("import")).unwrap();
        demo(&other, "mock-text");
        other
            .add_account(crate::model::NewAccount {
                name: "视频".into(),
                protocol: "mock".into(),
                models: vec!["mock-video".into(), "mock-tts".into()],
                ..Default::default()
            })
            .unwrap();
        let p = other.import_project(&zip).unwrap();
        assert_ne!(p.id, pid);
        let ep2 = other.list_episodes(p.id).unwrap()[0].id;
        let shots = other.list_shots(ep2).unwrap();
        assert_eq!(shots.len(), s.list_shots(ep).unwrap().len());
        // Every version's file came along.
        let gens: Vec<(i64, Option<String>)> = other
            .conn()
            .prepare("SELECT id, file FROM generations WHERE project_id = ?1")
            .unwrap()
            .query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!gens.is_empty());
        for (id, _) in gens.iter().filter(|g| g.1.is_some()) {
            let g = other.get_generation(*id).unwrap();
            assert!(other.media_path(&g).unwrap().is_file(), "{:?}", g.file);
        }
        // Character references inside shot specs point at the imported characters.
        let cast: Vec<i64> = shots
            .iter()
            .flat_map(|sh| sh.spec.blocking.iter().map(|b| b.character_id))
            .collect();
        let chars: Vec<i64> = other
            .list_assets(p.id)
            .unwrap()
            .iter()
            .filter(|a| a.kind == "character")
            .map(|a| a.id)
            .collect();
        assert!(!cast.is_empty() && cast.iter().all(|c| chars.contains(c)));
        // Nothing to redo: script, storyboard and the cut are as fresh as before.
        assert!(
            other
                .plan(p.id, Scope::default(), "gui")
                .unwrap()
                .items
                .is_empty()
        );
        let plan = other.plan(p.id, final_cut(ep2), "gui").unwrap();
        assert!(plan.items.is_empty(), "{} {:?}", plan.label, plan.items);
        assert_eq!(plan.label, "Episode 1 final cut is up to date");
    }

    #[test]
    fn performance_reference_drives_the_shot_and_speaks_its_line() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("performance");
        video_account(&s, &["mock-video", "mock-tts", "mock-remake"]);
        let final_cut = Scope {
            stage: Some("final".into()),
            episode_ids: vec![ep],
            ..Default::default()
        };
        run(&s, pid, final_cut.clone());
        let shot = s.find_shot(ep, "S02-01").unwrap();
        assert!(
            s.selected_generation("shot", shot.id, "dialogue")
                .unwrap()
                .is_some(),
            "TTS line before"
        );
        let before = s
            .selected_generation("shot", shot.id, "first")
            .unwrap()
            .unwrap()
            .id;

        // Film yourself saying the line: picture + sound.
        let acted = s.root().join("acted.mp4");
        crate::media::ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x568:r=30:d=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=500:d=4",
            "-shortest",
            "-pix_fmt",
            "yuv420p",
            acted.to_str().unwrap(),
        ])
        .unwrap();
        s.set_performance(shot.id, &acted).unwrap();
        let shot = s.get_shot(shot.id).unwrap();
        assert_eq!(shot.spec.mode, crate::compiler::spec::GenMode::motion_ref);
        assert_eq!(s.pipeline_for(&shot).unwrap().key, "performance");
        // Only this shot's video redoes, from the same first frame, with the performance-driven job.
        let plan = s.plan(pid, final_cut.clone(), "gui").unwrap();
        let todo: Vec<(&str, i64)> = plan
            .items
            .iter()
            .map(|i| (i.kind.as_str(), i.target_id))
            .collect();
        assert_eq!(todo, [("video.motion", shot.id)]);
        run(&s, pid, final_cut.clone());
        assert_eq!(
            s.selected_generation("shot", shot.id, "first")
                .unwrap()
                .unwrap()
                .id,
            before
        );
        let video = s
            .selected_generation("shot", shot.id, "video")
            .unwrap()
            .unwrap();
        assert_eq!(
            (video.template_key.as_deref(), video.model.as_deref()),
            (Some("video.motion"), Some("mock-remake"))
        );
        // The cut uses the performance's own sound for the line instead of the TTS track.
        let tl = s.episode_timeline(ep).unwrap();
        // S02-01 starts after 4 s + 3 s of the first scene.
        let at_shot: Vec<&crate::timeline::AudioClip> = tl
            .audio
            .iter()
            .filter(|a| a.role == "dialogue" && a.start_ms == 7000)
            .collect();
        assert_eq!(at_shot.len(), 1);
        assert!(at_shot[0].file.to_string_lossy().contains("performance_"));
        assert_eq!(
            s.plan(pid, final_cut.clone(), "gui").unwrap().label,
            "Episode 1 final cut is up to date"
        );
        // Back to normal: the shot is regenerated the usual way.
        s.clear_performance(shot.id).unwrap();
        let plan = s.plan(pid, final_cut, "gui").unwrap();
        assert_eq!(
            plan.items
                .iter()
                .map(|i| i.kind.as_str())
                .collect::<Vec<_>>(),
            ["video.shot"]
        );
    }

    #[test]
    fn rejected_prompt_is_safely_rewritten_and_retried_on_the_same_model() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("rewrite");
        video_account(&s, &["mock-video-reject"]);
        run(&s, pid, storyboard(ep));
        let shot = &s.list_shots(ep).unwrap()[0];
        let g = s
            .selected_generation("shot", shot.id, "video")
            .unwrap()
            .unwrap();
        assert_eq!(g.model.as_deref(), Some("mock-video-reject"));
        let log = video_route(&s, shot.id);
        let outcomes: Vec<&str> = log.attempts.iter().map(|a| a.outcome.as_str()).collect();
        assert_eq!(outcomes, ["content_rejected", "rewrite", "ok"]);
        assert!(log.attempts[1].note.contains("→ [mock]"));
    }

    #[test]
    fn failing_model_trips_breaker_then_degrades_to_still_motion() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let (s, pid, ep) = scripted("degrade");
        video_account(&s, &["mock-video-fail"]);
        run(&s, pid, storyboard(ep));
        let shots = s.list_shots(ep).unwrap();
        for shot in &shots {
            let g = s
                .selected_generation("shot", shot.id, "video")
                .unwrap()
                .unwrap();
            assert_eq!(
                (g.reason.as_str(), g.model.as_deref()),
                ("degraded", Some("still_motion"))
            );
            assert!(s.media_path(&g).unwrap().is_file());
            assert!(video_route(&s, shot.id).degraded);
        }
        // First shot: 1 try + 2 retries; that opens the breaker, so later shots skip the model.
        let first = video_route(&s, shots[0].id);
        assert_eq!(first.attempts.len(), 3);
        let last = video_route(&s, shots[3].id);
        assert!(last.attempts.is_empty());
        assert!(
            last.rejected[0].reason.contains("Circuit open"),
            "{:?}",
            last.rejected
        );
        let reviews: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM reviews WHERE status = 'pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reviews, 4);
    }

    #[test]
    fn grid_mode_slices_one_image_into_first_frames() {
        let (s, pid, ep) = scripted("grid");
        // The image profile's max_refs beats the adapter's own cap (4 for mock).
        assert_eq!(s.image_client("image.default").unwrap().max_refs, 4);
        s.conn()
            .execute(
                "INSERT INTO role_models (key, account_id, model) VALUES ('image.default', 1, 'mock-image')",
                [],
            )
            .unwrap();
        assert_eq!(s.image_client("image.default").unwrap().max_refs, 3);
        s.set_policy(pid, &json!({"keyframe": "grid"})).unwrap();
        run(&s, pid, storyboard(ep));
        let shots = s.list_shots(ep).unwrap();
        let grids: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM generations WHERE slot = 'grid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(grids, 2, "one per scene");
        for shot in &shots {
            let g = s
                .selected_generation("shot", shot.id, "first")
                .unwrap()
                .unwrap();
            assert_eq!(g.template_key.as_deref(), Some("frame.grid"));
            assert!(s.media_path(&g).unwrap().is_file());
        }
        assert!(s.plan(pid, storyboard(ep), "gui").unwrap().items.is_empty());
    }

    #[test]
    fn style_change_and_resplit() {
        let (s, pid, ep) = scripted("style");
        run(&s, pid, storyboard(ep));
        // A new style makes every reference image stale; they come first.
        s.set_style(pid, Some("anime"), None).unwrap();
        let plan = s
            .plan(
                pid,
                Scope {
                    stage: Some("assets".into()),
                    ..Default::default()
                },
                "gui",
            )
            .unwrap();
        assert_eq!(plan.label, "Generate reference images (4)");
        // Re-splitting scenes keeps the shots; the shot list goes stale instead.
        let e = s.get_episode(ep).unwrap();
        s.update_script(ep, &format!("{}\n加一句。", e.script.unwrap()), Actor::User)
            .unwrap();
        run(&s, pid, Scope::default());
        assert_eq!(s.list_shots(ep).unwrap().len(), 4);
    }
}
