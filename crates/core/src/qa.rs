//! QA and rework. A `qa_gate` pipeline node checks the media in front of it: cheap ffmpeg checks
//! first, then a vision model. `data/qa_rules.toml` turns issues into rework (a new version of the
//! same output, `reason = qa_rework`) until a rule's attempts run out; then a person decides in
//! "needs attention". Nothing downstream of a gate runs until the gate passes or a person approves.
//! Automatic reworks share a per-run budget (`engine::REWORK_SHARE`); past it they go to "needs attention".

use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agents::{render, structured_with_images, tokens};
use crate::engine::ClaimedJob;
use crate::generations::Generation;
use crate::model::Project;
use crate::providers::ChatMessage;
use crate::{Studio, db, media};

const TPL: &str = include_str!("../prompts/qa.check/generic.en.v1.md");

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QaIssue {
    /// anatomy | artifact | character_consistency | spec_adherence | continuity | motion | sync | audio
    pub check: String,
    /// low | medium | high
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[f32; 4]>,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QaReport {
    /// pass | fail | review
    pub verdict: String,
    #[serde(default)]
    pub score: f32,
    #[serde(default)]
    pub issues: Vec<QaIssue>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Rule {
    pub check: String,
    pub media: String,
    pub min_severity: String,
    pub actions: Vec<String>,
    pub max_attempts: u32,
}

#[derive(Deserialize)]
struct RuleFile {
    rule: Vec<Rule>,
}

pub fn rules() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        toml::from_str::<RuleFile>(include_str!("../data/qa_rules.toml"))
            .expect("data/qa_rules.toml")
            .rule
    })
}

fn level(severity: &str) -> i32 {
    match severity {
        "high" => 2,
        "medium" => 1,
        _ => 0,
    }
}

/// The first rule an issue trips, under the project's strictness (`policy.qa`).
pub fn tripped<'a>(issues: &[QaIssue], media: &str, strictness: &str) -> Option<&'a Rule> {
    let shift = match strictness {
        "lenient" => 2, // only high counts
        "strict" => -1,
        _ => 0,
    };
    rules().iter().find(|r| {
        let min = if shift == 2 {
            2
        } else {
            level(&r.min_severity) + shift
        };
        (r.media == "*" || r.media == media)
            && issues
                .iter()
                .any(|i| i.check == r.check && level(&i.severity) >= min)
    })
}

/// What a gate in front of one generation says now.
#[derive(Clone, Debug, PartialEq)]
pub enum Gate {
    Passed,
    /// No report yet: run `qa.check`.
    Unchecked,
    /// Redo the upstream output with this action; `manual` when a person rejected it.
    Rework {
        action: String,
        attempt: i64,
        manual: bool,
    },
    /// Waiting for a person.
    Review,
}

fn strictness(project: &Project) -> &str {
    project.policy["qa"].as_str().unwrap_or("standard")
}

#[derive(Clone, Debug, Serialize)]
pub struct ReviewView {
    pub id: i64,
    pub generation_id: i64,
    pub owner_kind: String,
    pub owner_id: i64,
    pub slot: String,
    /// Shot address and slot, e.g. `S01-02` first frame
    pub label: String,
    pub note: String,
    pub file: Option<String>,
}

impl Studio {
    /// Automatic reworks already made for this output and these inputs.
    fn rework_count(&self, g: &Generation) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT count(*) FROM generations WHERE owner_kind = ?1 AND owner_id = ?2 AND slot = ?3
             AND input_hash = ?4 AND reason = 'qa_rework'",
            params![g.owner_kind, g.owner_id, g.slot, g.input_hash],
            |r| r.get(0),
        )?)
    }

    pub fn gate(&self, project: &Project, g: &Generation) -> Result<Gate> {
        let off = strictness(project) == "off";
        let review: Option<(String, String)> = self
            .conn()
            .query_row(
                "SELECT status, coalesce(reason_tags, '') FROM reviews WHERE generation_id = ?1 ORDER BY id DESC LIMIT 1",
                [g.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        // With QA off only a person's rejection (e.g. a manual box redraw) still holds the output back.
        match review.as_ref().map(|(s, t)| (s.as_str(), t)) {
            _ if off && !matches!(&review, Some((s, _)) if s == "rejected") => {
                return Ok(Gate::Passed);
            }
            Some(("approved", _)) => return Ok(Gate::Passed),
            Some(("pending", _)) => return Ok(Gate::Review),
            Some((_, tags)) => {
                let asked = if tags.split(',').any(|t| t == "inpaint") {
                    "inpaint"
                } else {
                    "regenerate"
                };
                return Ok(Gate::Rework {
                    action: self.feasible(g, asked)?,
                    attempt: self.rework_count(g)? + 1,
                    manual: true,
                });
            }
            None => {}
        }
        let reports: Vec<(String, String)> = self
            .conn()
            .prepare("SELECT verdict, coalesce(issues_json, '[]') FROM qa_reports WHERE generation_id = ?1")?
            .query_map([g.id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if reports.is_empty() {
            return Ok(Gate::Unchecked);
        }
        let mut issues: Vec<QaIssue> = vec![];
        for (_, json) in &reports {
            issues.extend(serde_json::from_str::<Vec<QaIssue>>(json).unwrap_or_default());
        }
        let Some(rule) = tripped(&issues, &g.media, strictness(project)) else {
            return Ok(Gate::Passed);
        };
        let done = self.rework_count(g)?;
        let action =
            rule.actions[(done as usize).min(rule.actions.len().saturating_sub(1))].clone();
        if action == "review" || done >= rule.max_attempts as i64 {
            // qa.check filed the review in the same transaction as the report.
            return Ok(Gate::Review);
        }
        Ok(Gate::Rework {
            action: self.feasible(g, &action)?,
            attempt: done + 1,
            manual: false,
        })
    }

    /// Inpainting needs a picture with a flagged region; anything else is regenerated whole.
    fn feasible(&self, g: &Generation, action: &str) -> Result<String> {
        let ok = action != "inpaint"
            || (g.media == "image" && self.qa_issues(g.id)?.iter().any(|i| i.region.is_some()));
        Ok(if ok { action } else { "regenerate" }.to_string())
    }

    /// Every issue QA found on one version, deterministic and vision.
    pub fn qa_issues(&self, generation_id: i64) -> Result<Vec<QaIssue>> {
        let rows: Vec<String> = self
            .conn()
            .prepare("SELECT coalesce(issues_json, '[]') FROM qa_reports WHERE generation_id = ?1 ORDER BY id")?
            .query_map([generation_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows
            .iter()
            .flat_map(|j| serde_json::from_str::<Vec<QaIssue>>(j).unwrap_or_default())
            .collect())
    }

    pub fn list_reviews(&self, project_id: i64) -> Result<Vec<ReviewView>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT r.id, g.id, g.owner_kind, g.owner_id, g.slot, coalesce(r.note, ''), g.file
             FROM reviews r JOIN generations g ON g.id = r.generation_id
             WHERE g.project_id = ?1 AND r.status = 'pending' ORDER BY r.id",
        )?;
        let rows = stmt
            .query_map([project_id], |r| {
                Ok(ReviewView {
                    id: r.get(0)?,
                    generation_id: r.get(1)?,
                    owner_kind: r.get(2)?,
                    owner_id: r.get(3)?,
                    slot: r.get(4)?,
                    label: String::new(),
                    note: r.get(5)?,
                    file: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<ReviewView>>>()?;
        drop(stmt);
        drop(conn);
        let mut rows = rows;
        for r in &mut rows {
            let what: String = match r.slot.as_str() {
                "first" => t!("node.keyframe").into(),
                "video" => t!("node.video").into(),
                "dialogue" => t!("node.tts").into(),
                other => other.into(),
            };
            r.label = match r.owner_kind.as_str() {
                "shot" => format!("{} {what}", self.get_shot(r.owner_id)?.address()),
                _ => what.to_string(),
            };
        }
        Ok(rows)
    }

    /// Manual box redraw: a person boxes part of a first frame (`[x, y, w, h]`, 0–1 of the picture);
    /// the run button then redraws only that box, like an inpaint rejection.
    pub fn request_inpaint(&self, generation_id: i64, region: [f32; 4], note: &str) -> Result<()> {
        let g = self.get_generation(generation_id)?;
        if g.media != "image" {
            bail!(t!("error.inpaint_images_only"));
        }
        let [x, y, w, h] = region;
        if !region.iter().all(|v| v.is_finite())
            || x < 0.
            || y < 0.
            || w < 0.02
            || h < 0.02
            || x + w > 1.001
            || y + h > 1.001
        {
            bail!(t!("error.bad_box"));
        }
        let note: String = match note.trim() {
            "" => t!("qa.box_redraw").into(),
            n => n.into(),
        };
        let issues = vec![QaIssue {
            check: "artifact".into(),
            severity: "high".into(),
            region: Some(region),
            note: note.clone(),
            ..Default::default()
        }];
        let now = db::now();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO qa_reports (generation_id, stage, verdict, score, issues_json, model, created_at)
             VALUES (?1, 'manual', 'fail', 0, ?2, NULL, ?3)",
            params![g.id, serde_json::to_string(&issues)?, now],
        )?;
        // A pending review of this version is answered by the box.
        tx.execute(
            "UPDATE reviews SET status = 'rejected', reason_tags = 'inpaint', resolved_at = ?1
             WHERE generation_id = ?2 AND status = 'pending'",
            params![now, g.id],
        )?;
        if tx.changes() == 0 {
            tx.execute(
                "INSERT INTO reviews (generation_id, status, reason_tags, note, created_at, resolved_at)
                 VALUES (?1, 'rejected', 'inpaint', ?2, ?3, ?3)",
                params![g.id, note, now],
            )?;
        }
        tx.commit()?;
        drop(conn);
        self.emit(Some(g.project_id));
        Ok(())
    }

    /// Use this (`approve`) or reject with reason tags (`Check` names). A rejection makes the run
    /// button regenerate it.
    pub fn resolve_review(
        &self,
        review_id: i64,
        approve: bool,
        tags: &[String],
        note: Option<&str>,
    ) -> Result<()> {
        if !approve && tags.is_empty() {
            bail!(t!("error.reject_reason"));
        }
        let n = self.conn().execute(
            "UPDATE reviews SET status = ?1, reason_tags = ?2, note = coalesce(?3, note), resolved_at = ?4
             WHERE id = ?5 AND status = 'pending'",
            params![
                if approve { "approved" } else { "rejected" },
                (!tags.is_empty()).then(|| tags.join(",")),
                note,
                db::now(),
                review_id
            ],
        )?;
        if n == 0 {
            bail!(t!("error.no_review"));
        }
        self.emit(None);
        Ok(())
    }
}

/// `qa.check` on one generation.
pub fn execute(studio: &Studio, job: &ClaimedJob) -> Result<()> {
    let g = studio.get_generation(job.target_id)?;
    let project = studio.get_project(g.project_id)?;
    let file = studio.media_path(&g)?;
    let shot = (g.owner_kind == "shot")
        .then(|| studio.get_shot(g.owner_id))
        .transpose()?;

    // 1. Deterministic checks: free, and a broken file never reaches the paid model.
    let mut issues = vec![];
    match g.media.as_str() {
        "image" => {
            if image::open(&file).is_err() {
                issues.push(QaIssue {
                    check: "artifact".into(),
                    severity: "high".into(),
                    note: t!("qa.bad_image").into(),
                    ..Default::default()
                });
            }
        }
        "video" => {
            let ms = media::duration_ms(&file).unwrap_or(0);
            if ms == 0 {
                issues.push(QaIssue {
                    check: "artifact".into(),
                    severity: "high".into(),
                    note: t!("qa.bad_video").into(),
                    ..Default::default()
                });
            } else if media::frozen(&file, ms * 9 / 10)? {
                issues.push(QaIssue {
                    check: "motion".into(),
                    severity: "medium".into(),
                    note: t!("qa.frozen").into(),
                    ..Default::default()
                });
            }
        }
        "audio" => {
            let (mean, max) = media::volume(&file)?;
            if max >= -0.1 {
                issues.push(QaIssue {
                    check: "audio".into(),
                    severity: "medium".into(),
                    note: t!("qa.clipping", db = max).into(),
                    ..Default::default()
                });
            } else if mean < -50.0 {
                issues.push(QaIssue {
                    check: "audio".into(),
                    severity: "medium".into(),
                    note: t!("qa.silent", db = mean).into(),
                    ..Default::default()
                });
            }
        }
        _ => {}
    }
    let (stage, report, costs, model) = if !issues.is_empty() || g.media == "audio" {
        let verdict = if issues.is_empty() { "pass" } else { "fail" };
        let r = QaReport {
            verdict: verdict.into(),
            score: if issues.is_empty() { 1.0 } else { 0.0 },
            issues,
        };
        ("deterministic", r, vec![], None)
    } else {
        // 2. Vision model: the image itself or a contact sheet, plus the cast's reference sheets.
        let shown = if g.media == "video" {
            let pdir = studio.project_dir(&project);
            let sheet = pdir.join(format!("qa/{}_sheet.jpg", g.id));
            std::fs::create_dir_all(sheet.parent().context("bad path")?)?;
            media::contact_sheet(&file, &sheet)?;
            sheet
        } else {
            file.clone()
        };
        let mut images = vec![shown];
        let mut names = vec![];
        let (spec, what) = match &shot {
            Some(shot) => {
                for b in &shot.spec.blocking {
                    if let Ok(a) = studio.get_asset("character", b.character_id)
                        && let Some(r) =
                            studio.selected_generation("character", a.id, "ref_sheet")?
                    {
                        images.push(studio.media_path(&r)?);
                        names.push(format!("image {}: {}", images.len(), a.name));
                    }
                }
                let spec = match g.slot.as_str() {
                    "video" => studio
                        .compile_video(shot)?
                        .map(|c| c.prompt)
                        .unwrap_or_default(),
                    _ => studio.compile_frame(shot)?.prompt,
                };
                let what = if g.media == "video" {
                    "a contact sheet of the video, one frame per second"
                } else {
                    "the first frame"
                };
                (spec, what)
            }
            None => (String::new(), "the image"),
        };
        let world = studio
            .confirmed_step(project.id, "design")?
            .map(|d| {
                format!(
                    "{} · {}",
                    d.output["world"]["era"].as_str().unwrap_or(""),
                    d.output["world"]["setting"].as_str().unwrap_or("")
                )
            })
            .unwrap_or_default();
        let tc = studio.text_client("agent.qa")?;
        let schema = serde_json::to_string_pretty(&schemars::schema_for!(QaReport))?;
        let prompt = render(
            TPL,
            &[
                ("what", what),
                (
                    "refs",
                    &if names.is_empty() {
                        "none".into()
                    } else {
                        names.join("; ")
                    },
                ),
                ("spec", &spec),
                ("world", &world),
                ("schema", &schema),
            ],
        )?;
        let (r, usages): (QaReport, _) =
            structured_with_images(&tc, "qa", vec![ChatMessage::user(prompt)], &images)?;
        ("vlm", r, tokens(&tc, &usages), Some(tc.model.clone()))
    };

    // Escalate now if this report leaves nothing to retry, so the gate finds the review.
    let tripped = tripped(&report.issues, &g.media, strictness(&project));
    let done = studio.rework_count(&g)?;
    let escalate = report.verdict == "review"
        || tripped.is_some_and(|r| {
            let action = &r.actions[(done as usize).min(r.actions.len().saturating_sub(1))];
            action == "review" || done >= r.max_attempts as i64
        });
    let note = report
        .issues
        .iter()
        .map(|i| format!("{}（{}）：{}", i.check, i.severity, i.note))
        .collect::<Vec<_>>()
        .join("；");
    let committed = studio.commit_job(job, costs, |tx| {
        tx.execute(
            "INSERT INTO qa_reports (generation_id, stage, verdict, score, issues_json, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![g.id, stage, report.verdict, report.score, serde_json::to_string(&report.issues)?, model, db::now()],
        )?;
        if escalate {
            let why = if done > 0 { t!("qa.still_failing", n = done, note = note).into() } else { note.clone() };
            tx.execute(
                "INSERT INTO reviews (generation_id, status, note, created_at) VALUES (?1, 'pending', ?2, ?3)",
                params![g.id, why, db::now()],
            )?;
        }
        Ok(json!({ "verdict": report.verdict, "issues": report.issues.len(), "review": escalate }))
    });
    // Routing learns from every verdict.
    if committed.is_ok()
        && g.slot == "video"
        && let Err(e) = studio.refresh_model_stats()
    {
        log::warn!("model_stats refresh failed: {e:#}");
    }
    committed
}

/// (parent generation, reason, attempt) of a rework job, from its payload.
pub(crate) fn lineage(payload: &Value) -> Option<(i64, &'static str, i64)> {
    let parent = payload["rework_of"].as_i64()?;
    let why = if payload["manual"].as_bool() == Some(true) {
        "manual"
    } else {
        "qa_rework"
    };
    Some((parent, why, payload["attempt"].as_i64().unwrap_or(1)))
}

/// Shared by the planner: JSON payload for a rework of `g`.
pub(crate) fn rework_payload(g: &Generation, action: &str, attempt: i64, manual: bool) -> Value {
    let mut p =
        json!({ "rework_of": g.id, "attempt": attempt, "action": action, "manual": manual });
    if action == "switch_model"
        && let Some(m) = &g.model
    {
        p["avoid_model"] = json!(m);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_strictness() {
        let issue = |check: &str, severity: &str| QaIssue {
            check: check.into(),
            severity: severity.into(),
            ..Default::default()
        };
        assert!(tripped(&[issue("anatomy", "medium")], "image", "standard").is_none());
        assert!(tripped(&[issue("anatomy", "medium")], "image", "strict").is_some());
        assert_eq!(
            tripped(&[issue("anatomy", "high")], "video", "standard")
                .unwrap()
                .max_attempts,
            2
        );
        assert!(tripped(&[issue("artifact", "medium")], "image", "lenient").is_none());
        assert_eq!(
            tripped(&[issue("motion", "medium")], "video", "standard")
                .unwrap()
                .actions,
            ["switch_model"]
        );
    }
}
