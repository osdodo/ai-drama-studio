use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Caller, Risk, Tool, parse, schema};
use crate::{Studio, formats, model::NewProject};

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "list_projects",
        description: "List all projects",
        input_schema: schema::<NoArgs>,
        risk: Risk::Read,
        handler: list_projects,
    },
    Tool {
        name: "create_project",
        description: "Create a short-drama project",
        input_schema: schema::<NewProject>,
        risk: Risk::Write,
        handler: create_project,
    },
    Tool {
        name: "get_metrics",
        description: "Project metrics: usable rate, cost per minute, generation time (queued / executing / waiting on vendors), rework rate, human interventions, degraded rate, and usable rate per first-frame template version",
        input_schema: schema::<ProjectArg>,
        risk: Risk::Read,
        handler: get_metrics,
    },
    Tool {
        name: "save_prompt_template",
        description: "Save a new version of a prompt template (e.g. key=frame.first); rollout 0–1 makes it a candidate served to that share of shots, omitted makes it active right away",
        input_schema: schema::<SaveTemplate>,
        risk: Risk::Write,
        handler: save_prompt_template,
    },
    Tool {
        name: "promote_template",
        description: "Promote a candidate template version to active",
        input_schema: schema::<PromoteTemplate>,
        risk: Risk::Write,
        handler: promote_template,
    },
    Tool {
        name: "export_project",
        description: "Export the project as one zip (scripts, storyboard, versions, media; no accounts or keys) into exports/ in the data folder, and return the path",
        input_schema: schema::<ProjectArg>,
        risk: Risk::Write,
        handler: export_project,
    },
    Tool {
        name: "get_overview",
        description: "Project overview: basic info and the format's steps",
        input_schema: schema::<ProjectArg>,
        risk: Risk::Read,
        handler: get_overview,
    },
    Tool {
        name: "read_skill",
        description: "Read a skill's full steps (available skills are listed in the system prompt)",
        input_schema: schema::<SkillName>,
        risk: Risk::Read,
        handler: read_skill,
    },
];

#[derive(Deserialize, JsonSchema)]
struct SkillName {
    name: String,
}

fn read_skill(studio: &Studio, _: &Caller, args: Value) -> Result<Value> {
    let a: SkillName = parse(args)?;
    Ok(json!({ "name": a.name, "content": studio.read_skill(&a.name)? }))
}

#[derive(Deserialize, JsonSchema)]
struct NoArgs {}

#[derive(Deserialize, JsonSchema)]
struct ProjectArg {
    /// Ignored when the session is bound to a project
    project_id: Option<i64>,
}

fn list_projects(studio: &Studio, _: &Caller, args: Value) -> Result<Value> {
    parse::<NoArgs>(args)?;
    let list: Vec<Value> = studio
        .list_projects()?
        .into_iter()
        .map(|p| json!({ "id": p.id, "title": p.title, "format": p.format, "updated_at": p.updated_at }))
        .collect();
    Ok(Value::Array(list))
}

#[derive(Deserialize, JsonSchema)]
struct SaveTemplate {
    key: String,
    /// Default generic
    #[serde(default)]
    family: Option<String>,
    /// Default en
    #[serde(default)]
    lang: Option<String>,
    content: String,
    #[serde(default)]
    rollout: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
struct PromoteTemplate {
    key: String,
    version: i64,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    lang: Option<String>,
}

fn export_project(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let arg: ProjectArg = parse(args)?;
    let id = caller
        .project_id
        .or(arg.project_id)
        .context(t!("error.need_project_id"))?;
    let p = studio.get_project(id)?;
    // Callers never choose the path: exports land in one known folder.
    let dir = studio.root().join("exports");
    std::fs::create_dir_all(&dir)?;
    let stamp = crate::db::now().replace([':', '-'], "");
    let path = dir.join(format!("{}_{}_{stamp}.zip", p.id, p.folder));
    studio.export_project(id, &path)?;
    Ok(json!({ "path": path }))
}

fn get_metrics(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let arg: ProjectArg = parse(args)?;
    let id = caller
        .project_id
        .or(arg.project_id)
        .context(t!("error.need_project_id"))?;
    Ok(serde_json::to_value(studio.metrics(id)?)?)
}

fn save_prompt_template(studio: &Studio, _: &Caller, args: Value) -> Result<Value> {
    let a: SaveTemplate = parse(args)?;
    let v = studio.save_prompt_template(
        &a.key,
        a.family.as_deref().unwrap_or("generic"),
        a.lang.as_deref().unwrap_or("en"),
        &a.content,
        a.rollout,
    )?;
    Ok(json!({ "version": v }))
}

fn promote_template(studio: &Studio, _: &Caller, args: Value) -> Result<Value> {
    let a: PromoteTemplate = parse(args)?;
    studio.promote_template(
        &a.key,
        a.family.as_deref().unwrap_or("generic"),
        a.lang.as_deref().unwrap_or("en"),
        a.version,
    )?;
    Ok(json!({ "ok": true }))
}

fn create_project(studio: &Studio, _: &Caller, args: Value) -> Result<Value> {
    let p = studio.create_project(parse(args)?)?;
    Ok(json!({ "id": p.id, "title": p.title, "format": p.format }))
}

fn get_overview(studio: &Studio, caller: &Caller, args: Value) -> Result<Value> {
    let arg: ProjectArg = parse(args)?;
    let id = caller
        .project_id
        .or(arg.project_id)
        .context(t!("error.need_project_id"))?;
    let project = studio.get_project(id)?;
    let steps = formats::get(&project.format)
        .map(|f| f.steps())
        .unwrap_or_default();
    Ok(json!({ "project": project, "steps": steps }))
}
