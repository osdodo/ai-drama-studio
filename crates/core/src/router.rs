//! Model routing: profiles from `data/models.toml` + `<root>/models.d/*.toml`, hard filter,
//! scoring, health and circuit breaking. Routing runs when a job is dispatched (late binding),
//! so queue depth and open breakers count at that moment.

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::model::{Account, Project};
use crate::providers::ProviderError;
use crate::{Studio, db};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Price {
    /// token (per million) | image | second
    pub unit: String,
    pub value: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    pub family: String,
    pub protocol: String,
    /// text | image | video
    pub capability: String,
    #[serde(default)]
    pub modes: Vec<String>,
    #[serde(default)]
    pub durations_s: Vec<u32>,
    #[serde(default)]
    pub aspects: Vec<String>,
    #[serde(default)]
    pub max_refs: usize,
    #[serde(default)]
    pub price: Price,
    #[serde(default)]
    pub quality_prior: HashMap<String, f64>,
    #[serde(default = "default_p50")]
    pub p50_s: f64,
}

fn default_p50() -> f64 {
    60.0
}

#[derive(Deserialize)]
struct ProfileFile {
    #[serde(default)]
    model: Vec<ModelProfile>,
}

fn builtin() -> &'static [ModelProfile] {
    static B: OnceLock<Vec<ModelProfile>> = OnceLock::new();
    B.get_or_init(|| {
        toml::from_str::<ProfileFile>(include_str!("../data/models.toml"))
            .expect("data/models.toml")
            .model
    })
}

/// What a job needs from a model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Need {
    pub capability: String,
    pub mode: String,
    pub duration_ms: u32,
    pub aspect: String,
    /// ShotClass key, for the quality prior.
    pub class: String,
    pub refs: usize,
    /// `shots.model_pin`
    pub pin: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub account_id: i64,
    pub model: String,
    /// Duration to ask for: the smallest offered that covers the shot; the result is trimmed.
    pub duration_s: u32,
    /// Nearest offered aspect; the result is scaled or cropped to the project's.
    pub aspect: String,
    pub cost: f64,
    pub quality: f64,
    pub wait_s: f64,
    pub health: f64,
    pub score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rejected {
    pub account_id: i64,
    pub model: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Ranking {
    /// Best first.
    pub ranked: Vec<Candidate>,
    pub rejected: Vec<Rejected>,
}

/// (quality, cost, wait) weights for the policy's `route` preset.
fn weights(project: &Project) -> (f64, f64, f64) {
    match project.policy["route"].as_str() {
        Some("quality") => (0.7, 0.1, 0.2),
        Some("cheap") => (0.3, 0.5, 0.2),
        _ => (0.5, 0.25, 0.25),
    }
}

fn ratio(aspect: &str) -> f64 {
    aspect
        .split_once(':')
        .and_then(|(w, h)| Some(w.parse::<f64>().ok()? / h.parse::<f64>().ok()?))
        .unwrap_or(1.0)
}

pub fn nearest_aspect<'a>(want: &str, offered: &'a [String]) -> Option<&'a String> {
    let r = ratio(want).ln();
    offered.iter().min_by(|a, b| {
        (ratio(a).ln() - r)
            .abs()
            .total_cmp(&(ratio(b).ln() - r).abs())
    })
}

/// Smallest offered duration that covers `ms`.
pub fn round_up_duration(ms: u32, offered: &[u32]) -> Option<u32> {
    offered.iter().copied().filter(|s| s * 1000 >= ms).min()
}

/// Error kinds that count against an account's health.
const OUTAGE: &str = "('unavailable','timeout')";

impl Studio {
    /// Built-in profiles overridden and extended by `<root>/models.d/*.toml` (read each call, so
    /// edits apply without a restart). A broken user file is logged and skipped.
    pub fn models(&self) -> Vec<ModelProfile> {
        let mut all = builtin().to_vec();
        let Ok(dir) = std::fs::read_dir(self.root().join("models.d")) else {
            return all;
        };
        let mut files: Vec<_> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "toml"))
            .collect();
        files.sort();
        for path in files {
            let parsed = std::fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|t| Ok(toml::from_str::<ProfileFile>(&t)?));
            match parsed {
                Ok(f) => {
                    for m in f.model {
                        all.retain(|b| b.id != m.id);
                        all.push(m);
                    }
                }
                Err(e) => log::warn!("skipping {}: {e:#}", path.display()),
            }
        }
        all
    }

    /// Profile for a model an account serves. Mock models may add a fault suffix
    /// (`mock-video-fail`) and still use the base profile.
    pub fn profile(&self, protocol: &str, model: &str) -> Option<ModelProfile> {
        let all = self.models();
        all.iter()
            .find(|p| p.id == model && p.protocol == protocol)
            .cloned()
            // A speech service speaks with whatever model it names; nothing to look up.
            .or_else(|| {
                crate::model::SPEECH_PROTOCOLS
                    .contains(&protocol)
                    .then(|| ModelProfile {
                        id: model.to_string(),
                        family: "openai".into(),
                        protocol: protocol.into(),
                        capability: "tts".into(),
                        modes: vec![],
                        durations_s: vec![],
                        aspects: vec![],
                        max_refs: 0,
                        price: Price {
                            unit: "char".into(),
                            value: 0.0,
                        },
                        quality_prior: HashMap::new(),
                        p50_s: 5.0,
                    })
            })
            .or_else(|| {
                (protocol == "mock").then(|| {
                    all.iter()
                        .filter(|p| {
                            p.protocol == "mock" && model.starts_with(&format!("{}-", p.id))
                        })
                        .max_by_key(|p| p.id.len())
                        .cloned()
                })?
            })
    }

    /// Price of `units` of `unit` on `model`; 0 when the profile has no matching price.
    pub fn price(&self, model: &str, unit: &str, units: f64) -> f64 {
        let Some(p) = self.models().into_iter().find(|p| p.id == model) else {
            return 0.0;
        };
        match (p.price.unit.as_str(), unit) {
            ("token", "token") => units * p.price.value / 1e6,
            (a, b) if a == b => units * p.price.value,
            _ => 0.0,
        }
    }

    /// Ranks every enabled account × model that can serve `need`.
    pub fn route(&self, project: &Project, need: &Need) -> Result<Ranking> {
        let mut out = Ranking::default();
        let allow: Option<Vec<String>> = project.policy["allow_models"].as_array().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        });
        let mut ranked = vec![];
        for account in self.list_accounts()?.into_iter().filter(|a| a.enabled) {
            for model in &account.models {
                let Some(p) = self.profile(&account.protocol, model) else {
                    continue;
                };
                if p.capability != need.capability {
                    continue;
                }
                let reject = |reason: String| Rejected {
                    account_id: account.id,
                    model: model.clone(),
                    reason,
                };
                match self.filter(&account, model, &p, need, allow.as_deref())? {
                    Err(reason) => out.rejected.push(reject(reason)),
                    Ok((duration_s, aspect, health)) => ranked
                        .push(self.measure(&account, model, &p, need, duration_s, aspect, health)?),
                }
            }
        }
        let (wq, wc, wt) = weights(project);
        let cost_max = ranked
            .iter()
            .map(|c: &Candidate| c.cost)
            .fold(0.0, f64::max)
            .max(1e-9);
        let wait_max = ranked
            .iter()
            .map(|c| c.wait_s)
            .fold(0.0, f64::max)
            .max(1e-9);
        for c in &mut ranked {
            c.score = wq * c.quality - wc * c.cost / cost_max - wt * c.wait_s / wait_max - c.health;
        }
        // Stable: equal scores keep account and model order.
        ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
        out.ranked = ranked;
        Ok(out)
    }

    /// Hard filter. Ok((duration_s, aspect, health_penalty)) or the reason it was dropped.
    #[allow(clippy::type_complexity)]
    fn filter(
        &self,
        account: &Account,
        model: &str,
        p: &ModelProfile,
        need: &Need,
        allow: Option<&[String]>,
    ) -> Result<std::result::Result<(u32, String, f64), String>> {
        if need.pin.as_ref().is_some_and(|pin| pin != model) {
            return Ok(Err(t!("route.reject_pinned").into()));
        }
        if allow.is_some_and(|a| !a.iter().any(|m| m == model)) {
            return Ok(Err(t!("route.reject_not_allowed").into()));
        }
        // Video-only checks; other capabilities have no modes, durations or aspects.
        let (duration_s, aspect) = if need.capability != "video" && need.capability != "remake" {
            (0, String::new())
        } else {
            match self.video_fit(p, need) {
                Ok(fit) => fit,
                Err(reason) => return Ok(Err(reason)),
            }
        };
        let conn = self.conn();
        let today = format!("{}T00:00:00Z", &db::now()[..10]);
        let banned: Option<String> = conn
            .query_row(
                "SELECT error_kind FROM provider_calls WHERE account_id = ?1 AND created_at >= ?2
                 AND error_kind IN ('quota_exhausted','auth') ORDER BY id DESC LIMIT 1",
                params![account.id, today],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(kind) = banned {
            return Ok(Err(t!("route.reject_disabled_today", kind = kind).into()));
        }
        let since = (chrono::Utc::now() - chrono::Duration::minutes(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let (n, bad): (i64, i64) = conn.query_row(
            &format!(
                "SELECT count(*), coalesce(sum(error_kind IN {OUTAGE}), 0) FROM provider_calls
                 WHERE account_id = ?1 AND created_at >= ?2"
            ),
            params![account.id, since],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // Breaker: over half of at least 3 recent calls failed. It closes again (half-open) once
        // those calls age out of the 5-minute window.
        if n >= 3 && bad * 2 > n {
            return Ok(Err(t!("route.reject_breaker", n = n, bad = bad).into()));
        }
        let health = if n == 0 {
            0.0
        } else {
            0.5 * bad as f64 / n as f64
        };
        Ok(Ok((duration_s, aspect, health)))
    }

    fn video_fit(
        &self,
        p: &ModelProfile,
        need: &Need,
    ) -> std::result::Result<(u32, String), String> {
        if !p.modes.contains(&need.mode) {
            return Err(t!("route.reject_mode", mode = need.mode).into());
        }
        if p.max_refs < need.refs {
            return Err(t!("route.reject_refs", n = p.max_refs).into());
        }
        // Character-swap models take any length up to their limit and bill the seconds they output.
        let duration_s = if need.capability == "remake" {
            let max = p.durations_s.iter().copied().max().unwrap_or(0);
            if need.duration_ms > max * 1000 {
                return Err(t!("route.reject_ref_video", n = max).into());
            }
            need.duration_ms.div_ceil(1000)
        } else {
            round_up_duration(need.duration_ms, &p.durations_s).ok_or_else(|| {
                t!(
                    "route.reject_duration",
                    n = format!("{:.1}", need.duration_ms as f64 / 1000.0)
                )
                .to_string()
            })?
        };
        let aspect = nearest_aspect(&need.aspect, &p.aspects)
            .ok_or_else(|| t!("route.reject_aspect").to_string())?;
        Ok((duration_s, aspect.clone()))
    }

    #[allow(clippy::too_many_arguments)]
    fn measure(
        &self,
        account: &Account,
        model: &str,
        p: &ModelProfile,
        need: &Need,
        duration_s: u32,
        aspect: String,
        health: f64,
    ) -> Result<Candidate> {
        let conn = self.conn();
        let (n, pass, p50_ms): (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT n, pass, p50_latency_ms FROM model_stats WHERE model = ?1 AND shot_class = ?2",
                params![model, need.class],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .unwrap_or((0, 0, None));
        let prior = p.quality_prior.get(&need.class).copied().unwrap_or(0.5);
        const K: f64 = 5.0;
        let quality = (pass as f64 + K * prior) / (n as f64 + K);
        let p50 = p50_ms.map_or(p.p50_s, |ms| ms as f64 / 1000.0);
        let cost = match p.price.unit.as_str() {
            "second" => p.price.value * duration_s as f64,
            _ => p.price.value,
        };
        let inflight: i64 = conn.query_row(
            "SELECT count(*) FROM jobs WHERE account_id = ?1 AND status IN ('running','waiting_external')",
            [account.id],
            |r| r.get(0),
        )?;
        Ok(Candidate {
            account_id: account.id,
            model: model.to_string(),
            duration_s,
            aspect,
            cost,
            quality,
            wait_s: inflight as f64 / account.max_concurrency.max(1) as f64 * p50,
            health,
            score: 0.0,
        })
    }

    /// Ledger of paid calls, for breakers and daily bans.
    pub(crate) fn record_call(
        &self,
        account_id: i64,
        model: &str,
        err: Option<&ProviderError>,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO provider_calls (account_id, model, error_kind, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![account_id, model, err.map(ProviderError::kind), db::now()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(round_up_duration(4000, &[5, 10]), Some(5));
        assert_eq!(round_up_duration(5000, &[10, 5]), Some(5));
        assert_eq!(round_up_duration(11000, &[5, 10]), None);
        let offered = vec!["16:9".to_string(), "9:16".to_string()];
        assert_eq!(nearest_aspect("3:4", &offered).unwrap(), "9:16");
        assert_eq!(nearest_aspect("4:3", &offered).unwrap(), "16:9");
    }

    #[test]
    fn user_profiles_override_builtin() {
        let root = crate::testutil::temp_root("models");
        let s = Studio::open_ephemeral(&root).unwrap();
        assert!(s.profile("mock", "mock-video-fail").is_some());
        assert!(s.profile("openai_video", "mock-video").is_none());
        std::fs::create_dir_all(root.join("models.d")).unwrap();
        std::fs::write(
            root.join("models.d/mine.toml"),
            "[[model]]\nid = \"sora-2\"\nfamily = \"sora\"\nprotocol = \"openai_video\"\ncapability = \"video\"\nprice = { unit = \"second\", value = 0.5 }\n",
        )
        .unwrap();
        assert_eq!(s.price("sora-2", "second", 8.0), 4.0);
        assert_eq!(s.price("sora-2", "image", 1.0), 0.0);
        std::fs::remove_dir_all(root).ok();
    }
}
