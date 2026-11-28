//! Evaluation and core metrics: computed from products, the ledger and job timestamps — no separate
//! data pipeline. The Stats page, the `get_metrics` tool and `bench` share [`Metrics`].

use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

use crate::{Studio, db};

/// Milliseconds between two ISO timestamps, in SQL.
const MS: &str = "86400000.0 * (julianday({b}) - julianday({a}))";

fn span(a: &str, b: &str) -> String {
    MS.replace("{a}", a).replace("{b}", b)
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct TemplateStat {
    pub key: String,
    pub version: i64,
    pub shots: usize,
    pub usable: usize,
    pub usable_rate: f64,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Metrics {
    pub shots: usize,
    /// Usable rate: shots whose output was taken as first generated (QA or a person passed it, no
    /// rework, no manual redo, no fallback).
    pub usable: usize,
    pub usable_rate: f64,
    /// Rendered episodes that needed no person at all.
    pub episodes: usize,
    pub hands_free_episodes: usize,
    /// Actual spend (CNY) and rendered minutes; cost per minute = cost / minutes.
    pub cost: f64,
    pub minutes: f64,
    pub cost_per_minute: Option<f64>,
    /// Sum of committed plan estimates, for estimate deviation.
    pub estimate: f64,
    /// Generation time: wall clock from first start to last finish, and the time jobs spent queued,
    /// executing, and waiting on vendors.
    pub wall_ms: i64,
    pub queue_ms: i64,
    pub exec_ms: i64,
    pub external_ms: i64,
    /// Rework rate = qa_rework generations / all generations.
    pub generations: usize,
    pub reworks: usize,
    pub rework_rate: f64,
    /// Human interventions: user revisions + rejected reviews + manual regenerations.
    pub interventions: usize,
    /// Degraded rate over videos.
    pub degraded: usize,
    pub degraded_rate: f64,
    /// Usable rate per first-frame prompt template version, for A/B.
    pub by_template: Vec<TemplateStat>,
}

/// (passed QA, cost, latency ms) of one checked video.
type Outcome = (bool, f64, Option<f64>);

fn rate(a: usize, b: usize) -> f64 {
    if b == 0 { 0.0 } else { a as f64 / b as f64 }
}

impl Studio {
    pub fn metrics(&self, project_id: i64) -> Result<Metrics> {
        let conn = self.conn();
        let count = |sql: &str| -> Result<usize> {
            Ok(conn.query_row(sql, [project_id], |r| r.get::<_, i64>(0))? as usize)
        };
        let float = |sql: &str| -> Result<f64> {
            Ok(conn
                .query_row(sql, [project_id], |r| r.get::<_, Option<f64>>(0))?
                .unwrap_or(0.0))
        };
        const SHOTS: &str = "SELECT s.id FROM shots s JOIN scenes c ON c.id = s.scene_id JOIN episodes e ON e.id = c.episode_id WHERE e.project_id = ?1";
        // A shot is usable when it has a video and nothing about it needed a second try or a person.
        let usable_sql =
            "SELECT s.id FROM shots s JOIN scenes c ON c.id = s.scene_id JOIN episodes e ON e.id = c.episode_id
             WHERE e.project_id = ?1
             AND EXISTS (SELECT 1 FROM generations g WHERE g.owner_kind = 'shot' AND g.owner_id = s.id AND g.slot = 'video' AND g.selected = 1)
             AND NOT EXISTS (SELECT 1 FROM generations g WHERE g.owner_kind = 'shot' AND g.owner_id = s.id
                 AND g.slot IN ('first','video') AND g.reason IN ('qa_rework','manual','degraded'))
             AND NOT EXISTS (SELECT 1 FROM reviews r JOIN generations g ON g.id = r.generation_id
                 WHERE g.owner_kind = 'shot' AND g.owner_id = s.id AND r.status != 'approved')";
        let shots = count(&format!("SELECT count(*) FROM ({SHOTS})"))?;
        let usable = count(&format!("SELECT count(*) FROM ({usable_sql})"))?;
        let user_revisions = format!(
            "SELECT count(*) FROM revisions v WHERE v.actor = 'user' AND (
               (v.entity_kind = 'shot' AND v.entity_id IN ({SHOTS}))
               OR (v.entity_kind = 'scene' AND v.entity_id IN (SELECT c.id FROM scenes c JOIN episodes e ON e.id = c.episode_id WHERE e.project_id = ?1))
               OR (v.entity_kind = 'episode' AND v.entity_id IN (SELECT id FROM episodes WHERE project_id = ?1)))"
        );
        let interventions = count(&user_revisions)?
            + count(
                "SELECT count(*) FROM reviews r JOIN generations g ON g.id = r.generation_id WHERE g.project_id = ?1 AND r.status = 'rejected'",
            )?
            + count(
                "SELECT count(*) FROM generations WHERE project_id = ?1 AND reason = 'manual'",
            )?;
        // An episode is hands-free when it was rendered and every shot in it is usable.
        let episodes = count(
            "SELECT count(DISTINCT owner_id) FROM generations WHERE project_id = ?1 AND owner_kind = 'episode' AND slot = 'merged'",
        )?;
        let hands_free = count(&format!(
            "SELECT count(DISTINCT g.owner_id) FROM generations g WHERE g.project_id = ?1 AND g.owner_kind = 'episode' AND g.slot = 'merged'
             AND NOT EXISTS (SELECT 1 FROM shots s JOIN scenes c ON c.id = s.scene_id
                 WHERE c.episode_id = g.owner_id AND s.id NOT IN ({usable_sql}))"
        ))?;
        let cost = float("SELECT sum(amount) FROM costs WHERE project_id = ?1 AND estimated = 0")?;
        let minutes = float(
            "SELECT sum(duration_ms) / 60000.0 FROM generations WHERE project_id = ?1 AND slot = 'merged' AND selected = 1",
        )?;
        let estimate = float(
            "SELECT sum(json_extract(estimate_json, '$.total')) FROM plans WHERE project_id = ?1 AND status = 'committed'",
        )?;
        let times: (Option<f64>, Option<f64>, Option<f64>, Option<f64>) = conn.query_row(
            &format!(
                "SELECT {}, sum({}), sum({}), sum({}) FROM jobs WHERE project_id = ?1 AND started_at IS NOT NULL",
                span("min(started_at)", "max(finished_at)"),
                span("queued_at", "started_at"),
                span("started_at", "coalesce(finished_at, started_at)"),
                span("started_at", "coalesce(external_done_at, started_at)"),
            ),
            [project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let generations = count("SELECT count(*) FROM generations WHERE project_id = ?1")?;
        let reworks = count(
            "SELECT count(*) FROM generations WHERE project_id = ?1 AND reason = 'qa_rework'",
        )?;
        let videos =
            count("SELECT count(*) FROM generations WHERE project_id = ?1 AND slot = 'video'")?;
        let degraded = count(
            "SELECT count(*) FROM generations WHERE project_id = ?1 AND reason = 'degraded'",
        )?;

        let mut by_template = vec![];
        let mut stmt = conn.prepare(&format!(
            "SELECT g.template_key, g.template_version, count(*), sum(g.owner_id IN ({usable_sql}))
             FROM generations g WHERE g.project_id = ?1 AND g.owner_kind = 'shot' AND g.slot = 'first' AND g.selected = 1
             GROUP BY g.template_key, g.template_version ORDER BY g.template_key, g.template_version"
        ))?;
        for row in stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })? {
            let (key, version, n, ok) = row?;
            let (n, ok) = (n as usize, ok.unwrap_or(0) as usize);
            by_template.push(TemplateStat {
                key: key.unwrap_or_default(),
                version: version.unwrap_or(0),
                shots: n,
                usable: ok,
                usable_rate: rate(ok, n),
            });
        }
        let (wall, queue, run, external) = times;
        let external = external.unwrap_or(0.0) as i64;
        Ok(Metrics {
            shots,
            usable,
            usable_rate: rate(usable, shots),
            episodes,
            hands_free_episodes: hands_free,
            cost,
            minutes,
            cost_per_minute: (minutes > 0.0).then(|| cost / minutes),
            estimate,
            wall_ms: wall.unwrap_or(0.0) as i64,
            queue_ms: queue.unwrap_or(0.0) as i64,
            exec_ms: run.unwrap_or(0.0) as i64 - external,
            external_ms: external,
            generations,
            reworks,
            rework_rate: rate(reworks, generations),
            interventions,
            degraded,
            degraded_rate: rate(degraded, videos),
            by_template,
        })
    }

    /// Rebuilds `model_stats` from QA outcomes of videos: per model and shot class, how
    /// many were checked, how many passed, average cost and median latency. Routing's quality
    /// score reads it.
    pub fn refresh_model_stats(&self) -> Result<()> {
        // (model, shot spec, passed, cost, latency ms) for every checked video.
        let rows: Vec<(String, String, bool, f64, Option<f64>)> = {
            let conn = self.conn();
            let mut stmt = conn.prepare(&format!(
                "SELECT g.model, s.spec_json,
                   (SELECT verdict FROM qa_reports q WHERE q.generation_id = g.id ORDER BY q.id DESC LIMIT 1) = 'pass',
                   coalesce((SELECT sum(amount) FROM costs c WHERE c.job_id = g.job_id AND c.estimated = 0), 0),
                   (SELECT {} FROM jobs j WHERE j.id = g.job_id)
                 FROM generations g JOIN shots s ON s.id = g.owner_id
                 WHERE g.owner_kind = 'shot' AND g.slot = 'video' AND g.model IS NOT NULL AND g.reason != 'degraded'
                 AND EXISTS (SELECT 1 FROM qa_reports q WHERE q.generation_id = g.id)",
                span("j.started_at", "j.finished_at")
            ))?;
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut groups: std::collections::BTreeMap<(String, String), Vec<Outcome>> =
            Default::default();
        for (model, spec, pass, cost, ms) in rows {
            let spec: crate::compiler::spec::ShotSpec =
                serde_json::from_str(&spec).unwrap_or_default();
            let class = crate::compiler::vocab::key_of(&spec.class);
            groups
                .entry((model, class))
                .or_default()
                .push((pass, cost, ms));
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM model_stats", [])?;
        for ((model, class), v) in groups {
            let n = v.len();
            let pass = v.iter().filter(|x| x.0).count();
            let avg_cost = v.iter().map(|x| x.1).sum::<f64>() / n as f64;
            let mut lat: Vec<f64> = v.iter().filter_map(|x| x.2).collect();
            lat.sort_by(f64::total_cmp);
            let p50 = lat.get(lat.len() / 2).map(|m| *m as i64);
            tx.execute(
                "INSERT INTO model_stats (model, shot_class, n, pass, avg_cost, p50_latency_ms, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![model, class, n as i64, pass as i64, avg_cost, p50, db::now()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
