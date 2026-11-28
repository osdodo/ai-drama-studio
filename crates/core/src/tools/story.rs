use anyhow::{Context, Result, bail};
use rusqlite::OptionalExtension;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Caller, Origin, Risk, Tool, parse, schema};
use crate::Studio;
use crate::engine::Scope;
use crate::revisions::Actor;

/// Largest estimate (CNY) one MCP `commit_plan` may run unless the project policy says otherwise.
const MCP_COMMIT_LIMIT: f64 = 20.0;

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "run_writer_step",
        description: "Estimate what the current script step (concept / series design / episodes / scenes) would generate; returns plan_id, nothing runs until commit_plan",
        input_schema: schema::<PlanArgs>,
        risk: Risk::Paid,
        handler: run_writer_step,
    },
    Tool {
        name: "commit_plan",
        description: "Run a plan; returns run_id",
        input_schema: schema::<PlanId>,
        risk: Risk::Paid,
        handler: commit_plan,
    },
    Tool {
        name: "confirm_step",
        description: "Confirm a script step: creative / design / episodes / scenes",
        input_schema: schema::<ConfirmArgs>,
        risk: Risk::Write,
        handler: confirm_step,
    },
    Tool {
        name: "get_episode",
        description: "Read an episode's script and scenes",
        input_schema: schema::<EpisodeId>,
        risk: Risk::Read,
        handler: get_episode,
    },
    Tool {
        name: "update_script",
        description: "Rewrite an episode's script (replaces the whole episode); can be undone",
        input_schema: schema::<UpdateScript>,
        risk: Risk::Write,
        handler: update_script,
    },
    Tool {
        name: "get_run",
        description: "Get a run's status and job counts",
        input_schema: schema::<RunId>,
        risk: Risk::Read,
        handler: get_run,
    },
    Tool {
        name: "cancel_run",
        description: "Cancel a run",
        input_schema: schema::<RunId>,
        risk: Risk::Write,
        handler: cancel_run,
    },
];

#[derive(Deserialize, JsonSchema)]
pub(super) struct PlanArgs {
    /// Ignored when the session is bound to a project
    project_id: Option<i64>,
    #[serde(flatten)]
    scope: Scope,
}
#[derive(Deserialize, JsonSchema)]
struct PlanId {
    plan_id: i64,
}
#[derive(Deserialize, JsonSchema)]
struct ConfirmArgs {
    project_id: Option<i64>,
    /// creative | design | episodes | scenes
    step: String,
}
#[derive(Deserialize, JsonSchema)]
struct EpisodeId {
    episode_id: i64,
}
#[derive(Deserialize, JsonSchema)]
struct UpdateScript {
    episode_id: i64,
    script: String,
}
#[derive(Deserialize, JsonSchema)]
struct RunId {
    run_id: i64,
}

pub(super) fn actor(caller: &Caller) -> Actor {
    match caller.origin {
        Origin::Gui => Actor::User,
        Origin::Agent => Actor::Agent,
        Origin::Mcp => Actor::Mcp,
        Origin::Template => Actor::System,
    }
}

fn origin(caller: &Caller) -> &'static str {
    match caller.origin {
        Origin::Gui => "gui",
        Origin::Agent => "agent",
        Origin::Mcp => "mcp",
        Origin::Template => "template",
    }
}

pub(super) fn project(caller: &Caller, arg: Option<i64>) -> Result<i64> {
    caller
        .project_id
        .or(arg)
        .context(t!("error.need_project_id"))
}

/// A bound session may only touch rows of its own project.
pub(super) fn owned(studio: &Studio, caller: &Caller, table: &str, id: i64) -> Result<()> {
    let Some(bound) = caller.project_id else {
        return Ok(());
    };
    let owner: Option<i64> = studio
        .conn()
        .query_row(
            &format!("SELECT project_id FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if owner != Some(bound) {
        bail!(t!("error.not_in_project", id = id));
    }
    Ok(())
}

pub(super) fn run_writer_step(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: PlanArgs = parse(args)?;
    let plan = studio.plan(project(caller, a.project_id)?, a.scope, origin(caller))?;
    Ok(
        json!({ "plan_id": plan.id, "label": plan.label, "jobs": plan.items.len(),
        "estimate": plan.estimate, "expires_at": plan.expires_at }),
    )
}

fn commit_plan(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: PlanId = parse(args)?;
    owned(studio, caller, "plans", a.plan_id)?;
    // MCP clients confirm with their own prompts; the server still caps one commit.
    if caller.origin == Origin::Mcp {
        let (project_id, estimate): (i64, String) = studio.conn().query_row(
            "SELECT project_id, estimate_json FROM plans WHERE id = ?1",
            [a.plan_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let total = serde_json::from_str::<Value>(&estimate)?["total"]
            .as_f64()
            .unwrap_or(0.0);
        let limit = studio.get_project(project_id)?.policy["max_commit"]
            .as_f64()
            .unwrap_or(MCP_COMMIT_LIMIT);
        if total > limit {
            bail!(t!(
                "error.mcp_limit",
                total = format!("{total:.2}"),
                limit = format!("{limit:.2}")
            ));
        }
    }
    Ok(json!({ "run_id": studio.commit_plan(a.plan_id, origin(caller))? }))
}

fn confirm_step(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: ConfirmArgs = parse(args)?;
    let next = studio.confirm_step(project(caller, a.project_id)?, &a.step)?;
    Ok(json!({ "next": crate::story::STAGES.get(next) }))
}

fn get_episode(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: EpisodeId = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let e = studio.get_episode(a.episode_id)?;
    let scenes = studio.list_scenes(e.id)?;
    Ok(json!({ "episode": e, "scenes": scenes }))
}

fn update_script(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: UpdateScript = parse(args)?;
    owned(studio, caller, "episodes", a.episode_id)?;
    let v = studio.update_script(a.episode_id, &a.script, actor(caller))?;
    Ok(json!({ "revision": v }))
}

fn get_run(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: RunId = parse(args)?;
    owned(studio, caller, "runs", a.run_id)?;
    studio.get_run(a.run_id)
}

fn cancel_run(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let a: RunId = parse(args)?;
    owned(studio, caller, "runs", a.run_id)?;
    studio.cancel_run(a.run_id)?;
    Ok(json!({ "ok": true }))
}
