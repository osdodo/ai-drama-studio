use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::story::{actor, owned, project};
use super::{Caller, Risk, Tool, parse, schema};
use crate::Studio;
use crate::shots::Shot;

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "list_assets",
        description: "List characters, locations and props with their current reference images",
        input_schema: schema::<ProjectArg>,
        risk: Risk::Read,
        handler: list_assets,
    },
    Tool {
        name: "list_shots",
        description: "List every shot in an episode (address, shot size, angle, camera movement, duration, lines)",
        input_schema: schema::<EpisodeArg>,
        risk: Risk::Read,
        handler: list_shots,
    },
    Tool {
        name: "get_shot",
        description: "Read a shot by address, e.g. S03-02; returns its ShotSpec and first-frame version",
        input_schema: schema::<ShotAddress>,
        risk: Risk::Read,
        handler: get_shot,
    },
    Tool {
        name: "patch_shot",
        description: "Change ShotSpec fields of a shot (enums may be given in Chinese, e.g. 「仰拍」); returns the outputs that go stale",
        input_schema: schema::<PatchShot>,
        risk: Risk::Write,
        handler: patch_shot,
    },
    Tool {
        name: "delete_shot",
        description: "Delete a shot (cannot be undone; the user must confirm in the app)",
        input_schema: schema::<ShotAddress>,
        risk: Risk::Destructive,
        handler: delete_shot,
    },
    Tool {
        name: "undo",
        description: "Restore a shot / script / scene to an earlier version (entity_kind: shot | episode | scene)",
        input_schema: schema::<UndoArgs>,
        risk: Risk::Write,
        handler: undo,
    },
    Tool {
        name: "lock_shot",
        description: "Lock or unlock a shot; locked shots are never rewritten by batch operations",
        input_schema: schema::<LockShot>,
        risk: Risk::Write,
        handler: lock_shot,
    },
    Tool {
        name: "link_tail_frame",
        description: "Last-frame chaining: make the last frame of this shot's video the next shot's first frame; the next shot's video goes stale",
        input_schema: schema::<ShotAddress>,
        risk: Risk::Write,
        handler: link_tail_frame,
    },
    Tool {
        name: "list_reviews",
        description: "List outputs needing attention (still failing QA after reworks, or made by a fallback), with the issues",
        input_schema: schema::<ProjectArg>,
        risk: Risk::Read,
        handler: list_reviews,
    },
    Tool {
        name: "resolve_review",
        description: "Resolve one item needing attention: approve=true uses it; false rejects it (tags required, e.g. anatomy) and the next run regenerates it",
        input_schema: schema::<ResolveReview>,
        risk: Risk::Write,
        handler: resolve_review,
    },
    Tool {
        name: "select_version",
        description: "Select a generated version",
        input_schema: schema::<GenerationArg>,
        risk: Risk::Write,
        handler: select_version,
    },
    Tool {
        name: "plan_generate",
        description: "Estimate what a step would generate (stage: assets for reference images / storyboard for an episode's shots and first frames); nothing runs until commit_plan",
        input_schema: schema::<super::story::PlanArgs>,
        risk: Risk::Paid,
        handler: super::story::run_writer_step,
    },
];

#[derive(Deserialize, JsonSchema)]
struct ProjectArg {
    project_id: Option<i64>,
}
#[derive(Deserialize, JsonSchema)]
struct EpisodeArg {
    episode_id: i64,
}
#[derive(Deserialize, JsonSchema)]
struct ShotAddress {
    episode_id: i64,
    /// e.g. S03-02
    address: String,
}
#[derive(Deserialize, JsonSchema)]
struct PatchShot {
    episode_id: i64,
    address: String,
    /// Some ShotSpec fields, e.g. {"angle_v": "low", "duration_ms": 4000}
    patch: Value,
}
#[derive(Deserialize, JsonSchema)]
struct LockShot {
    episode_id: i64,
    address: String,
    locked: bool,
}
#[derive(Deserialize, JsonSchema)]
struct UndoArgs {
    entity_kind: String,
    entity_id: i64,
    version: i64,
}
#[derive(Deserialize, JsonSchema)]
struct ResolveReview {
    review_id: i64,
    approve: bool,
    /// Rejection reasons: anatomy | artifact | character_consistency | spec_adherence | continuity | motion | sync | audio;
    /// add inpaint to redraw only the region QA boxed (first frames only)
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    note: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
struct GenerationArg {
    generation_id: i64,
}

fn summary(studio: &Studio, s: &Shot) -> Result<Value> {
    use crate::compiler::vocab::label;
    let first = studio.selected_generation("shot", s.id, "first")?;
    let fresh = match &first {
        Some(g) => Some(studio.frame_input_hash(s)? == g.input_hash),
        None => None,
    };
    Ok(json!({
        "id": s.id, "address": s.address(), "locked": s.locked,
        "camera": format!("{} · {} · {}", label("size", &s.spec.size), label("angle_v", &s.spec.angle_v), label("movement", &s.spec.movement)),
        "duration_s": s.spec.duration_ms as f64 / 1000.0,
        "dialogue": s.dialogue.iter().map(|l| l.text.clone()).collect::<Vec<_>>(),
        "first_frame": first.map(|g| json!({ "generation_id": g.id, "fresh": fresh })),
    }))
}

fn list_assets(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ProjectArg = parse(args)?;
    let assets = studio.list_assets(project(caller, a.project_id)?)?;
    let mut out = vec![];
    for a in assets {
        let g = studio.selected_generation(&a.kind, a.id, "ref_sheet")?;
        out.push(
            json!({ "kind": a.kind, "id": a.id, "name": a.name, "description": a.description,
            "ref_generation_id": g.map(|g| g.id) }),
        );
    }
    Ok(Value::Array(out))
}

fn list_shots(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: EpisodeArg = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let shots = studio.list_shots(a.episode_id)?;
    Ok(Value::Array(
        shots
            .iter()
            .map(|s| summary(studio, s))
            .collect::<Result<_>>()?,
    ))
}

fn get_shot(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ShotAddress = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let s = studio.find_shot(a.episode_id, &a.address)?;
    let mut v = summary(studio, &s)?;
    v["spec"] = serde_json::to_value(&s.spec)?;
    Ok(v)
}

fn patch_shot(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: PatchShot = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let s = studio.find_shot(a.episode_id, &a.address)?;
    let impact = studio.patch_shot(s.id, &a.patch, actor(caller))?;
    Ok(
        json!({ "shot_id": s.id, "address": s.address(), "revision": impact.revision, "stale": impact.stale,
        "conflicts": impact.conflicts }),
    )
}

fn lock_shot(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: LockShot = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let s = studio.find_shot(a.episode_id, &a.address)?;
    studio.lock_shot(s.id, a.locked)?;
    Ok(json!({ "ok": true }))
}

fn link_tail_frame(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ShotAddress = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let s = studio.find_shot(a.episode_id, &a.address)?;
    let g = studio.link_tail_frame(s.id)?;
    Ok(json!({ "next_shot_id": g.owner_id, "generation_id": g.id }))
}

fn delete_shot(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ShotAddress = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let s = studio.find_shot(a.episode_id, &a.address)?;
    studio.delete_shot(s.id)?;
    Ok(json!({ "deleted": s.address() }))
}

fn undo(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: UndoArgs = parse(args)?;
    let (table, kind) = match a.entity_kind.as_str() {
        "shot" => (
            "(SELECT s.id, e.project_id FROM shots s JOIN scenes c ON c.id = s.scene_id JOIN episodes e ON e.id = c.episode_id)",
            "shot",
        ),
        "scene" => (
            "(SELECT c.id, e.project_id FROM scenes c JOIN episodes e ON e.id = c.episode_id)",
            "scene",
        ),
        "episode" => ("episodes", "episode"),
        other => anyhow::bail!(t!("error.cannot_undo_kind", kind = other)),
    };
    owned(studio, caller, table, a.entity_id)?;
    let v = studio.undo(kind, a.entity_id, a.version, actor(caller))?;
    Ok(json!({ "restored": a.version, "revision": v }))
}

fn list_reviews(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ProjectArg = parse(args)?;
    Ok(serde_json::to_value(
        studio.list_reviews(project(caller, a.project_id)?)?,
    )?)
}

fn resolve_review(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ResolveReview = parse(args)?;
    owned(
        studio,
        caller,
        "(SELECT r.id, g.project_id FROM reviews r JOIN generations g ON g.id = r.generation_id)",
        a.review_id,
    )?;
    studio.resolve_review(a.review_id, a.approve, &a.tags, a.note.as_deref())?;
    Ok(json!({ "ok": true }))
}

fn select_version(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: GenerationArg = parse(args)?;
    owned(studio, caller, "generations", a.generation_id)?;
    let g = studio
        .select_version(a.generation_id)
        .context(t!("error.select_failed"))?;
    Ok(json!({ "generation_id": g.id, "slot": g.slot }))
}
