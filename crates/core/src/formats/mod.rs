//! Formats. Registered at compile time by [`get`].
//!
//! `timeline`, `tools` and `agents` join the trait in the milestones that introduce their
//! types (M4, M6).

use anyhow::Result;
use serde::Serialize;

use crate::Studio;
use crate::engine::{PlanDraft, Scope};
use crate::model::Project;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct StepSpec {
    pub key: &'static str,
}

impl StepSpec {
    /// The step's display name (`step.<key>`).
    pub fn name(&self) -> String {
        t!(format!("step.{}", self.key)).into()
    }
}

pub trait Format: Send + Sync {
    fn key(&self) -> &'static str;
    /// The format's display name (`format.<key>`).
    fn name(&self) -> String {
        t!(format!("format.{}", self.key())).into()
    }
    fn steps(&self) -> &'static [StepSpec];
    /// What the run button would do for `scope`: missing and stale work only.
    fn plan(&self, _studio: &Studio, _project: &Project, _scope: &Scope) -> Result<PlanDraft> {
        Ok(PlanDraft {
            label: t!("format.unsupported", name = self.name()).into(),
            items: vec![],
        })
    }
}

const DRAMA_STEPS: &[StepSpec] = &[
    StepSpec { key: "script" },
    StepSpec { key: "assets" },
    StepSpec { key: "storyboard" },
    StepSpec { key: "final" },
];

struct Drama;
impl Format for Drama {
    fn key(&self) -> &'static str {
        "drama"
    }

    fn steps(&self) -> &'static [StepSpec] {
        DRAMA_STEPS
    }
    fn plan(&self, studio: &Studio, project: &Project, scope: &Scope) -> Result<PlanDraft> {
        match scope.stage.as_deref() {
            None | Some("script") => studio.plan_script(project, scope),
            Some("assets" | "storyboard") => studio.plan_production(project, scope),
            Some("final") => studio.plan_final(project, scope),
            Some(other) => anyhow::bail!(t!("format.no_step", step = other)),
        }
    }
}

pub const ALL: &[&dyn Format] = &[&Drama];

pub fn get(key: &str) -> Option<&'static dyn Format> {
    ALL.iter().copied().find(|f| f.key() == key)
}
