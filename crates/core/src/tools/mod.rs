//! One tool registry for the GUI, the Showrunner agent, MCP and templates.
//! Business rules live in [`Studio`]; tools are thin typed wrappers around it.

mod project;
mod shot;
mod story;

use anyhow::{Result, anyhow};
use schemars::{JsonSchema, Schema};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Studio;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    Read,
    Write,
    Paid,
    Destructive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Gui,
    Agent,
    Mcp,
    Template,
}

pub struct Caller {
    pub origin: Origin,
    /// When bound, every entity id must belong to this project and project ids in arguments are ignored.
    pub project_id: Option<i64>,
}

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: fn() -> Schema,
    pub risk: Risk,
    pub handler: fn(&Studio, &Caller, Value) -> Result<Value>,
}

pub fn all() -> impl Iterator<Item = &'static Tool> {
    project::TOOLS.iter().chain(story::TOOLS).chain(shot::TOOLS)
}

pub fn find(name: &str) -> Option<&'static Tool> {
    all().find(|t| t.name == name)
}

pub fn call(studio: &Studio, caller: &Caller, name: &str, args: Value) -> Result<Value> {
    let tool = find(name).ok_or_else(|| anyhow!(t!("mcp.no_tool", name = name)))?;
    // Deleting needs a person at the GUI (an approval card counts, it calls as Gui).
    if tool.risk == Risk::Destructive && caller.origin != Origin::Gui {
        anyhow::bail!(t!("tool.delete_needs_gui", name = name));
    }
    (tool.handler)(studio, caller, args)
}

/// Typed arguments; a bad field yields serde's message, which names the field.
fn parse<T: DeserializeOwned>(args: Value) -> Result<T> {
    let args = if args.is_null() {
        Value::Object(Default::default())
    } else {
        args
    };
    serde_json::from_value(args).map_err(|e| anyhow!(t!("error.bad_param", error = e)))
}

fn schema<T: JsonSchema>() -> Schema {
    schemars::schema_for!(T)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_round_trip_and_scope() {
        let dir = std::env::temp_dir().join(format!("ads-tools-{}", std::process::id()));
        let s = Studio::open_ephemeral(&dir).unwrap();
        let gui = Caller {
            origin: Origin::Gui,
            project_id: None,
        };
        for t in all() {
            assert!(
                (t.input_schema)().as_object().is_some(),
                "{} schema",
                t.name
            );
        }
        let a = call(&s, &gui, "create_project", json!({"title": "A"})).unwrap();
        let b = call(&s, &gui, "create_project", json!({"title": "B"})).unwrap();
        assert_eq!(
            call(&s, &gui, "list_projects", Value::Null)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // A session bound to A ignores the project id it is handed.
        let bound = Caller {
            origin: Origin::Mcp,
            project_id: Some(a["id"].as_i64().unwrap()),
        };
        let o = call(&s, &bound, "get_overview", json!({"project_id": b["id"]})).unwrap();
        assert_eq!(o["project"]["title"], "A");
        assert_eq!(o["steps"][0]["key"], "script");

        // Bound to A: B's rows are out of reach, A's are fine.
        let plan = call(&s, &gui, "run_writer_step", json!({"project_id": b["id"]})).unwrap();
        let err = call(
            &s,
            &bound,
            "commit_plan",
            json!({"plan_id": plan["plan_id"]}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not in the current project"));
        let plan = call(
            &s,
            &bound,
            "run_writer_step",
            json!({"project_id": b["id"]}),
        )
        .unwrap();
        assert_eq!(plan["label"], "Generate Concept");
        assert!(
            call(
                &s,
                &bound,
                "commit_plan",
                json!({"plan_id": plan["plan_id"]})
            )
            .is_ok()
        );

        let err = call(&s, &gui, "create_project", json!({"format": "drama"})).unwrap_err();
        assert!(err.to_string().contains("title"));
        assert!(call(&s, &gui, "nope", Value::Null).is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
