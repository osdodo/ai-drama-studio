//! Workflow engine: Plan → Run → Jobs, scheduling with priority and aging, the runner lease,
//! the cost ledger and crash recovery. Single process, state in SQLite.

mod runner;

pub use runner::spawn_runner;

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::providers::ProviderError;
use crate::{Studio, StudioEvent, db, formats};

/// Lane → how many jobs may run at once. Per-account load is weighed by the router.
// shortcut: no per-account RPM token bucket; add it when a vendor's RPM limit actually bites.
pub const LANES: &[(&str, i64)] = &[
    ("text", 4),
    ("image", 4),
    ("video", 4),
    ("audio", 4),
    ("local", 2),
];

const PLAN_TTL_MINUTES: i64 = 15;
const BATCH_PRIORITY: i64 = 50;

/// One job a plan will create. `deps` index earlier items of the same plan.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct JobSpec {
    pub kind: String,
    pub lane: String,
    pub target_kind: String,
    pub target_id: i64,
    /// Hash of the inputs that decide the output, without any user note. Stale = differs from
    /// the hash recorded on the last successful job for the same kind and target.
    pub input_hash: String,
    /// Shown in the queue.
    pub label: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub estimate: f64,
    #[serde(default)]
    pub deps: Vec<usize>,
}

impl JobSpec {
    pub fn idempotency_key(&self) -> String {
        hash(&[
            &self.kind,
            &self.target_kind,
            &self.target_id.to_string(),
            &self.input_hash,
            &self.payload.to_string(),
        ])
    }
}

/// What to run.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Scope {
    /// Workbench step: script (default) | assets | storyboard | final
    #[serde(default)]
    pub stage: Option<String>,
    /// Revision request; applies only to the current step
    #[serde(default)]
    pub note: Option<String>,
    /// Only these episodes; empty means all
    #[serde(default)]
    pub episode_ids: Vec<i64>,
    /// Budget cap for this run (CNY)
    #[serde(default)]
    pub budget: Option<f64>,
}

/// A format's answer to "what does this scope need?".
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanDraft {
    /// Run-button text, e.g. "generate the series design", or why nothing can run, e.g. "waiting to confirm the concept".
    pub label: String,
    pub items: Vec<JobSpec>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Plan {
    pub id: i64,
    pub project_id: i64,
    pub label: String,
    pub items: Vec<JobSpec>,
    pub estimate: f64,
    pub expires_at: String,
}

/// One metered call for the ledger.
#[derive(Clone, Debug)]
pub struct CostLine {
    pub account_id: i64,
    pub model: String,
    /// token | image | second
    pub unit: &'static str,
    pub units: f64,
}

#[derive(Clone, Debug)]
pub struct ClaimedJob {
    pub id: i64,
    pub run_id: i64,
    pub project_id: i64,
    pub kind: String,
    pub target_kind: String,
    pub target_id: i64,
    pub input_hash: String,
    pub payload: Value,
    /// Set when a vendor task was already submitted (resume polling, never resubmit).
    pub external_task_id: Option<String>,
    pub account_id: Option<i64>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub id: i64,
    pub run_id: i64,
    pub kind: String,
    pub target_kind: String,
    pub target_id: i64,
    pub label: String,
    pub status: String,
    pub error: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct QueueView {
    /// Failed jobs and paused runs: things a person has to act on.
    pub pending: Vec<JobView>,
    pub paused_runs: Vec<(i64, String)>,
    pub active: Vec<JobView>,
    pub recent: Vec<JobView>,
    /// Outputs waiting for a person (failed QA / fallback).
    pub reviews: Vec<crate::qa::ReviewView>,
    pub spent: f64,
}

/// One line of run details.
#[derive(Clone, Debug, Serialize)]
pub struct JobDetail {
    pub id: i64,
    pub label: String,
    pub status: String,
    pub model: Option<String>,
    /// Routing in words: what was chosen out of how many, and every attempt.
    pub why: String,
    pub error: Option<String>,
    pub seconds: Option<f64>,
    pub cost: f64,
}

/// e.g. picked a of 3 candidates (score 0.71); a rate-limited → b succeeded.
fn route_story(log: &crate::video::RouteLog) -> String {
    let mut out: String = match log.candidates.first() {
        Some(best) => t!(
            "route.picked",
            n = log.candidates.len(),
            model = best.model,
            score = format!("{:.2}", best.score)
        )
        .into(),
        None => t!("route.none").into(),
    };
    if !log.rejected.is_empty() {
        out += &t!("route.rejected", n = log.rejected.len());
    }
    if !log.attempts.is_empty() {
        let steps: Vec<String> = log
            .attempts
            .iter()
            .map(|a| {
                let what = match a.outcome.as_str() {
                    o @ ("ok" | "rate_limited" | "content_rejected" | "rewrite" | "unavailable"
                    | "timeout" | "invalid_param" | "quota_exhausted" | "auth") => {
                        t!(format!("route.{o}"))
                    }
                    _ => t!("route.failed"),
                };
                format!("{} {what}", a.model)
            })
            .collect();
        out += &format!("; {}", steps.join(" → "));
    }
    if log.degraded {
        out += &t!("route.degraded");
    }
    out
}

pub fn hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    format!("{:x}", h.finalize())
}

fn minutes_from_now(m: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::minutes(m))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Studio {
    /// What `scope` needs, without storing a plan. For the run button's label.
    pub fn preview(&self, project_id: i64, scope: &Scope) -> Result<PlanDraft> {
        let project = self.get_project(project_id)?;
        formats::get(&project.format)
            .context(t!("error.unknown_format"))?
            .plan(self, &project, scope)
    }

    /// Works out what `scope` needs and stores it as a plan; nothing runs until [`commit_plan`].
    pub fn plan(&self, project_id: i64, scope: Scope, origin: &str) -> Result<Plan> {
        let project = self.get_project(project_id)?;
        let format = formats::get(&project.format).context(t!("error.unknown_format"))?;
        let draft = format.plan(self, &project, &scope)?;
        let estimate = draft.items.iter().map(|i| i.estimate).sum();
        let expires_at = minutes_from_now(PLAN_TTL_MINUTES);
        let conn = self.conn();
        conn.execute(
            "INSERT INTO plans (project_id, origin, scope_json, items_json, estimate_json, status, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                project_id,
                origin,
                serde_json::to_string(&scope)?,
                serde_json::to_string(&draft.items)?,
                json!({ "total": estimate, "label": draft.label }).to_string(),
                if draft.items.is_empty() { "empty" } else { "planned" },
                expires_at,
                db::now()
            ],
        )?;
        Ok(Plan {
            id: conn.last_insert_rowid(),
            project_id,
            label: draft.label,
            items: draft.items,
            estimate,
            expires_at,
        })
    }

    /// Turns a plan into a run. Re-plans first: if anything changed since, asks for a new plan.
    pub fn commit_plan(&self, plan_id: i64, origin: &str) -> Result<i64> {
        let (project_id, scope, items, status, expires_at): (i64, String, String, String, String) =
            self.conn()
                .query_row(
                    "SELECT project_id, scope_json, items_json, status, expires_at FROM plans WHERE id = ?1",
                    [plan_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?
                .with_context(|| t!("error.no_plan", id = plan_id))?;
        match status.as_str() {
            "planned" => {}
            "empty" => bail!(t!("error.plan_empty")),
            "committed" => bail!(t!("error.plan_committed")),
            _ => bail!(t!("error.plan_invalid")),
        }
        if expires_at < db::now() {
            self.set_plan_status(plan_id, "expired")?;
            bail!(t!("error.plan_expired"));
        }
        let scope: Scope = serde_json::from_str(&scope)?;
        let items: Vec<JobSpec> = serde_json::from_str(&items)?;
        let project = self.get_project(project_id)?;
        let fresh = formats::get(&project.format)
            .context(t!("error.unknown_format"))?
            .plan(self, &project, &scope)?;
        if fresh.items != items {
            self.set_plan_status(plan_id, "expired")?;
            bail!(t!("error.plan_changed"));
        }

        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now = db::now();
        tx.execute(
            "INSERT INTO runs (project_id, plan_id, origin, scope_json, priority, budget, status, created_at, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?7)",
            params![project_id, plan_id, origin, serde_json::to_string(&scope)?, BATCH_PRIORITY, scope.budget, now],
        )?;
        let run_id = tx.last_insert_rowid();
        insert_items(&tx, run_id, project_id, &items)?;
        tx.execute(
            "UPDATE plans SET status = 'committed' WHERE id = ?1",
            [plan_id],
        )?;
        refresh_run(&tx, run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(project_id));
        self.wake();
        Ok(run_id)
    }

    /// One-click runs go all the way: when a run finishes, its scope is planned again and
    /// whatever became possible (e.g. keyframes once reference images exist) joins the same
    /// run. Only work this run has not tried yet is added, so it always terminates.
    fn continue_run(&self, run_id: i64) -> Result<()> {
        let (project_id, scope, status, planned): (i64, String, String, bool) = self.conn().query_row(
            "SELECT project_id, coalesce(scope_json, '{}'), status, plan_id IS NOT NULL FROM runs WHERE id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let scope: Scope = serde_json::from_str(&scope)?;
        // A rewrite request applies once; planning it again would rewrite forever.
        if !planned || status != "succeeded" || scope.note.is_some() {
            return Ok(());
        }
        let draft = self.preview(project_id, &scope)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let tried: Vec<String> = tx
            .prepare("SELECT idempotency_key FROM jobs WHERE run_id = ?1")?
            .query_map([run_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let items: Vec<JobSpec> = draft
            .items
            .into_iter()
            .filter(|i| !tried.contains(&i.idempotency_key()))
            .collect();
        if items.is_empty() || items.iter().any(|i| !i.deps.is_empty()) {
            return Ok(());
        }
        insert_items(&tx, run_id, project_id, &items)?;
        tx.execute(
            "UPDATE runs SET status = 'running', finished_at = NULL WHERE id = ?1",
            [run_id],
        )?;
        refresh_run(&tx, run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(project_id));
        self.wake();
        Ok(())
    }

    fn set_plan_status(&self, plan_id: i64, status: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE plans SET status = ?1 WHERE id = ?2",
            params![status, plan_id],
        )?;
        Ok(())
    }

    /// Picks the next runnable job and marks it running. Order: `priority + minutes waited`.
    pub fn claim_next(&self) -> Result<Option<ClaimedJob>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        #[allow(clippy::type_complexity)]
        let candidates: Vec<(i64, i64, String, String, f64, String, Option<i64>)> = {
            let mut stmt = tx.prepare(
                "SELECT j.id, j.run_id, j.lane, j.idempotency_key,
                        coalesce(json_extract(j.payload_json, '$.estimate'), 0), coalesce(j.depends_on_json, '[]'),
                        CASE WHEN json_extract(j.payload_json, '$.manual') = 1 THEN NULL
                             ELSE json_extract(j.payload_json, '$.rework_of') END
                 FROM jobs j JOIN runs r ON r.id = j.run_id
                 WHERE j.status = 'queued' AND r.status = 'running'
                 ORDER BY j.priority + (julianday('now') - julianday(j.queued_at)) * 1440 DESC, j.id",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut claimed = None;
        let mut touched = vec![];
        for (id, run_id, lane, key, estimate, deps, rework_of) in candidates {
            let deps: Vec<i64> = serde_json::from_str(&deps)?;
            if !deps_done(&tx, &deps)? {
                continue;
            }
            let limit = LANES.iter().find(|(l, _)| *l == lane).map_or(1, |l| l.1);
            let running: i64 = tx.query_row(
                "SELECT count(*) FROM jobs WHERE lane = ?1 AND status = 'running'",
                [&lane],
                |r| r.get(0),
            )?;
            if running >= limit {
                continue;
            }
            let done_before: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE idempotency_key = ?1 AND status = 'succeeded' AND id != ?2)",
                params![key, id],
                |r| r.get(0),
            )?;
            if done_before {
                set_job_status(&tx, id, "skipped", Some(&t!("job.skipped_same_input")))?;
                touched.push(run_id);
                continue;
            }
            if let Some(parent) = rework_of
                && rework_budget_spent(&tx, run_id, estimate)?
            {
                set_job_status(&tx, id, "skipped", Some(&t!("job.skipped_budget")))?;
                tx.execute(
                    "INSERT INTO reviews (generation_id, status, note, created_at)
                     SELECT ?1, 'pending', ?2, ?3 WHERE NOT EXISTS
                       (SELECT 1 FROM reviews WHERE generation_id = ?1 AND status = 'pending')",
                    params![parent, t!("job.review_budget"), db::now()],
                )?;
                touched.push(run_id);
                continue;
            }
            let (budget, spent): (Option<f64>, f64) = tx.query_row(
                "SELECT budget, (SELECT coalesce(sum(amount), 0) FROM costs WHERE run_id = ?1 AND estimated = 0)
                 FROM runs WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if budget.is_some_and(|b| spent + estimate > b) {
                tx.execute(
                    "UPDATE runs SET status = 'paused', pause_reason = ?1 WHERE id = ?2",
                    params![
                        t!(
                            "job.over_budget",
                            spent = format!("{spent:.2}"),
                            next = format!("{estimate:.2}")
                        ),
                        run_id
                    ],
                )?;
                touched.push(run_id);
                continue;
            }
            tx.execute(
                "UPDATE jobs SET status = 'running', started_at = ?1, attempts = attempts + 1 WHERE id = ?2",
                params![db::now(), id],
            )?;
            event(&tx, id, "started", None)?;
            claimed = Some(tx.query_row(
                "SELECT id, run_id, project_id, kind, coalesce(target_kind, ''), coalesce(target_id, 0),
                        coalesce(input_hash, ''), coalesce(payload_json, '{}'), external_task_id, account_id, model
                 FROM jobs WHERE id = ?1",
                [id],
                |r| {
                    Ok(ClaimedJob {
                        id: r.get(0)?,
                        run_id: r.get(1)?,
                        project_id: r.get(2)?,
                        kind: r.get(3)?,
                        target_kind: r.get(4)?,
                        target_id: r.get(5)?,
                        input_hash: r.get(6)?,
                        payload: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                        external_task_id: r.get(8)?,
                        account_id: r.get(9)?,
                        model: r.get(10)?,
                    })
                },
            )?);
            break;
        }
        for run in &touched {
            refresh_run(&tx, *run)?;
        }
        tx.commit()?;
        drop(conn);
        if claimed.is_some() || !touched.is_empty() {
            self.emit(None);
        }
        Ok(claimed)
    }

    /// Runs a claimed job to completion. Never panics the runner: errors land on the job.
    pub fn execute(&self, job: &ClaimedJob) {
        let result = match job.kind.as_str() {
            k if k.starts_with("writer.") => crate::agents::writer::execute(self, job),
            "art.design" => crate::agents::art::execute(self, job),
            "director.shots" => crate::agents::director::execute(self, job),
            "asset.ref_image" | "frame.image" | "frame.grid" => {
                crate::production::execute(self, job)
            }
            "video.shot" => crate::video::execute(self, job),
            "video.motion" => crate::performance::execute(self, job),
            "audio.tts" => crate::sound::execute(self, job),
            "edit.render" => crate::timeline::execute(self, job),
            "qa.check" => crate::qa::execute(self, job),
            _ => Err(anyhow::anyhow!(t!("error.unknown_job", kind = job.kind))),
        };
        if let Err(e) = result {
            log::warn!("job {} ({}) failed: {e:#}", job.id, job.kind);
            if let Err(e2) = self.fail_job(job, &e) {
                log::error!("could not record failure of job {}: {e2:#}", job.id);
            }
        }
        if let Err(e) = self.continue_run(job.run_id) {
            log::error!("could not continue run {}: {e:#}", job.run_id);
        }
    }

    /// Single-threaded drain for tests and headless use.
    pub fn run_until_idle(&self) -> Result<usize> {
        let mut n = 0;
        while let Some(job) = self.claim_next()? {
            self.execute(&job);
            n += 1;
        }
        Ok(n)
    }

    /// Applies a job's output and marks it succeeded in one transaction, so a crash never
    /// leaves a written result behind a job that will run again.
    pub(crate) fn commit_job(
        &self,
        job: &ClaimedJob,
        costs: Vec<CostLine>,
        apply: impl FnOnce(&Transaction) -> Result<Value>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let cancel: bool = tx.query_row(
            "SELECT cancel_requested FROM jobs WHERE id = ?1",
            [job.id],
            |r| r.get(0),
        )?;
        if cancel {
            set_job_status(&tx, job.id, "cancelled", Some(&t!("job.cancelled")))?;
        } else {
            let result = apply(&tx)?;
            tx.execute(
                "UPDATE jobs SET status = 'succeeded', result_json = ?1, error = NULL, error_kind = NULL, finished_at = ?2 WHERE id = ?3",
                params![result.to_string(), db::now(), job.id],
            )?;
            event(&tx, job.id, "succeeded", None)?;
        }
        for c in costs {
            let amount = self.price(&c.model, c.unit, c.units);
            let unit_price = if c.units > 0.0 { amount / c.units } else { 0.0 };
            tx.execute(
                "INSERT INTO costs (job_id, run_id, project_id, account_id, model, unit, units, unit_price, amount, estimated, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10)",
                params![job.id, job.run_id, job.project_id, c.account_id, c.model, c.unit, c.units, unit_price, amount, db::now()],
            )?;
        }
        refresh_run(&tx, job.run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(job.project_id));
        Ok(())
    }

    fn fail_job(&self, job: &ClaimedJob, err: &anyhow::Error) -> Result<()> {
        let kind = err
            .downcast_ref::<ProviderError>()
            .map_or("error", ProviderError::kind);
        let msg = format!("{err:#}");
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE jobs SET status = 'failed', error_kind = ?1, error = ?2, finished_at = ?3 WHERE id = ?4",
            params![kind, msg, db::now(), job.id],
        )?;
        event(&tx, job.id, "failed", Some(&msg))?;
        refresh_run(&tx, job.run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(Some(job.project_id));
        Ok(())
    }

    /// Puts a failed job back in the queue; its blocked dependents follow once it succeeds.
    pub fn retry_job(&self, job_id: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let (run_id, status): (i64, String) = tx
            .query_row(
                "SELECT run_id, status FROM jobs WHERE id = ?1",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context(t!("error.no_job"))?;
        if status != "failed" {
            bail!(t!("error.retry_failed_only"));
        }
        tx.execute(
            "UPDATE jobs SET status = 'queued', error = NULL, error_kind = NULL, finished_at = NULL, queued_at = ?1 WHERE id = ?2",
            params![db::now(), job_id],
        )?;
        tx.execute(
            "UPDATE runs SET status = 'running', finished_at = NULL WHERE id = ?1 AND status != 'cancelled'",
            [run_id],
        )?;
        refresh_run(&tx, run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(None);
        self.wake();
        Ok(())
    }

    /// Drops a failed job from "needs attention", with the jobs still blocked behind it.
    pub fn dismiss_job(&self, job_id: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let (run_id, status): (i64, String) = tx
            .query_row(
                "SELECT run_id, status FROM jobs WHERE id = ?1",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context(t!("error.no_job"))?;
        if status != "failed" {
            bail!(t!("error.dismiss_failed_only"));
        }
        let blocked: Vec<(i64, String)> = tx
            .prepare("SELECT id, coalesce(depends_on_json, '[]') FROM jobs WHERE run_id = ?1 AND status = 'blocked' ORDER BY id")?
            .query_map([run_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // Ids ascend in dependency order, so one pass collects whole chains.
        let mut dead = vec![job_id];
        for (id, deps) in blocked {
            let deps: Vec<i64> = serde_json::from_str(&deps)?;
            if deps.iter().any(|d| dead.contains(d)) {
                dead.push(id);
            }
        }
        for id in &dead {
            set_job_status(&tx, *id, "cancelled", Some(&t!("job.removed")))?;
        }
        // Let refresh_run settle the run again: failed only if other failures remain.
        tx.execute(
            "UPDATE runs SET status = 'running' WHERE id = ?1 AND status = 'failed'",
            [run_id],
        )?;
        refresh_run(&tx, run_id)?;
        tx.commit()?;
        drop(conn);
        self.emit(None);
        Ok(())
    }

    pub fn pause_run(&self, run_id: i64) -> Result<()> {
        self.set_run_status(run_id, "paused", &["running"])
    }

    pub fn resume_run(&self, run_id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE runs SET pause_reason = NULL WHERE id = ?1",
            [run_id],
        )?;
        self.set_run_status(run_id, "running", &["paused"])?;
        self.wake();
        Ok(())
    }

    /// Stops dispatching; jobs already running finish but their results are discarded.
    pub fn cancel_run(&self, run_id: i64) -> Result<()> {
        self.set_run_status(run_id, "cancelled", &["running", "paused", "failed"])?;
        let conn = self.conn();
        conn.execute(
            "UPDATE jobs SET status = 'cancelled', finished_at = ?1 WHERE run_id = ?2 AND status IN ('queued','blocked','failed')",
            params![db::now(), run_id],
        )?;
        conn.execute(
            "UPDATE jobs SET cancel_requested = 1 WHERE run_id = ?1 AND status IN ('running','waiting_external')",
            [run_id],
        )?;
        Ok(())
    }

    fn set_run_status(&self, run_id: i64, to: &str, from: &[&str]) -> Result<()> {
        let current: String = self
            .conn()
            .query_row("SELECT status FROM runs WHERE id = ?1", [run_id], |r| {
                r.get(0)
            })
            .optional()?
            .context(t!("error.no_run"))?;
        if !from.contains(&current.as_str()) {
            bail!(t!("error.run_transition", current = current, to = to));
        }
        let finished = (to == "cancelled").then(db::now);
        self.conn().execute(
            "UPDATE runs SET status = ?1, finished_at = coalesce(?2, finished_at) WHERE id = ?3",
            params![to, finished, run_id],
        )?;
        self.emit(None);
        Ok(())
    }

    /// After a crash or a lease takeover: text/local work is requeued, paid media work
    /// without an external id fails as interrupted (never auto-retried, to avoid paying twice),
    /// work with a vendor task id is requeued to resume polling that task.
    pub fn recover(&self) -> Result<(usize, usize)> {
        let conn = self.conn();
        let requeued = conn.execute(
            "UPDATE jobs SET status = 'queued', started_at = NULL, queued_at = ?1
             WHERE (status = 'running' AND lane IN ('text','local'))
                OR (status IN ('running','waiting_external') AND external_task_id IS NOT NULL)",
            [db::now()],
        )?;
        let interrupted = conn.execute(
            "UPDATE jobs SET status = 'failed', error_kind = 'interrupted', error = ?2, finished_at = ?1
             WHERE status = 'running' AND lane NOT IN ('text','local') AND external_task_id IS NULL",
            params![db::now(), t!("job.interrupted")],
        )?;
        let runs: Vec<i64> = conn
            .prepare("SELECT id FROM runs WHERE status = 'running'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for run in runs {
            refresh_run(&conn, run)?;
        }
        Ok((requeued, interrupted))
    }

    /// Takes or renews the single-executor lease. A holder silent for 15 s can be replaced.
    pub fn acquire_lease(&self, holder: &str) -> Result<bool> {
        let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let n = self.conn().execute(
            "INSERT INTO runner_lease (id, holder, heartbeat_at) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET holder = excluded.holder, heartbeat_at = excluded.heartbeat_at
             WHERE runner_lease.holder = excluded.holder OR runner_lease.heartbeat_at < ?3",
            params![holder, db::now(), cutoff],
        )?;
        Ok(n == 1)
    }

    pub fn release_lease(&self, holder: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM runner_lease WHERE holder = ?1", [holder])?;
        Ok(())
    }

    /// Successful job's `input_hash` for this kind and target, newest first.
    pub(crate) fn last_input_hash(
        &self,
        kind: &str,
        target_kind: &str,
        target_id: i64,
    ) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT input_hash FROM jobs WHERE kind = ?1 AND target_kind = ?2 AND target_id = ?3
                 AND status = 'succeeded' ORDER BY finished_at DESC, id DESC LIMIT 1",
                params![kind, target_kind, target_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Jobs of a project that are still in flight (queued, running, blocked), by kind and target.
    pub(crate) fn in_flight(&self, project_id: i64) -> Result<Vec<(String, String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT kind, coalesce(target_kind, ''), coalesce(target_id, 0) FROM jobs j JOIN runs r ON r.id = j.run_id
             WHERE j.project_id = ?1 AND j.status IN ('queued','running','waiting_external','blocked')
             AND r.status IN ('running','paused')",
        )?;
        let rows = stmt
            .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn queue(&self, project_id: i64) -> Result<QueueView> {
        let reviews = self.list_reviews(project_id)?;
        let conn = self.conn();
        let jobs = |filter: &str, order: &str| -> Result<Vec<JobView>> {
            let mut stmt = conn.prepare(&format!(
                "SELECT j.id, j.run_id, j.kind, coalesce(json_extract(j.payload_json, '$.label'), j.kind), j.status, j.error, j.finished_at,
                        coalesce(j.target_kind, ''), coalesce(j.target_id, 0)
                 FROM jobs j JOIN runs r ON r.id = j.run_id WHERE j.project_id = ?1 AND {filter} ORDER BY {order}"
            ))?;
            let rows = stmt
                .query_map([project_id], |r| {
                    Ok(JobView {
                        id: r.get(0)?,
                        run_id: r.get(1)?,
                        kind: r.get(2)?,
                        target_kind: r.get(7)?,
                        target_id: r.get(8)?,
                        label: r.get(3)?,
                        status: r.get(4)?,
                        error: r.get(5)?,
                        finished_at: r.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        };
        let paused_runs = conn
            .prepare("SELECT id, coalesce(pause_reason, ?2) FROM runs WHERE project_id = ?1 AND status = 'paused'")?
            .query_map(params![project_id, t!("job.paused")], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(QueueView {
            reviews,
            pending: jobs("j.status = 'failed' AND r.status != 'cancelled'", "j.id")?,
            paused_runs,
            active: jobs(
                "j.status IN ('queued','running','waiting_external','blocked') AND r.status IN ('running','paused')",
                "j.status = 'running' DESC, j.id",
            )?,
            recent: jobs("j.status = 'succeeded'", "j.finished_at DESC, j.id DESC LIMIT 5")?,
            spent: conn.query_row(
                "SELECT coalesce(sum(amount), 0) FROM costs WHERE project_id = ?1 AND estimated = 0",
                [project_id],
                |r| r.get(0),
            )?,
        })
    }

    /// Run details of the project's latest run: each job, the model it ended on and why, time, cost.
    pub fn run_details(&self, project_id: i64) -> Result<Vec<JobDetail>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT j.id, coalesce(json_extract(j.payload_json, '$.label'), j.kind), j.status, j.model, j.route_json, j.error,
                    (julianday(j.finished_at) - julianday(j.started_at)) * 86400,
                    (SELECT coalesce(sum(amount), 0) FROM costs c WHERE c.job_id = j.id AND c.estimated = 0)
             FROM jobs j WHERE j.run_id = (SELECT max(id) FROM runs WHERE project_id = ?1) ORDER BY j.id",
        )?;
        let rows = stmt
            .query_map([project_id], |r| {
                let route: Option<String> = r.get(4)?;
                let log =
                    route.and_then(|s| serde_json::from_str::<crate::video::RouteLog>(&s).ok());
                Ok(JobDetail {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    status: r.get(2)?,
                    model: r.get(3)?,
                    why: log.as_ref().map(route_story).unwrap_or_default(),
                    error: r.get(5)?,
                    seconds: r.get(6)?,
                    cost: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_run(&self, run_id: i64) -> Result<Value> {
        let conn = self.conn();
        let (project_id, status, pause_reason, created_at, finished_at): (
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT project_id, status, pause_reason, created_at, finished_at FROM runs WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .context(t!("error.no_run"))?;
        let mut counts = serde_json::Map::new();
        let mut stmt =
            conn.prepare("SELECT status, count(*) FROM jobs WHERE run_id = ?1 GROUP BY status")?;
        for row in stmt.query_map([run_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (s, n) = row?;
            counts.insert(s, n.into());
        }
        Ok(
            json!({ "id": run_id, "project_id": project_id, "status": status, "pause_reason": pause_reason,
            "jobs": counts, "created_at": created_at, "finished_at": finished_at }),
        )
    }

    pub(crate) fn emit(&self, project_id: Option<i64>) {
        let event = StudioEvent::Changed { project_id };
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|tx| tx.send(event.clone()).is_ok());
    }

    pub(crate) fn wake(&self) {
        let _ = self.wake.0.try_send(());
    }
}

#[cfg(test)]
mod tests;

/// Adds plan items to a run; work already queued elsewhere is reused, not repeated.
/// Automatic reworks may spend this share of a run: of its budget, or without one, of what its
/// other jobs were estimated at.
pub const REWORK_SHARE: f64 = 0.3;

/// True when one more automatic rework costing `estimate` would go past the run's rework budget.
/// A run with nothing to measure against (no budget, free jobs) is not limited.
fn rework_budget_spent(tx: &Connection, run_id: i64, estimate: f64) -> Result<bool> {
    let (base, spent): (f64, f64) = tx.query_row(
        "SELECT coalesce((SELECT budget FROM runs WHERE id = ?1),
                         (SELECT coalesce(sum(json_extract(payload_json, '$.estimate')), 0) FROM jobs
                          WHERE run_id = ?1 AND json_extract(payload_json, '$.rework_of') IS NULL)),
                (SELECT coalesce(sum(c.amount), 0) FROM costs c JOIN jobs j ON j.id = c.job_id
                 WHERE c.run_id = ?1 AND c.estimated = 0
                   AND json_extract(j.payload_json, '$.rework_of') IS NOT NULL
                   AND coalesce(json_extract(j.payload_json, '$.manual'), 0) != 1)",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(base > 0.0 && spent + estimate > base * REWORK_SHARE)
}

fn insert_items(tx: &Connection, run_id: i64, project_id: i64, items: &[JobSpec]) -> Result<()> {
    let now = db::now();
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let key = item.idempotency_key();
        // The same work already queued or running elsewhere is reused, not repeated.
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM jobs WHERE idempotency_key = ?1
             AND status IN ('queued','running','waiting_external','blocked') LIMIT 1",
                [&key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            ids.push(id);
            continue;
        }
        let deps: Vec<i64> = item.deps.iter().map(|&d| ids[d]).collect();
        let mut payload = item.payload.clone();
        if !payload.is_object() {
            payload = json!({});
        }
        payload["label"] = json!(item.label);
        payload["estimate"] = json!(item.estimate);
        tx.execute(
        "INSERT INTO jobs (run_id, project_id, kind, lane, target_kind, target_id, priority, depends_on_json,
           idempotency_key, input_hash, payload_json, status, queued_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'queued', ?12)",
        params![
            run_id, project_id, item.kind, item.lane, item.target_kind, item.target_id, BATCH_PRIORITY,
            serde_json::to_string(&deps)?, key, item.input_hash, payload.to_string(), now
        ],
        )?;
        ids.push(tx.last_insert_rowid());
    }
    Ok(())
}

fn deps_done(conn: &Connection, deps: &[i64]) -> Result<bool> {
    for d in deps {
        let s: String =
            conn.query_row("SELECT status FROM jobs WHERE id = ?1", [d], |r| r.get(0))?;
        if s != "succeeded" && s != "skipped" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn set_job_status(conn: &Connection, id: i64, status: &str, note: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET status = ?1, finished_at = ?2 WHERE id = ?3",
        params![status, db::now(), id],
    )?;
    event(conn, id, status, note)
}

fn event(conn: &Connection, job_id: i64, event: &str, message: Option<&str>) -> Result<()> {
    conn.execute(
        "INSERT INTO job_events (job_id, event, message, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![job_id, event, message, db::now()],
    )?;
    Ok(())
}

/// Blocks jobs behind a failed upstream, unblocks them once it recovers, and closes the run
/// when nothing is left in flight.
fn refresh_run(conn: &Connection, run_id: i64) -> Result<()> {
    let jobs: Vec<(i64, String, String)> = conn
        .prepare("SELECT id, status, coalesce(depends_on_json, '[]') FROM jobs WHERE run_id = ?1 ORDER BY id")?
        .query_map([run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut status: HashMap<i64, String> = jobs.iter().map(|(i, s, _)| (*i, s.clone())).collect();
    // Ids ascend in dependency order, so one pass settles chains.
    for (id, s, deps) in &jobs {
        if s != "queued" && s != "blocked" {
            continue;
        }
        let deps: Vec<i64> = serde_json::from_str(deps)?;
        let mut bad = None;
        for d in deps {
            let ds = match status.get(&d) {
                Some(s) => s.clone(),
                None => {
                    conn.query_row("SELECT status FROM jobs WHERE id = ?1", [d], |r| r.get(0))?
                }
            };
            if matches!(ds.as_str(), "failed" | "blocked" | "cancelled") {
                bad = Some(d);
                break;
            }
        }
        let next = if bad.is_some() { "blocked" } else { "queued" };
        if next != s {
            conn.execute(
                "UPDATE jobs SET status = ?1, error = ?2 WHERE id = ?3",
                params![next, bad.map(|d| format!("上游任务 {d} 未完成")), id],
            )?;
            status.insert(*id, next.into());
        }
    }
    let live = status
        .values()
        .any(|s| matches!(s.as_str(), "queued" | "running" | "waiting_external"));
    if !live {
        let failed = status
            .values()
            .any(|s| matches!(s.as_str(), "failed" | "blocked"));
        conn.execute(
            "UPDATE runs SET status = ?1, finished_at = ?2 WHERE id = ?3 AND status = 'running'",
            params![
                if failed { "failed" } else { "succeeded" },
                db::now(),
                run_id
            ],
        )?;
    }
    Ok(())
}
