//! Generic timeline and ④ Final cut: an episode compiles to a [`Timeline`] (deterministic: shot order,
//! durations, dialogue tracks, subtitles, BGM), and one renderer turns any timeline into an mp4
//! with a soft subtitle track plus an `.srt` next to it.
//!
//! Cut points come from absolute time converted to frame numbers, never from summed clip
//! lengths, so nothing drifts. Each clip is pre-rendered once and cached by its parameters.
//
// shortcut: no editor agent (trim / transition suggestions), every cut is a hard cut; all audio
// mixes in one ffmpeg pass, fine for an episode of a few dozen shots.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::Studio;
use crate::compiler::frame_size;
use crate::engine::{ClaimedJob, JobSpec, PlanDraft, Scope, hash};
use crate::generations::{self, NewGeneration};
use crate::media::{self, ffmpeg, path, secs};
use crate::model::Project;
use crate::story::Episode;

pub const FPS: u32 = 30;
/// Dialogue longer than its shot is sped up, at most this much.
const MAX_TEMPO: f64 = 1.2;

fn one() -> f64 {
    1.0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// A stretch of picture: `[start_frame, end_frame)` of the output. An empty `file` is black.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoClip {
    pub file: PathBuf,
    pub in_ms: u32,
    /// End of the source range (exclusive); `None` = to the end. Short sources hold their last frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_ms: Option<u32>,
    pub start_frame: u32,
    pub end_frame: u32,
    #[serde(default = "one")]
    pub speed: f64,
    #[serde(default, skip_serializing_if = "is_default")]
    pub reverse: bool,
    /// mirror_h | mirror_v | negate | zoom_punch | flash | shake | freeze | grid4
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioClip {
    pub file: PathBuf,
    /// dialogue | voice | bgm
    pub role: String,
    pub start_ms: u32,
    pub gain_db: f32,
    pub tempo: f64,
    /// Repeat until the end (BGM).
    pub looped: bool,
    /// Source range; `out_ms = None` = to the end.
    #[serde(default, skip_serializing_if = "is_default")]
    pub in_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_ms: Option<u32>,
    /// Pitch shift, keeping length.
    #[serde(default, skip_serializing_if = "is_default")]
    pub semitones: f64,
    #[serde(default, skip_serializing_if = "is_default")]
    pub reverse: bool,
    /// BGM only: dips under speech.
    #[serde(default, skip_serializing_if = "is_default")]
    pub duck: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextClip {
    pub from_ms: u32,
    pub to_ms: u32,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    pub fps: u32,
    pub size: (u32, u32),
    pub duration_ms: u32,
    pub video: Vec<VideoClip>,
    pub audio: Vec<AudioClip>,
    pub text: Vec<TextClip>,
    /// Integrated loudness target (LUFS); dramas -16.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs: Option<f64>,
    /// Visible 「AI生成」 ("AI-generated") corner mark on every frame plus the metadata label (mandatory for character swaps).
    #[serde(default, skip_serializing_if = "is_default")]
    pub ai_mark: bool,
}

fn frame(ms: u32) -> u32 {
    frame_at(ms, FPS)
}

/// `episodes/ep01`
fn episode_dir(e: &Episode) -> String {
    format!("episodes/ep{:02}", e.number)
}

impl Studio {
    /// BGM file: policy `bgm` (a path), else the first file in `<data_dir>/library/bgm/`.
    fn bgm(&self, project: &Project) -> Result<Option<PathBuf>> {
        if let Some(p) = project.policy["bgm"].as_str() {
            let p = PathBuf::from(p);
            if !p.is_file() {
                bail!(t!("error.no_bgm", path = p.display()));
            }
            return Ok(Some(p));
        }
        let Ok(dir) = std::fs::read_dir(self.root().join("library/bgm")) else {
            return Ok(None);
        };
        let mut files: Vec<PathBuf> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        files.sort();
        Ok(files.into_iter().next())
    }

    /// The episode as a timeline. Fails while any shot lacks a video.
    pub fn episode_timeline(&self, episode_id: i64) -> Result<Timeline> {
        let episode = self.get_episode(episode_id)?;
        let project = self.get_project(episode.project_id)?;
        let shots = self.list_shots(episode_id)?;
        if shots.is_empty() {
            bail!(t!("error.no_shots", n = episode.number));
        }
        let (mut video, mut audio, mut text) = (vec![], vec![], vec![]);
        let mut start = 0u32;
        for shot in &shots {
            let dur = shot.spec.duration_ms;
            // A shot whose template has no (or skips its) video node holds its first frame.
            let still = self
                .pipeline_for(shot)?
                .node("video")
                .is_none_or(|(id, _)| shot.skip.contains(id));
            let slot = if still { "first" } else { "video" };
            let v = self
                .selected_generation("shot", shot.id, slot)?
                .with_context(|| {
                    if still {
                        t!("error.no_first_frame", address = shot.address())
                    } else {
                        t!("error.no_video", address = shot.address())
                    }
                })?;
            video.push(VideoClip {
                file: self.media_path(&v)?,
                start_frame: frame(start),
                end_frame: frame(start + dur),
                speed: 1.0,
                ..Default::default()
            });
            let lines = self.spoken_lines(shot)?;
            let track = match self.dialogue_input_hash(shot)? {
                Some(h) => self
                    .selected_generation("shot", shot.id, "dialogue")?
                    .filter(|g| g.input_hash == h),
                None => None,
            };
            // A performance-reference shot speaks with the performance's own sound, already in sync with the
            // mouth; it replaces any TTS track.
            let perf_voice = match shot.spec.mode {
                crate::compiler::spec::GenMode::motion_ref => self
                    .performance(shot)?
                    .and_then(|p| self.media_path(&p).ok())
                    .filter(|f| media::has_audio(f)),
                _ => None,
            };
            let track = track.filter(|_| perf_voice.is_none());
            match track {
                Some(g) => {
                    let total = g.duration_ms.unwrap_or(dur).max(1);
                    let tempo = (total as f64 / dur as f64).clamp(1.0, MAX_TEMPO);
                    audio.push(AudioClip {
                        file: self.media_path(&g)?,
                        role: "dialogue".into(),
                        start_ms: start,
                        gain_db: 0.0,
                        tempo,
                        ..Default::default()
                    });
                    let mut at = start as f64;
                    for l in g.params["lines"].as_array().into_iter().flatten() {
                        let ms = l["ms"].as_f64().unwrap_or(0.0) / tempo;
                        text.push(TextClip {
                            from_ms: at as u32,
                            to_ms: (at + ms) as u32,
                            text: l["text"].as_str().unwrap_or_default().to_string(),
                        });
                        at += ms;
                    }
                }
                // No voice track (no TTS model, or the performance speaks): subtitles share the
                // shot evenly.
                None => {
                    if let Some(file) = perf_voice {
                        audio.push(AudioClip {
                            file,
                            role: "dialogue".into(),
                            start_ms: start,
                            tempo: 1.0,
                            out_ms: Some(dur),
                            ..Default::default()
                        });
                    }
                    let n = lines.len() as u32;
                    for (i, (_, t)) in lines.iter().enumerate() {
                        let i = i as u32;
                        text.push(TextClip {
                            from_ms: start + dur * i / n,
                            to_ms: start + dur * (i + 1) / n,
                            text: t.clone(),
                        });
                    }
                }
            }
            start += dur;
        }
        if let Some(bgm) = self.bgm(&project)? {
            audio.push(AudioClip {
                file: bgm,
                role: "bgm".into(),
                start_ms: 0,
                gain_db: -16.0,
                tempo: 1.0,
                looped: true,
                duck: true,
                ..Default::default()
            });
        }
        Ok(Timeline {
            fps: FPS,
            size: frame_size(&project.aspect_ratio),
            duration_ms: start,
            video,
            audio,
            text,
            lufs: None,
            ai_mark: false,
        })
    }

    /// Hash a render of the episode would have now (fails while a shot lacks a video).
    pub fn render_input_hash(&self, episode_id: i64) -> Result<String> {
        let tl = self.episode_timeline(episode_id)?;
        self.timeline_hash(episode_id, &tl)
    }

    fn timeline_hash(&self, episode_id: i64, tl: &Timeline) -> Result<String> {
        let project = self.get_project(self.get_episode(episode_id)?.project_id)?;
        Ok(timeline_hash(&self.project_dir(&project), tl))
    }
}

/// Paths inside the project count relative to it, so moving the project keeps renders fresh.
pub(crate) fn timeline_hash(pdir: &Path, tl: &Timeline) -> String {
    {
        let mut tl = tl.clone();
        let rel = |p: &mut PathBuf| {
            if let Ok(r) = p.strip_prefix(pdir) {
                *p = r.to_path_buf();
            }
        };
        tl.video.iter_mut().for_each(|c| rel(&mut c.file));
        tl.audio.iter_mut().for_each(|c| rel(&mut c.file));
        hash(&["render", &serde_json::to_string(&tl).unwrap_or_default()])
    }
}

impl Studio {
    /// ④ Final cut for one episode: finish the storyboard and voices, then render.
    pub(crate) fn plan_final(&self, project: &Project, scope: &Scope) -> Result<PlanDraft> {
        let board = self.plan_production(
            project,
            &Scope {
                stage: Some("storyboard".into()),
                ..scope.clone()
            },
        )?;
        // The storyboard is blocked on an unconfirmed script step: show that instead.
        if board.items.is_empty() && self.confirmed_step(project.id, "design")?.is_none() {
            return Ok(board);
        }
        let episodes = self.list_episodes(project.id)?;
        let episode = match scope.episode_ids.first() {
            Some(id) => episodes
                .iter()
                .find(|e| e.id == *id)
                .context(t!("error.episode_not_in_project"))?,
            None => episodes.first().context(t!("error.no_episodes"))?,
        };
        if board.items.is_empty() && episode.status != "scenes_confirmed" {
            return Ok(board);
        }
        let n = episode.number;
        let flight = self.in_flight(project.id)?;
        // Voices are pipeline nodes, planned with the storyboard.
        let items = board.items;
        if !items.is_empty() {
            let k = items.len();
            return Ok(PlanDraft {
                label: t!("plan.run_final", n = n, k = k).into(),
                items,
            });
        }
        if !flight.is_empty() {
            return Ok(PlanDraft {
                label: t!("plan.episode_generating", n = n).into(),
                items,
            });
        }
        let h = match self.render_input_hash(episode.id) {
            Ok(h) => h,
            Err(e) => {
                return Ok(PlanDraft {
                    label: format!("{e:#}"),
                    items,
                });
            }
        };
        let current = self
            .selected_generation("episode", episode.id, "merged")?
            .map(|g| g.input_hash);
        if current.as_ref() == Some(&h) {
            return Ok(PlanDraft {
                label: t!("plan.final_up_to_date", n = n).into(),
                items,
            });
        }
        Ok(PlanDraft {
            label: t!("plan.render_final", n = n).into(),
            items: vec![JobSpec {
                kind: "edit.render".into(),
                lane: "local".into(),
                target_kind: "episode".into(),
                target_id: episode.id,
                input_hash: h,
                label: t!("plan.final", n = n).into(),
                payload: json!({}),
                estimate: 0.0,
                deps: vec![],
            }],
        })
    }
}

/// `edit.render`
pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let episode = studio.get_episode(job.target_id)?;
    let project = studio.get_project(job.project_id)?;
    let tl = studio.episode_timeline(episode.id)?;
    let input_hash = studio.timeline_hash(episode.id, &tl)?;
    let pdir = studio.project_dir(&project);
    let dir = episode_dir(&episode);
    let out = pdir.join(format!("{dir}/merged_job{}.mp4", job.id));
    render(
        &tl,
        &pdir.join(format!("{dir}/cache")),
        &out,
        &pdir.join(format!("{dir}/subtitles.srt")),
    )?;
    let duration = media::duration_ms(&out)?;
    let why = crate::production::reason(studio, "episode", episode.id, "merged")?;
    let result = studio.commit_job(job, vec![], |tx| {
        let id = generations::insert(
            tx,
            &NewGeneration {
                project_id: project.id,
                owner_kind: "episode",
                owner_id: episode.id,
                media: "video",
                slot: "merged",
                input_hash: &input_hash,
                template_key: "edit.render",
                template_version: 1,
                prompt: "",
                refs: &[],
                account_id: None,
                model: "ffmpeg",
                job_id: Some(job.id),
                parent_id: None,
                reason: why,
            },
        )?;
        let rel = format!("{dir}/merged_{id}.mp4");
        std::fs::rename(&out, pdir.join(&rel))?;
        generations::set_file(tx, id, &rel, tl.size.0, tl.size.1)?;
        generations::set_duration(tx, id, duration)?;
        Ok(json!({ "generation_id": id, "duration_ms": duration }))
    });
    std::fs::remove_file(&out).ok(); // only left when cancelled
    result
}

/// `00:01:02,345`
fn srt_time(ms: u32) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

pub fn srt(text: &[TextClip]) -> String {
    text.iter()
        .enumerate()
        .map(|(i, t)| {
            format!(
                "{}\n{} --> {}\n{}\n",
                i + 1,
                srt_time(t.from_ms),
                srt_time(t.to_ms),
                t.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `atempo` accepts 0.5–2 per stage; chain stages for anything else.
fn atempo(factor: f64) -> String {
    let mut f = factor.max(0.01);
    let mut parts = vec![];
    while f > 2.0 {
        parts.push("atempo=2".to_string());
        f /= 2.0;
    }
    while f < 0.5 {
        parts.push("atempo=0.5".to_string());
        f /= 0.5;
    }
    parts.push(format!("atempo={f:.6}"));
    parts.join(",")
}

/// Filters for one video effect, applied at the output size `w`×`h`.
fn effect_filter(name: &str, w: u32, h: u32) -> Option<String> {
    Some(match name {
        "mirror_h" => "hflip".into(),
        "mirror_v" => "vflip".into(),
        "negate" => "negate".into(),
        // Punch in by 20 % and settle back over 8 frames.
        "zoom_punch" => format!(
            "scale=w='trunc(iw*(1+0.2*max(0,1-n/8))/2)*2':h='trunc(ih*(1+0.2*max(0,1-n/8))/2)*2':eval=frame,crop={w}:{h}"
        ),
        "flash" => "eq=brightness='0.6*max(0,1-n/4)':eval=frame".into(),
        "shake" => format!(
            "crop={}:{}:'12+12*sin(n*2.1)':'12+12*cos(n*2.7)',scale={w}:{h}",
            w - 24,
            h - 24
        ),
        "freeze" => "trim=end_frame=1,setpts=PTS-STARTPTS".into(),
        "grid4" => format!(
            "scale={}:{},split=4[a][b][c][d];[b]hflip[b2];[c]vflip[c2];[d]hflip,vflip[d2];[a][b2]hstack[top];[c2][d2]hstack[bot];[top][bot]vstack",
            w / 2 / 2 * 2,
            h / 2 / 2 * 2
        ),
        _ => return None,
    })
}

/// One video clip as exactly its frame count at the output size; cached by everything that
/// decides its pixels.
fn render_clip(
    c: &VideoClip,
    w: u32,
    h: u32,
    fps: u32,
    cache: &Path,
    badge: Option<&Path>,
) -> Result<PathBuf> {
    let frames = c.end_frame - c.start_frame;
    let key = hash(&[
        &serde_json::to_string(&VideoClip {
            start_frame: 0,
            end_frame: frames,
            ..c.clone()
        })?,
        &format!("{w}x{h}@{fps}"),
        if badge.is_some() { "ai_mark" } else { "" },
    ]);
    let clip = cache.join(format!("{key}.mp4"));
    if clip.is_file() {
        return Ok(clip);
    }
    let tmp = cache.join(format!("{key}.part.mp4"));
    let (frames, fps_s) = (frames.to_string(), fps.to_string());
    let mut args: Vec<String> = vec![];
    let mut vf: Vec<String> = vec![];
    if c.file.as_os_str().is_empty() {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("color=c=black:s={w}x{h}:r={fps}"),
        ]);
    } else if image::ImageFormat::from_path(&c.file).is_ok() {
        args.extend([
            "-loop".into(),
            "1".into(),
            "-i".into(),
            path(&c.file)?.into(),
        ]);
    } else {
        args.extend([
            "-ss".into(),
            secs(c.in_ms),
            "-i".into(),
            path(&c.file)?.into(),
        ]);
        if let Some(out) = c.out_ms {
            vf.push(format!(
                "trim=duration={}",
                secs(out.saturating_sub(c.in_ms))
            ));
        }
        vf.push("setpts=PTS-STARTPTS".into());
        if c.reverse {
            vf.push("reverse".into());
        }
        if (c.speed - 1.0).abs() > 1e-6 {
            vf.push(format!("setpts=PTS/{:.6}", c.speed));
        }
    }
    vf.push(format!(
        "scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},setsar=1"
    ));
    vf.extend(c.effects.iter().filter_map(|e| effect_filter(e, w, h)));
    vf.push(format!(
        "scale={w}:{h},setsar=1,fps={fps},tpad=stop_mode=clone:stop=-1"
    ));
    match badge {
        // The mark sits in the top-right corner, 2 % in from the edges.
        Some(b) => {
            args.extend(["-i".into(), path(b)?.into()]);
            let graph = format!(
                "[0:v]{}[base];[base][1:v]overlay=W-w-W*0.02:H*0.02:format=auto",
                vf.join(",")
            );
            args.extend(["-filter_complex".into(), graph]);
        }
        None => args.extend(["-vf".into(), vf.join(",")]),
    }
    args.extend(["-frames:v".into(), frames, "-an".into()]);
    args.extend([
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-r".into(),
        fps_s,
        path(&tmp)?.into(),
    ]);
    ffmpeg(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    std::fs::rename(&tmp, &clip)?;
    Ok(clip)
}

/// Filter chain from input `i` to label `out` for one audio clip: trim, reverse, pitch, tempo,
/// position, level.
fn audio_chain(i: usize, a: &AudioClip, out: &str) -> String {
    let mut f = vec![format!(
        "[{i}:a]aresample=48000,aformat=channel_layouts=stereo"
    )];
    if a.in_ms > 0 || a.out_ms.is_some() {
        let end = a
            .out_ms
            .map(|o| format!(":end={}", secs(o)))
            .unwrap_or_default();
        f.push(format!(
            "atrim=start={}{end},asetpts=PTS-STARTPTS",
            secs(a.in_ms)
        ));
    }
    if a.reverse {
        f.push("areverse".into());
    }
    if a.semitones.abs() > 1e-6 {
        let k = 2f64.powf(a.semitones / 12.0);
        f.push(format!(
            "asetrate={:.3},aresample=48000,{}",
            48000.0 * k,
            atempo(1.0 / k)
        ));
    }
    f.push(atempo(a.tempo));
    f.push(format!(
        "adelay={}:all=1,volume={}dB[{out}]",
        a.start_ms, a.gain_db
    ));
    f.join(",")
}

/// Clips mixed per ffmpeg call; more are pre-mixed in batches.
const MIX_BATCH: usize = 24;

/// Mixes `clips` into one WAV lasting `ms`.
fn premix(clips: &[&AudioClip], out: &Path, ms: u32) -> Result<()> {
    let mut args: Vec<String> = vec![];
    let mut filter = String::new();
    for (i, a) in clips.iter().enumerate() {
        args.extend(["-i".into(), path(&a.file)?.into()]);
        filter += &audio_chain(i, a, &format!("c{i}"));
        filter += ";";
    }
    filter += &format!(
        "{}amix=inputs={}:normalize=0:duration=longest,apad[out]",
        (0..clips.len())
            .map(|i| format!("[c{i}]"))
            .collect::<String>(),
        clips.len()
    );
    args.extend([
        "-filter_complex".into(),
        filter,
        "-map".into(),
        "[out]".into(),
        "-t".into(),
        secs(ms),
    ]);
    args.extend(["-c:a".into(), "pcm_s16le".into(), path(out)?.into()]);
    ffmpeg(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Renders `tl` to `out` (mp4, soft subtitles) and writes `srt_out`. Clips are cached in `cache`.
pub fn render(tl: &Timeline, cache: &Path, out: &Path, srt_out: &Path) -> Result<()> {
    std::fs::create_dir_all(cache)?;
    let (w, h) = tl.size;
    // 1. Every clip as an exact number of frames; gaps are black.
    let mut list = String::new();
    let mut at = 0;
    let total = frame_at(tl.duration_ms, tl.fps);
    let mut pieces = vec![];
    for c in &tl.video {
        if c.start_frame > at {
            pieces.push(VideoClip {
                start_frame: at,
                end_frame: c.start_frame,
                speed: 1.0,
                ..Default::default()
            });
        }
        let start = c.start_frame.max(at);
        if c.end_frame > start {
            pieces.push(VideoClip {
                start_frame: start,
                ..c.clone()
            });
            at = c.end_frame;
        }
    }
    if total > at {
        pieces.push(VideoClip {
            start_frame: at,
            end_frame: total,
            speed: 1.0,
            ..Default::default()
        });
    }
    let badge = if tl.ai_mark {
        let b = cache.join(format!("ai_mark_{h}.png"));
        if !b.is_file() {
            crate::media::ai_badge(&b, (h / 360).max(1))?;
        }
        Some(b)
    } else {
        None
    };
    for c in &pieces {
        let clip = render_clip(c, w, h, tl.fps, cache, badge.as_deref())?;
        list += &format!("file '{}'\n", path(&clip)?.replace('\'', r"'\''"));
    }
    let list_file = out.with_extension("txt");
    std::fs::write(&list_file, list)?;
    let picture = out.with_extension("video.mp4");
    let joined = ffmpeg(&[
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        path(&list_file)?,
        "-c",
        "copy",
        path(&picture)?,
    ]);
    std::fs::remove_file(&list_file).ok();
    joined?;

    // 2. Audio: speech / voice clips (pre-mixed in batches when there are many), music (ducked
    // under speech when asked), loudness normalised.
    std::fs::write(srt_out, srt(&tl.text))?;
    let (bgm, mut speech): (Vec<&AudioClip>, Vec<&AudioClip>) =
        tl.audio.iter().partition(|a| a.role == "bgm");
    let mut batches = vec![];
    if speech.len() > MIX_BATCH {
        for (n, chunk) in speech.chunks(MIX_BATCH).enumerate() {
            let file = out.with_extension(format!("mix{n}.wav"));
            premix(chunk, &file, tl.duration_ms)?;
            batches.push(AudioClip {
                file,
                role: "voice".into(),
                tempo: 1.0,
                ..Default::default()
            });
        }
        speech = batches.iter().collect();
    }
    let mut args: Vec<String> = vec!["-i".into(), path(&picture)?.into()];
    let mut filter = String::new();
    let mut inputs = 1;
    let mut add =
        |a: &AudioClip, label: &str, args: &mut Vec<String>, filter: &mut String| -> Result<()> {
            if a.looped {
                args.extend(["-stream_loop".into(), "-1".into()]);
            }
            args.extend(["-i".into(), path(&a.file)?.into()]);
            *filter += &audio_chain(inputs, a, label);
            *filter += ";";
            inputs += 1;
            Ok(())
        };
    let mut speech_labels = vec![];
    for (i, a) in speech.iter().enumerate() {
        let label = format!("s{i}");
        add(a, &label, &mut args, &mut filter)?;
        speech_labels.push(label);
    }
    let mut bgm_labels = vec![];
    for (i, a) in bgm.iter().enumerate() {
        let label = format!("b{i}");
        add(a, &label, &mut args, &mut filter)?;
        bgm_labels.push((label, a.duck));
    }
    let mix_of = |labels: &[String], out: &str| {
        format!(
            "{}amix=inputs={}:normalize=0:duration=longest,apad[{out}];",
            labels.iter().map(|l| format!("[{l}]")).collect::<String>(),
            labels.len()
        )
    };
    let mut finals = vec![];
    if !speech_labels.is_empty() {
        // apad: speech lasts to the end, else a ducked BGM (sidechain) stops with the last line.
        filter += &mix_of(&speech_labels, "dlg");
        if bgm_labels.iter().any(|(_, d)| *d) {
            filter += "[dlg]asplit=2[dlg1][sc];";
            finals.push("dlg1".to_string());
        } else {
            finals.push("dlg".to_string());
        }
    }
    for (label, duck) in &bgm_labels {
        if *duck && !speech_labels.is_empty() {
            filter += &format!(
                "[{label}][sc]sidechaincompress=threshold=0.02:ratio=8:attack=20:release=300[{label}d];"
            );
            finals.push(format!("{label}d"));
        } else {
            finals.push(label.clone());
        }
    }
    if finals.is_empty() {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            "anullsrc=r=48000:cl=stereo".into(),
        ]);
        filter += &format!("[{inputs}:a]anull[mix];");
        inputs += 1;
    } else {
        filter += &mix_of(&finals, "mix");
    }
    filter += &format!(
        "[mix]loudnorm=I={}:TP=-1.5:LRA=11,aresample=48000[aout]",
        tl.lufs.unwrap_or(-16.0)
    );
    let subs_input = inputs;
    if !tl.text.is_empty() {
        args.extend(["-i".into(), path(srt_out)?.into()]);
    }
    args.extend([
        "-filter_complex".into(),
        filter,
        "-map".into(),
        "0:v".into(),
        "-map".into(),
        "[aout]".into(),
    ]);
    if !tl.text.is_empty() {
        args.extend([
            "-map".into(),
            format!("{subs_input}:s"),
            "-c:s".into(),
            "mov_text".into(),
        ]);
    }
    if tl.ai_mark {
        args.extend([
            "-metadata".into(),
            "comment=内容由 AI 生成".into(),
            "-metadata".into(),
            "aigc=1".into(),
        ]);
    }
    args.extend([
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-t".into(),
        secs(tl.duration_ms),
        path(out)?.into(),
    ]);
    let muxed = ffmpeg(&args.iter().map(String::as_str).collect::<Vec<_>>());
    std::fs::remove_file(&picture).ok();
    for b in &batches {
        std::fs::remove_file(&b.file).ok();
    }
    muxed
}

/// Frame number of a time at `fps`, rounded: every cut is converted on its own, so nothing drifts.
pub fn frame_at(ms: u32, fps: u32) -> u32 {
    ((ms as u64 * fps as u64 + 500) / 1000) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_from_absolute_time_and_srt() {
        // 3 × 1.01 s at 30 fps: summing rounded lengths would drift; absolute time does not.
        assert_eq!((frame(1010), frame(2020), frame(3030)), (30, 61, 91));
        let s = srt(&[TextClip {
            from_ms: 61_500,
            to_ms: 3_723_004,
            text: "你好".into(),
        }]);
        assert_eq!(s, "1\n00:01:01,500 --> 01:02:03,004\n你好\n");
    }
}
