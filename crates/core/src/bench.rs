//! `ai-drama-studio bench`: runs a fixed premise end to end with the current accounts and
//! reports the core metrics, once with the active prompt templates and, when candidates exist,
//! once with every candidate forced on — so two template versions compare on the same story.
//
// shortcut: a fixed premise instead of a stored gold project (3 episodes × ~20 shots); with real
// models the scripts differ run to run. Freeze a gold project when results need to be exact.

use anyhow::{Result, bail};
use serde::Serialize;

use crate::Studio;
use crate::engine::Scope;
use crate::metrics::Metrics;
use crate::model::NewProject;

const PREMISE: &str =
    "落魄设计师林夏在雨夜重逢多年前不告而别的顾言，才发现他是自己新公司的继承人。";

#[derive(Clone, Debug, Serialize)]
pub struct BenchRun {
    /// `active` | `candidate`
    pub variant: String,
    pub project_id: i64,
    pub metrics: Metrics,
}

#[derive(Clone, Debug, Serialize)]
pub struct BenchReport {
    pub route: String,
    pub runs: Vec<BenchRun>,
}

impl Studio {
    fn has_candidates(&self) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM prompt_templates WHERE status = 'candidate')",
            [],
            |r| r.get(0),
        )?)
    }

    /// Plans and runs `scope` until nothing more is planned (each run re-plans itself as it goes).
    fn run_through(&self, project_id: i64, scope: &Scope) -> Result<()> {
        for _ in 0..20 {
            let plan = self.plan(project_id, scope.clone(), "bench")?;
            if plan.items.is_empty() {
                return Ok(());
            }
            self.commit_plan(plan.id, "bench")?;
            self.run_until_idle()?;
        }
        bail!(t!("bench.not_converged"))
    }

    fn bench_once(&self, route: &str, variant: &str) -> Result<BenchRun> {
        *self
            .rollout_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some(if variant == "candidate" { 1.0 } else { 0.0 });
        let project = self.create_project(NewProject {
            title: t!(
                "bench.title",
                route = route,
                variant = variant,
                time = crate::db::now()
            )
            .into(),
            logline: Some(PREMISE.into()),
            ..Default::default()
        })?;
        self.set_policy(project.id, &serde_json::json!({ "route": route }))?;
        // ① every script step, each confirmed as is.
        for stage in ["creative", "design", "episodes", "scenes"] {
            self.run_through(project.id, &Scope::default())?;
            self.confirm_step(project.id, stage)?;
        }
        // ②–④ for every episode: references, shots, frames, videos, voices, render.
        for e in self.list_episodes(project.id)? {
            let scope = Scope {
                stage: Some("final".into()),
                episode_ids: vec![e.id],
                ..Default::default()
            };
            self.run_through(project.id, &scope)?;
        }
        Ok(BenchRun {
            variant: variant.into(),
            project_id: project.id,
            metrics: self.metrics(project.id)?,
        })
    }

    /// Runs the benchmark. Holds the runner lease so a running GUI cannot execute the same jobs.
    pub fn bench(&self, route: &str) -> Result<BenchReport> {
        if !["quality", "balanced", "cheap"].contains(&route) {
            bail!(t!("bench.bad_policy"));
        }
        if !self.acquire_lease("bench")? {
            bail!(t!("bench.busy"));
        }
        let mut variants = vec!["active"];
        if self.has_candidates()? {
            variants.push("candidate");
        }
        let result = variants
            .iter()
            .map(|v| self.bench_once(route, v))
            .collect::<Result<Vec<_>>>();
        *self
            .rollout_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.release_lease("bench")?;
        Ok(BenchReport {
            route: route.into(),
            runs: result?,
        })
    }
}

fn pct(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

/// The report as Markdown: one column per variant.
pub fn markdown(r: &BenchReport) -> String {
    let mut out = format!(
        "# {}\n\n| {} |",
        t!("bench.report_title", route = r.route),
        t!("bench.metric")
    );
    for run in &r.runs {
        out += &format!(
            " {} |",
            t!("bench.column", variant = run.variant, id = run.project_id)
        );
    }
    out += "\n|---|";
    out += &"---|".repeat(r.runs.len());
    out += "\n";
    let row = |name: &str, f: &dyn Fn(&Metrics) -> String| {
        let cells: String = r
            .runs
            .iter()
            .map(|run| format!(" {} |", f(&run.metrics)))
            .collect();
        format!("| {name} |{cells}\n")
    };
    out += &row(&t!("bench.shots"), &|m| m.shots.to_string());
    out += &row(&t!("production.usable_rate"), &|m| pct(m.usable_rate));
    out += &row(&t!("bench.hands_free"), &|m| {
        format!("{}/{}", m.hands_free_episodes, m.episodes)
    });
    out += &row(&t!("production.cost_per_minute"), &|m| {
        m.cost_per_minute.map_or("-".into(), |c| format!("¥{c:.2}"))
    });
    out += &row(&t!("bench.cost_estimate"), &|m| {
        format!("¥{:.2} / ¥{:.2}", m.cost, m.estimate)
    });
    out += &row(&t!("bench.wall"), &|m| {
        t!(
            "common.seconds",
            n = format!("{:.1}", m.wall_ms as f64 / 1000.0)
        )
        .into()
    });
    out += &row(&t!("bench.split"), &|m| {
        t!(
            "common.seconds",
            n = format!(
                "{:.1} / {:.1} / {:.1}",
                m.queue_ms as f64 / 1000.0,
                m.exec_ms as f64 / 1000.0,
                m.external_ms as f64 / 1000.0
            )
        )
        .into()
    });
    out += &row(&t!("production.rework_rate"), &|m| pct(m.rework_rate));
    out += &row(&t!("production.interventions"), &|m| {
        m.interventions.to_string()
    });
    out += &row(&t!("production.degraded_rate"), &|m| pct(m.degraded_rate));
    out += &row(&t!("bench.templates"), &|m| {
        m.by_template
            .iter()
            .map(|t| format!("{} v{}: {}", t.key, t.version, pct(t.usable_rate)))
            .collect::<Vec<_>>()
            .join("; ")
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{demo, temp_root};

    #[test]
    fn compares_active_and_candidate_templates() {
        if !crate::media::has_ffmpeg() {
            return;
        }
        let s = Studio::open_ephemeral(&temp_root("bench")).unwrap();
        demo(&s, "mock-text");
        s.add_account(crate::model::NewAccount {
            name: "视频".into(),
            protocol: "mock".into(),
            models: vec!["mock-video".into(), "mock-tts".into()],
            ..Default::default()
        })
        .unwrap();
        let (base, _) = s.template("frame.first", "generic", "en").unwrap();
        let v = s
            .save_prompt_template(
                "frame.first",
                "generic",
                "en",
                &format!("{base}\nMake it more cinematic."),
                Some(0.1),
            )
            .unwrap();
        assert!(
            s.save_prompt_template("frame.first", "generic", "en", "{{nope}}", Some(0.1))
                .is_err()
        );

        let report = s.bench("balanced").unwrap();
        assert_eq!(report.runs.len(), 2);
        let versions = |i: usize| -> Vec<i64> {
            report.runs[i]
                .metrics
                .by_template
                .iter()
                .map(|t| t.version)
                .collect()
        };
        assert_eq!(versions(0), [1]);
        assert_eq!(versions(1), [v]);
        for run in &report.runs {
            let m = &run.metrics;
            assert!(m.shots > 0 && m.usable == m.shots, "{m:?}");
            assert_eq!((m.episodes, m.hands_free_episodes), (2, 2));
            assert!(m.minutes > 0.0 && m.wall_ms >= 0);
        }
        let md = markdown(&report);
        assert!(
            md.contains("frame.first v1") && md.contains(&format!("frame.first v{v}")),
            "{md}"
        );
        // Routing learned from the QA verdicts.
        let n: i64 = s
            .conn()
            .query_row("SELECT coalesce(sum(n), 0) FROM model_stats", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(n > 0);
        // Promote the candidate: it becomes the active version for everyone.
        s.promote_template("frame.first", "generic", "en", v)
            .unwrap();
        assert_eq!(s.template("frame.first", "generic", "en").unwrap().1, v);
    }
}
