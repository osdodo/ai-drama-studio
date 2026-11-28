//! Prompt compiler: ShotSpec / asset → PromptIR → versioned template → text + refs.
//! Deterministic: the same inputs give the same prompt, and the prompt plus the reference
//! versions is what an image's `input_hash` covers.

pub mod spec;
pub mod vocab;

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use crate::Studio;
use crate::agents::render;
use crate::assets::Asset;
use crate::engine::hash;
use crate::model::Project;
use crate::shots::Shot;
use spec::ShotSpec;

/// Built-in templates: (key, family, lang, version, content). Users override them through the
/// `prompt_templates` table; a newer `active` row there wins.
const BUILTIN: &[(&str, &str, &str, i64, &str)] = &[
    (
        "asset.character",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/asset.character/generic.en.v1.md"),
    ),
    (
        "asset.location",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/asset.location/generic.en.v1.md"),
    ),
    (
        "asset.prop",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/asset.prop/generic.en.v1.md"),
    ),
    (
        "frame.first",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/frame.first/generic.en.v1.md"),
    ),
    (
        "frame.grid",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/frame.grid/generic.en.v1.md"),
    ),
    (
        "video.i2v",
        "generic",
        LANG,
        1,
        include_str!("../../prompts/video.i2v/generic.en.v1.md"),
    ),
];

/// References sent with a keyframe, after priority trimming (leads > costume > location > props).
// A fixed cap keeps the input hash independent of the model; each call trims further to the
// model's `max_refs` (`ImageClient::max_refs`).
pub const MAX_FRAME_REFS: usize = 4;

/// Language of the built-in templates and vocab phrases.
const LANG: &str = "en";

const NEGATIVE: &str =
    "text, watermark, subtitles, extra fingers, deformed limbs, distorted face, extra people";

#[derive(Clone, Debug)]
pub struct RefImage {
    pub generation_id: i64,
    /// `generations.uid`, what the input hash covers.
    pub uid: String,
    pub label: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Compiled {
    pub prompt: String,
    pub refs: Vec<RefImage>,
    pub template_key: &'static str,
    pub template_version: i64,
    pub width: u32,
    pub height: u32,
    pub input_hash: String,
}

/// Output size for an aspect ratio, about 2 MP.
pub fn frame_size(aspect: &str) -> (u32, u32) {
    match aspect {
        "16:9" => (1920, 1080),
        "1:1" => (1440, 1440),
        "3:4" => (1248, 1664),
        "4:3" => (1664, 1248),
        _ => (1080, 1920),
    }
}

/// Rollout bucket of a shot: its place in the series, so it survives export / import.
fn bucket(episode: &crate::story::Episode, shot: &Shot) -> String {
    format!("E{}-{}", episode.number, shot.address())
}

/// Video request size for an aspect ratio, 720p class.
pub fn video_size(aspect: &str) -> (u32, u32) {
    match aspect {
        "16:9" => (1280, 720),
        "1:1" => (720, 720),
        "3:4" => (720, 960),
        "4:3" => (960, 720),
        _ => (720, 1280),
    }
}

fn style_text(p: &Project) -> String {
    let preset = p
        .style_key
        .as_deref()
        .and_then(|k| vocab::styles().get(k))
        .map(|s| s.prompt_en.clone());
    let s = [preset, p.style_custom.clone()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if s.is_empty() {
        "cinematic photorealistic".into()
    } else {
        s
    }
}

fn finish(
    key: &'static str,
    version: i64,
    prompt: String,
    refs: Vec<RefImage>,
    (width, height): (u32, u32),
) -> Compiled {
    let ids: Vec<&str> = refs.iter().map(|r| r.uid.as_str()).collect();
    let input_hash = hash(&[
        key,
        &version.to_string(),
        &prompt,
        &ids.join(","),
        &format!("{width}x{height}"),
    ]);
    Compiled {
        prompt,
        refs,
        template_key: key,
        template_version: version,
        width,
        height,
        input_hash,
    }
}

impl Studio {
    /// The active template: a user override if there is one, else the newest built-in for the
    /// family, falling back to `generic` and then to English.
    pub fn template(&self, key: &str, family: &str, lang: &str) -> Result<(String, i64)> {
        self.template_for(key, family, lang, None)
    }

    /// Saves a new version of a prompt template. `rollout = Some(r)` makes it a candidate used for
    /// the share r of shots; `None` makes it active right away. Returns the version.
    pub fn save_prompt_template(
        &self,
        key: &str,
        family: &str,
        lang: &str,
        content: &str,
        rollout: Option<f64>,
    ) -> Result<i64> {
        if content.trim().is_empty() {
            anyhow::bail!(t!("error.empty_template"));
        }
        // Must still render with the variables the compiler supplies: check against the built-in.
        let (current, current_version) = self.template(key, family, lang)?;
        let vars = |t: &str| -> std::collections::BTreeSet<String> {
            t.split("{{")
                .skip(1)
                .filter_map(|s| s.split_once("}}"))
                .map(|(v, _)| v.trim().to_string())
                .collect()
        };
        if let Some(extra) = vars(content).difference(&vars(&current)).next() {
            anyhow::bail!(t!("error.template_unknown_var", name = extra));
        }
        let conn = self.conn();
        let saved: i64 = conn.query_row(
            "SELECT coalesce(max(version), 0) FROM prompt_templates WHERE key = ?1 AND family = ?2 AND lang = ?3",
            params![key, family, lang],
            |r| r.get(0),
        )?;
        let version = saved.max(current_version) + 1;
        let (status, rollout) = match rollout {
            Some(r) => ("candidate", r.clamp(0.0, 1.0)),
            None => ("active", 0.0),
        };
        conn.execute(
            "INSERT INTO prompt_templates (key, family, lang, version, content, status, rollout, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![key, family, lang, version, content, status, rollout, crate::db::now()],
        )?;
        Ok(version)
    }

    /// Promotes a candidate to active; earlier saved versions retire.
    pub fn promote_template(
        &self,
        key: &str,
        family: &str,
        lang: &str,
        version: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE prompt_templates SET status = 'retired', rollout = 0 WHERE key = ?1 AND family = ?2 AND lang = ?3 AND version != ?4",
            params![key, family, lang, version],
        )?;
        let n = tx.execute(
            "UPDATE prompt_templates SET status = 'active', rollout = 0 WHERE key = ?1 AND family = ?2 AND lang = ?3 AND version = ?4",
            params![key, family, lang, version],
        )?;
        if n == 0 {
            anyhow::bail!(t!("error.no_template_version"));
        }
        tx.commit()?;
        Ok(())
    }

    /// [`template`](Self::template) with rollout: a `candidate` with `rollout` r is used for
    /// the share r of `bucket`s (e.g. shot ids), deterministically, so A/B stays stable per shot.
    pub fn template_for(
        &self,
        key: &str,
        family: &str,
        lang: &str,
        bucket: Option<&str>,
    ) -> Result<(String, i64)> {
        if let Some(b) = bucket {
            let candidate: Option<(String, i64, f64)> = self
                .conn()
                .query_row(
                    "SELECT content, version, rollout FROM prompt_templates WHERE key = ?1 AND family IN (?2, 'generic')
                     AND lang = ?3 AND status = 'candidate' ORDER BY version DESC LIMIT 1",
                    params![key, family, lang],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let forced = *self
                .rollout_override
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((content, version, rollout)) = candidate {
                let rollout = forced.unwrap_or(rollout);
                let h = hash(&[key, b]);
                let slot = u64::from_str_radix(&h[..8], 16).unwrap_or(0) as f64 / u32::MAX as f64;
                if slot < rollout {
                    return Ok((content, version));
                }
            }
        }
        for (fam, lg) in [
            (family, lang),
            ("generic", lang),
            (family, LANG),
            ("generic", LANG),
        ] {
            let user: Option<(String, i64)> = self
                .conn()
                .query_row(
                    "SELECT content, version FROM prompt_templates WHERE key = ?1 AND family = ?2 AND lang = ?3
                     AND status = 'active' ORDER BY version DESC LIMIT 1",
                    params![key, fam, lg],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some(user) = user {
                return Ok(user);
            }
            if let Some(b) = BUILTIN
                .iter()
                .filter(|b| b.0 == key && b.1 == fam && b.2 == lg)
                .max_by_key(|b| b.3)
            {
                return Ok((b.4.to_string(), b.3));
            }
        }
        anyhow::bail!(t!("error.no_template", key = key))
    }

    fn selected_ref(&self, asset: &Asset, label: String) -> Result<Option<RefImage>> {
        let Some(g) = self.selected_generation(asset.kind.as_str(), asset.id, "ref_sheet")? else {
            return Ok(None);
        };
        Ok(Some(RefImage {
            generation_id: g.id,
            uid: g.uid.clone(),
            label,
            path: self.media_path(&g)?,
        }))
    }

    pub fn compile_asset(&self, asset: &Asset) -> Result<Compiled> {
        let project = self.get_project(asset.project_id)?;
        let key: &'static str = match asset.kind.as_str() {
            "character" => "asset.character",
            "location" => "asset.location",
            _ => "asset.prop",
        };
        let (tpl, version) = self.template(key, "generic", LANG)?;
        let anchors = if asset.anchors.is_empty() {
            "none".into()
        } else {
            asset.anchors.join("; ")
        };
        let prompt = render(
            &tpl,
            &[
                ("name", &asset.name),
                ("description", &asset.description),
                ("anchors", &anchors),
                ("style", &style_text(&project)),
            ],
        )?;
        let size = match (asset.kind.as_str(), key) {
            ("prop", _) => (1440, 1440),
            _ => (1920, 1080),
        };
        Ok(finish(key, version, prompt, vec![], size))
    }

    /// Keyframe prompt for one shot. Never includes duration or camera motion.
    pub fn compile_frame(&self, shot: &Shot) -> Result<Compiled> {
        let episode = self.get_episode(shot.episode_id)?;
        let project = self.get_project(episode.project_id)?;
        let assets: HashMap<(String, i64), Asset> = self
            .list_assets(project.id)?
            .into_iter()
            .map(|a| ((a.kind.clone(), a.id), a))
            .collect();
        let scene = self.get_scene(shot.scene_id)?;
        let s = &shot.spec;

        let mut refs = vec![];
        let mut cast: Vec<&Asset> = s
            .blocking
            .iter()
            .filter_map(|b| assets.get(&("character".into(), b.character_id)))
            .collect();
        cast.sort_by_key(|a| !a.is_lead()); // stable: leads first, then blocking order
        for a in &cast {
            if let Some(r) = self.selected_ref(a, format!("character reference for {}", a.name))? {
                refs.push(r);
            }
        }
        let location = s
            .location_id
            .or(scene.location_id)
            .and_then(|id| assets.get(&("location".into(), id)));
        if let Some(l) = location
            && let Some(r) = self.selected_ref(l, format!("location reference for {}", l.name))?
        {
            refs.push(r);
        }
        refs.truncate(MAX_FRAME_REFS);

        let (key, family) = ("frame.first", "generic");
        let (tpl, version) = self.template_for(key, family, LANG, Some(&bucket(&episode, shot)))?;
        let vars = frame_vars(s, &assets, location, &scene, &refs, &style_text(&project));
        let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let prompt = render(&tpl, &vars)?;
        Ok(finish(
            key,
            version,
            prompt,
            refs,
            frame_size(&project.aspect_ratio),
        ))
    }

    /// Image-to-video prompt from the shot's selected first frame. `None` while there is no
    /// first frame. The hash covers the frame version, motion and duration, not the model,
    /// which is picked when the job runs.
    pub fn compile_video(&self, shot: &Shot) -> Result<Option<Compiled>> {
        let Some(first) = self.selected_generation("shot", shot.id, "first")? else {
            return Ok(None);
        };
        let episode = self.get_episode(shot.episode_id)?;
        let project = self.get_project(episode.project_id)?;
        let assets: HashMap<(String, i64), Asset> = self
            .list_assets(project.id)?
            .into_iter()
            .map(|a| ((a.kind.clone(), a.id), a))
            .collect();
        let scene = self.get_scene(shot.scene_id)?;
        let s = &shot.spec;
        let vars = frame_vars(s, &assets, None, &scene, &[], "");
        let get = |k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, t)| t.clone())
                .unwrap_or_default()
        };
        let camera = [
            vocab::phrase("movement", &s.movement),
            s.move_dir
                .as_ref()
                .map_or("", |d| vocab::phrase("move_dir", d)),
            vocab::phrase("move_speed", &s.move_speed),
        ]
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        let dialogue = if shot.dialogue.is_empty() {
            "none".to_string()
        } else {
            shot.dialogue
                .iter()
                .map(|l| {
                    let who = l
                        .character_id
                        .and_then(|id| assets.get(&("character".into(), id)))
                        .map_or("Narrator", |a| a.name.as_str());
                    format!("{who}: {}", l.text)
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        let (tpl, version) =
            self.template_for("video.i2v", "generic", LANG, Some(&bucket(&episode, shot)))?;
        let prompt = render(
            &tpl,
            &[
                ("subject", &get("subject")),
                ("camera", &camera),
                ("emotion", &get("emotion")),
                ("dialogue", &dialogue),
                ("seconds", &format!("{:.1}", s.duration_ms as f64 / 1000.0)),
                ("negative", NEGATIVE),
            ],
        )?;
        let refs = vec![RefImage {
            generation_id: first.id,
            uid: first.uid.clone(),
            label: "first frame".into(),
            path: self.media_path(&first)?,
        }];
        let mut c = finish(
            "video.i2v",
            version,
            prompt,
            refs,
            video_size(&project.aspect_ratio),
        );
        // The template's video params (e.g. a model) are part of what decides the clip.
        let params = self
            .pipeline_for(shot)?
            .node("video")
            .map_or(serde_json::Value::Null, |(_, n)| n.params.clone());
        c.input_hash = hash(&[&c.input_hash, &s.duration_ms.to_string()]);
        if !params.is_null() {
            c.input_hash = hash(&[&c.input_hash, &params.to_string()]);
        }
        Ok(Some(c))
    }

    /// Hash a shot's first frame would be generated with now.
    pub fn frame_input_hash(&self, shot: &Shot) -> Result<String> {
        Ok(self.compile_frame(shot)?.input_hash)
    }

    /// One prompt for a whole scene as a grid; panel `i` is `shots[i]`.
    pub fn compile_grid(&self, shots: &[Shot], rows: u32, cols: u32) -> Result<Compiled> {
        let first = shots.first().context(t!("error.grid_no_shots"))?;
        let episode = self.get_episode(first.episode_id)?;
        let project = self.get_project(episode.project_id)?;
        let assets: HashMap<(String, i64), Asset> = self
            .list_assets(project.id)?
            .into_iter()
            .map(|a| ((a.kind.clone(), a.id), a))
            .collect();
        let scene = self.get_scene(first.scene_id)?;
        // References are the union over the scene, de-duplicated, same priority rule.
        let mut refs: Vec<RefImage> = vec![];
        let mut seen = vec![];
        for shot in shots {
            let frame = self.compile_frame(shot)?;
            for r in frame.refs {
                if !seen.contains(&r.generation_id) {
                    seen.push(r.generation_id);
                    refs.push(r);
                }
            }
        }
        refs.truncate(MAX_FRAME_REFS);
        let location = first
            .spec
            .location_id
            .or(scene.location_id)
            .and_then(|id| assets.get(&("location".into(), id)));
        let panels = shots
            .iter()
            .enumerate()
            .map(|(i, shot)| {
                let v = frame_vars(&shot.spec, &assets, location, &scene, &refs, "");
                let get = |k: &str| {
                    v.iter()
                        .find(|(n, _)| *n == k)
                        .map(|(_, t)| t.clone())
                        .unwrap_or_default()
                };
                format!(
                    "{}. {}; {}; {}",
                    i + 1,
                    get("camera"),
                    get("subject"),
                    get("emotion")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (tpl, version) = self.template("frame.grid", "generic", LANG)?;
        let base = frame_vars(
            &first.spec,
            &assets,
            location,
            &scene,
            &refs,
            &style_text(&project),
        );
        let get = |k: &str| {
            base.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, t)| t.clone())
                .unwrap_or_default()
        };
        let prompt = render(
            &tpl,
            &[
                ("rows", &rows.to_string()),
                ("cols", &cols.to_string()),
                ("count", &shots.len().to_string()),
                ("scene", &get("scene")),
                ("style", &get("style")),
                ("refs", &get("refs")),
                ("panels", &panels),
                ("negative", NEGATIVE),
            ],
        )?;
        let (tw, th) = frame_size(&project.aspect_ratio);
        // Keep the whole grid within 4096 px on its long edge.
        let scale = (4096.0 / (tw * cols).max(th * rows) as f32).min(1.0);
        let size = (
            (tw as f32 * cols as f32 * scale) as u32 / 16 * 16,
            (th as f32 * rows as f32 * scale) as u32 / 16 * 16,
        );
        Ok(finish("frame.grid", version, prompt, refs, size))
    }
}

/// Template variables for one shot (PromptIR).
fn frame_vars(
    s: &ShotSpec,
    assets: &HashMap<(String, i64), Asset>,
    location: Option<&Asset>,
    scene: &crate::story::Scene,
    refs: &[RefImage],
    style: &str,
) -> Vec<(&'static str, String)> {
    let subject = if s.blocking.is_empty() {
        "no people".to_string()
    } else {
        s.blocking
            .iter()
            .filter_map(|b| {
                let a = assets.get(&("character".into(), b.character_id))?;
                let look = [a.anchors.join(", "), a.description.clone()]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ");
                let doing = [
                    b.position.as_str(),
                    b.action.as_str(),
                    b.expression.as_str(),
                ]
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
                Some(format!("{} ({look}) {doing}", a.name))
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let tod = s
        .time_of_day
        .map(|t| vocab::key_of(&t))
        .or_else(|| scene.time_of_day.clone())
        .unwrap_or_else(|| "day".into());
    let tod_phrase = vocab::vocab()["time_of_day"]
        .get(&tod)
        .map_or("", |e| e.prompt_en.as_str());
    let inside = if scene.interior.as_deref() == Some("exterior") {
        "exterior"
    } else {
        "interior"
    };
    let place = match location {
        Some(l) => format!("{}, {}", l.name, l.description),
        None => scene.location.clone().unwrap_or_default(),
    };
    let mut camera: Vec<&str> = vec![
        vocab::phrase("size", &s.size),
        vocab::phrase("angle_v", &s.angle_v),
        vocab::phrase("angle_h", &s.angle_h),
        vocab::phrase("lens", &s.lens),
    ];
    if let Some(c) = &s.composition {
        camera.push(vocab::phrase("composition", c));
    }
    if s.dutch {
        camera.push("Dutch angle, tilted frame");
    }
    let refs_text = if refs.is_empty() {
        "none".to_string()
    } else {
        refs.iter()
            .enumerate()
            .map(|(i, r)| format!("image {}: {}", i + 1, r.label))
            .collect::<Vec<_>>()
            .join("; ")
    };
    vec![
        ("subject", subject),
        ("scene", format!("{place}, {inside}, {tod_phrase}")),
        (
            "camera",
            camera
                .into_iter()
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        (
            "lighting",
            s.lighting.clone().unwrap_or_else(|| tod_phrase.to_string()),
        ),
        (
            "emotion",
            s.emotion.clone().unwrap_or_else(|| "natural".into()),
        ),
        ("style", style.to_string()),
        ("refs", refs_text),
        ("negative", NEGATIVE.to_string()),
    ]
}
