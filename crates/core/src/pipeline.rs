//! Pipeline templates: how one shot is produced, as a small node graph
//! (`node id → type + params + inputs [node, output]`). Built-ins live in
//! `templates/pipelines/*.json`; saved versions in the `pipelines` table win.
//!
//! The planner walks a shot's graph in dependency order and plans a node once everything
//! upstream is fresh. A node's params are part of its output's input hash, so editing a
//! template makes stale exactly the shots and outputs it touches.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::shots::Shot;
use crate::{Studio, db};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppliesTo {
    /// ShotClass keys; empty = fallback for any class.
    #[serde(default)]
    pub class: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
    /// input name → [source node id, output name]
    #[serde(default, rename = "in", skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, (String, String)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pipeline {
    pub key: String,
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub applies_to: AppliesTo,
    pub nodes: BTreeMap<String, Node>,
    /// Editor layout (M9); carried along untouched.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub ui: Value,
}

/// A node type: typed ports and the job kind that runs it.
pub struct NodeType {
    pub kind: &'static str,
    pub inputs: &'static [(&'static str, &'static str)],
    pub outputs: &'static [(&'static str, &'static str)],
    pub job: &'static str,
}

// shortcut: the steps that exist today; lipsync / first_last / inpaint join with the features
// behind them.
pub const NODE_TYPES: &[NodeType] = &[
    NodeType {
        kind: "keyframe",
        inputs: &[],
        outputs: &[("image", "image")],
        job: "frame.image",
    },
    NodeType {
        kind: "video",
        inputs: &[("first", "image")],
        outputs: &[("video", "video")],
        job: "video.shot",
    },
    NodeType {
        kind: "tts",
        inputs: &[],
        outputs: &[("audio", "audio")],
        job: "audio.tts",
    },
    // Performance reference: the keyframe's look, moved by the shot's performance video.
    NodeType {
        kind: "motion",
        inputs: &[("first", "image")],
        outputs: &[("video", "video")],
        job: "video.motion",
    },
    // Passes its input through once it passes QA (or a person approves it); reworks upstream.
    NodeType {
        kind: "qa_gate",
        inputs: &[("media", "any")],
        outputs: &[("passed", "any")],
        job: "qa.check",
    },
];

/// The generation slot a producing node writes.
pub fn slot_of(kind: &str) -> Option<&'static str> {
    match kind {
        "keyframe" => Some("first"),
        "video" | "motion" => Some("video"),
        "tts" => Some("dialogue"),
        _ => None,
    }
}

pub fn node_type(kind: &str) -> Option<&'static NodeType> {
    NODE_TYPES.iter().find(|t| t.kind == kind)
}

impl Pipeline {
    /// Checks types and wiring, and returns node ids in dependency order.
    pub fn validate(&self) -> Result<Vec<String>> {
        if self.key.trim().is_empty() {
            bail!(t!("pipeline.no_key"));
        }
        let mut kinds = HashSet::new();
        for (id, node) in &self.nodes {
            let t = node_type(&node.kind)
                .with_context(|| t!("pipeline.unknown_type", id = id, kind = node.kind))?;
            if node.kind != "qa_gate" && !kinds.insert(&node.kind) {
                bail!(t!("pipeline.duplicate_type", id = id, kind = node.kind));
            }
            for name in node.inputs.keys() {
                if !t.inputs.iter().any(|(n, _)| n == name) {
                    bail!(t!("pipeline.no_input", id = id, kind = t.kind, name = name));
                }
            }
            for (name, want) in t.inputs {
                let (src, out) = node
                    .inputs
                    .get(*name)
                    .with_context(|| t!("pipeline.unwired", id = id, name = name))?;
                let from = self
                    .nodes
                    .get(src)
                    .with_context(|| t!("pipeline.missing_node", id = id, src = src))?;
                let got = node_type(&from.kind)
                    .and_then(|t| t.outputs.iter().find(|(n, _)| n == out))
                    .with_context(|| t!("pipeline.no_output", id = id, src = src, out = out))?;
                if got.1 != *want && got.1 != "any" && *want != "any" {
                    bail!(t!(
                        "pipeline.type_mismatch",
                        id = id,
                        name = name,
                        want = want,
                        from = format!("{src}.{out}"),
                        got = got.1
                    ));
                }
            }
        }
        // Kahn's algorithm; anything left over sits on a cycle.
        let mut order = vec![];
        let mut left: Vec<&String> = self.nodes.keys().collect();
        while !left.is_empty() {
            let ready: Vec<&String> = left
                .iter()
                .copied()
                .filter(|id| {
                    self.nodes[*id]
                        .inputs
                        .values()
                        .all(|(src, _)| order.contains(src))
                })
                .collect();
            if ready.is_empty() {
                bail!(t!(
                    "pipeline.cycle",
                    nodes = left
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            left.retain(|id| !ready.contains(id));
            order.extend(ready.into_iter().cloned());
        }
        Ok(order)
    }

    /// The node of `kind`, if the template has one.
    pub fn node(&self, kind: &str) -> Option<(&String, &Node)> {
        self.nodes.iter().find(|(_, n)| n.kind == kind)
    }

    /// The producing node in front of a gate (following chained gates).
    pub fn producer(&self, id: &str) -> Option<&Node> {
        let node = self.nodes.get(id)?;
        if node.kind != "qa_gate" {
            return Some(node);
        }
        let (src, _) = node.inputs.get("media")?;
        self.producer(src)
    }

    /// Upstream node ids of `id`.
    pub fn upstream(&self, id: &str) -> Vec<&String> {
        self.nodes[id].inputs.values().map(|(src, _)| src).collect()
    }
}

fn builtin() -> &'static [Pipeline] {
    static B: OnceLock<Vec<Pipeline>> = OnceLock::new();
    B.get_or_init(|| {
        [
            include_str!("../templates/pipelines/default.json"),
            include_str!("../templates/pipelines/performance.json"),
        ]
        .iter()
        .map(|j| {
            let p: Pipeline = serde_json::from_str(j).expect("built-in pipeline");
            p.validate().expect("built-in pipeline is valid");
            p
        })
        .collect()
    })
}

impl Studio {
    /// Every template, newest saved version of each key over the built-in.
    pub fn pipelines(&self) -> Result<Vec<Pipeline>> {
        let mut all = builtin().to_vec();
        let saved: Vec<String> = self
            .conn()
            .prepare(
                "SELECT graph_json FROM pipelines p WHERE status = 'active'
                 AND version = (SELECT max(version) FROM pipelines q WHERE q.key = p.key AND q.status = 'active')
                 ORDER BY key",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for json in saved {
            let p: Pipeline = serde_json::from_str(&json)?;
            all.retain(|b| b.key != p.key);
            all.push(p);
        }
        Ok(all)
    }

    /// Validates and saves `p` as the next version of its key. Returns the version.
    pub fn save_pipeline(&self, mut p: Pipeline) -> Result<i64> {
        p.validate()?;
        let conn = self.conn();
        let next: i64 = conn.query_row(
            "SELECT coalesce(max(version), 0) + 1 FROM pipelines WHERE key = ?1",
            [&p.key],
            |r| r.get(0),
        )?;
        let builtin_version = builtin()
            .iter()
            .find(|b| b.key == p.key)
            .map_or(0, |b| b.version);
        p.version = next.max(builtin_version + 1);
        conn.execute(
            "INSERT INTO pipelines (key, version, graph_json, applies_to_json, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
            params![
                p.key,
                p.version,
                serde_json::to_string(&p)?,
                serde_json::to_string(&p.applies_to)?,
                db::now()
            ],
        )?;
        drop(conn);
        self.emit(None);
        Ok(p.version)
    }

    /// The shot's template: `pipeline_pin`, else one made for its class, else the fallback.
    pub fn pipeline_for(&self, shot: &Shot) -> Result<Pipeline> {
        let all = self.pipelines()?;
        // A shot with a performance video is produced by the performance-driven template unless pinned otherwise.
        let class = if shot.spec.mode == crate::compiler::spec::GenMode::motion_ref {
            "motion_ref".to_string()
        } else {
            crate::compiler::vocab::key_of(&shot.spec.class)
        };
        if let Some(pin) = &shot.pipeline_pin {
            return all
                .into_iter()
                .find(|p| &p.key == pin)
                .with_context(|| t!("pipeline.pin_missing", address = shot.address(), pin = pin));
        }
        let specific = all.iter().position(|p| p.applies_to.class.contains(&class));
        let fallback = all.iter().position(|p| p.applies_to.class.is_empty());
        let i = specific.or(fallback).context(t!("pipeline.none"))?;
        Ok(all[i].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(nodes: Value) -> Pipeline {
        serde_json::from_value(serde_json::json!({ "key": "t", "nodes": nodes })).unwrap()
    }

    #[test]
    fn validation() {
        assert_eq!(
            builtin()[0].validate().unwrap(),
            ["frame", "voice", "frame_qa", "video", "video_qa"]
        );
        let err = |nodes| graph(nodes).validate().unwrap_err().to_string();
        assert!(err(serde_json::json!({ "v": { "type": "video" } })).contains("not connected"));
        assert!(err(serde_json::json!({ "x": { "type": "blur" } })).contains("unknown type"));
        assert!(
            err(serde_json::json!({ "a": { "type": "tts" }, "v": { "type": "video", "in": { "first": ["a", "audio"] } } }))
                .contains("needs image")
        );
        assert!(
            err(serde_json::json!({ "v": { "type": "video", "in": { "first": ["v", "video"] } } }))
                .contains("needs image")
        );
    }
}
