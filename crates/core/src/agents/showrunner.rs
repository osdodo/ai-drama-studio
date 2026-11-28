//! Showrunner: the one agent people talk to. It only acts through the tool
//! registry, bound to the project, so ids from another project are refused there. Running a
//! plan (`commit_plan`) and anything destructive stop the loop at an approval card; the person
//! allows or denies it in the GUI and the conversation carries on.
//
// Context: before every model call, once the history passes `HISTORY_BUDGET`, older rows (even
// earlier steps of the current turn) are folded into a stored summary; old tool results are cut short.
//
// shortcut: no streaming; add it when replies get slow to appear.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agents::render;
use crate::providers::{ChatMessage, ChatRequest, ToolCall};
use crate::tools::{self, Caller, Origin, Risk};
use crate::{Studio, db};

const TPL: &str = include_str!("../../prompts/agent.showrunner/generic.en.v1.md");
/// Model calls per user message before the agent stops and says so.
const MAX_STEPS: usize = 24;
/// Bytes of history sent per call before older turns are summarised (~15k tokens).
const HISTORY_BUDGET: usize = 48_000;
/// Tool results from earlier user turns are cut to this many chars; the model already used them.
const OLD_TOOL_CHARS: usize = 2_000;
const SUMMARY_PROMPT: &str = "Compress the assistant conversation below into a summary the assistant can work from. Keep: the user's goals and preferences, changes made (shot addresses, fields, version numbers), the IDs involved, unfinished work and open questions. Do not invent anything, skip pleasantries, and list it as bullet points.";

/// `agent_messages.content_json`
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Stored {
    message: ChatMessage,
    #[serde(default)]
    meta: Value,
}

/// One entry of the conversation as the GUI shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum ChatItem {
    User(String),
    Assistant(String),
    /// A tool the agent ran: name, whether it worked, a one-line result.
    Tool {
        name: String,
        ok: bool,
        note: String,
    },
    /// Approval card: waiting (`pending`), `allowed` or `denied`.
    Approval {
        pending_id: i64,
        summary: String,
        status: String,
    },
}

/// The latest summary row, rows it covers, then `(role, message)` for every later row.
type Live = (Option<Stored>, usize, Vec<(String, Stored)>);

/// Rough bytes a message adds to a request.
fn msg_size(m: &ChatMessage) -> usize {
    m.content.len() + serde_json::to_string(&m.tool_calls).map_or(0, |s| s.len())
}

fn needs_approval(name: &str) -> bool {
    name == "commit_plan" || tools::find(name).is_some_and(|t| t.risk == Risk::Destructive)
}

impl Studio {
    fn push_message(&self, project_id: i64, role: &str, stored: &Stored) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO agent_messages (project_id, role, content_json, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![project_id, role, serde_json::to_string(stored)?, db::now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    fn stored_messages(&self, project_id: i64) -> Result<Vec<(i64, String, Stored)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, role, content_json FROM agent_messages WHERE project_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([project_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|(id, role, json)| (id, role, serde_json::from_str(&json).unwrap_or_default()))
            .collect())
    }

    /// The latest summary, how many rows it covers, and the rows after it (summaries excluded).
    fn live(&self, project_id: i64) -> Result<Live> {
        let rows = self.stored_messages(project_id)?;
        let summary = rows.iter().rev().find(|(_, role, _)| role == "summary");
        // Positions, not ids: ids change on export/import, the order does not.
        let covered = summary.map_or(0, |(_, _, s)| {
            s.meta["covers"].as_u64().unwrap_or(0) as usize
        });
        let summary_row = summary.map(|(_, _, s)| s.clone());
        let rest = rows
            .into_iter()
            .filter(|(_, role, _)| role != "summary")
            .skip(covered)
            .map(|(_, role, s)| (role, s))
            .collect();
        Ok((summary_row, covered, rest))
    }

    /// What the model sees after the system prompt: the summary (if any) and later messages.
    fn history(&self, project_id: i64) -> Result<(Option<String>, Vec<ChatMessage>)> {
        let (summary, _, rows) = self.live(project_id)?;
        let mut msgs: Vec<ChatMessage> = rows
            .into_iter()
            .filter(|(role, _)| role != "approval")
            .map(|(_, s)| s.message)
            .collect();
        // Folded mid-turn: the request being worked on still leads the live messages.
        if let Some(user) = summary.as_ref().and_then(|s| s.meta["user"].as_str())
            && msgs.first().is_none_or(|m| m.role != "user")
        {
            msgs.insert(0, ChatMessage::user(user));
        }
        let current = msgs.iter().rposition(|m| m.role == "user").unwrap_or(0);
        for m in &mut msgs[..current] {
            if m.role == "tool" && m.content.chars().count() > OLD_TOOL_CHARS {
                m.content =
                    m.content.chars().take(OLD_TOOL_CHARS).collect::<String>() + "… (truncated)";
            }
        }
        Ok((summary.map(|s| s.message.content), msgs))
    }

    /// Once history is too big, folds older rows into a summary, keeping the newest steps that fit
    /// in half the budget (at least the last one). Cuts land on a user or assistant row, so every
    /// tool call stays next to its result; this also works inside one long turn.
    fn compact(&self, project_id: i64, tc: &super::TextClient) -> Result<()> {
        let (summary, msgs) = self.history(project_id)?;
        let size: usize =
            summary.as_ref().map_or(0, String::len) + msgs.iter().map(msg_size).sum::<usize>();
        if size <= HISTORY_BUDGET {
            return Ok(());
        }
        let (prev, covered, rows) = self.live(project_id)?;
        let size_of =
            |from: usize| -> usize { rows[from..].iter().map(|(_, s)| msg_size(&s.message)).sum() };
        let boundaries: Vec<usize> = (1..rows.len())
            .filter(|&i| matches!(rows[i].0.as_str(), "user" | "assistant"))
            .collect();
        let Some(cut) = boundaries
            .iter()
            .copied()
            .find(|&i| size_of(i) <= HISTORY_BUDGET / 2)
            .or(boundaries.last().copied())
        else {
            return Ok(());
        };
        // The request a mid-turn cut would drop: the last one folded, or the one carried before.
        let user = if rows[cut].0 == "user" {
            None
        } else {
            rows[..cut]
                .iter()
                .rev()
                .find(|(role, _)| role == "user")
                .map(|(_, s)| s.message.content.clone())
                .or_else(|| prev.and_then(|p| p.meta["user"].as_str().map(String::from)))
        };
        let mut transcript =
            summary.map_or(String::new(), |s| format!("Earlier summary:\n{s}\n\n"));
        for (role, s) in &rows[..cut] {
            let m = &s.message;
            let short = |t: &str, n: usize| t.chars().take(n).collect::<String>();
            match role.as_str() {
                "user" => transcript += &format!("User: {}\n", m.content),
                "assistant" => {
                    if !m.content.trim().is_empty() {
                        transcript += &format!("Assistant: {}\n", m.content);
                    }
                    for c in &m.tool_calls {
                        transcript +=
                            &format!("Call {} {}\n", c.name, short(&c.arguments.to_string(), 300));
                    }
                }
                "tool" => transcript += &format!("Result: {}\n", short(&m.content, 500)),
                "approval" => {
                    transcript += &format!(
                        "Approval card: {} → {}\n",
                        s.meta["summary"], s.meta["status"]
                    )
                }
                _ => {}
            }
        }
        let reply = tc.client.chat(&ChatRequest {
            model: tc.model.clone(),
            messages: vec![
                ChatMessage::system(SUMMARY_PROMPT),
                ChatMessage::user(transcript),
            ],
            temperature: Some(0.2),
            ..Default::default()
        })?;
        self.record_tokens(project_id, tc, reply.usage.as_ref())?;
        self.push_message(
            project_id,
            "summary",
            &Stored {
                message: ChatMessage::system(reply.content),
                meta: json!({ "covers": covered + cut, "user": user }),
            },
        )?;
        Ok(())
    }

    fn record_tokens(
        &self,
        project_id: i64,
        tc: &super::TextClient,
        usage: Option<&crate::providers::Usage>,
    ) -> Result<()> {
        if let Some(u) = usage {
            let units = (u.prompt_tokens + u.completion_tokens) as f64;
            self.conn().execute(
                "INSERT INTO costs (project_id, account_id, model, unit, units, amount, estimated, created_at)
                 VALUES (?1, ?2, ?3, 'token', ?4, ?5, 0, ?6)",
                params![project_id, tc.account_id, tc.model, units, self.price(&tc.model, "token", units), db::now()],
            )?;
        }
        Ok(())
    }

    /// The conversation for the assistant panel.
    pub fn conversation(&self, project_id: i64) -> Result<Vec<ChatItem>> {
        Ok(self
            .stored_messages(project_id)?
            .into_iter()
            .filter_map(|(_, role, s)| match role.as_str() {
                "user" => Some(ChatItem::User(s.message.content)),
                "assistant" if !s.message.content.trim().is_empty() => {
                    Some(ChatItem::Assistant(s.message.content))
                }
                "tool" => Some(ChatItem::Tool {
                    name: s.meta["name"].as_str().unwrap_or_default().to_string(),
                    ok: s.meta["ok"].as_bool().unwrap_or(false),
                    note: s.message.content.chars().take(120).collect(),
                }),
                "approval" => Some(ChatItem::Approval {
                    pending_id: s.meta["pending_id"].as_i64().unwrap_or(0),
                    summary: s.meta["summary"].as_str().unwrap_or_default().to_string(),
                    status: s.meta["status"].as_str().unwrap_or("pending").to_string(),
                }),
                _ => None,
            })
            .collect())
    }

    /// Sends a user message and lets the agent work until it answers or asks for approval.
    pub fn showrunner_send(
        &self,
        project_id: i64,
        episode_id: Option<i64>,
        text: &str,
    ) -> Result<()> {
        let text = text.trim();
        if text.is_empty() {
            bail!(t!("assistant.need_text"));
        }
        let waiting: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_actions WHERE project_id = ?1 AND origin = 'agent' AND status = 'pending')",
            [project_id],
            |r| r.get(0),
        )?;
        if waiting {
            bail!(t!("assistant.pending_card"));
        }
        self.push_message(
            project_id,
            "user",
            &Stored {
                message: ChatMessage::user(text),
                meta: json!({ "episode_id": episode_id }),
            },
        )?;
        self.agent_turns(project_id, episode_id)
    }

    /// Allows / denies an approval card, then lets the agent continue.
    pub fn resolve_action(&self, pending_id: i64, allow: bool) -> Result<()> {
        let (project_id, tool, args, status): (i64, String, String, String) = self
            .conn()
            .query_row(
                "SELECT project_id, tool, args_json, status FROM pending_actions WHERE id = ?1",
                [pending_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .context(t!("assistant.no_card"))?;
        if status != "pending" {
            bail!(t!("assistant.card_done"));
        }
        let args: Value = serde_json::from_str(&args)?;
        let result = if allow {
            // The person at the GUI is the one acting now.
            let gui = Caller {
                origin: Origin::Gui,
                project_id: Some(project_id),
            };
            tools::call(self, &gui, &tool, args["args"].clone())
        } else {
            Err(anyhow::anyhow!(t!("assistant.user_denied")))
        };
        let status = if allow { "allowed" } else { "denied" };
        self.conn().execute(
            "UPDATE pending_actions SET status = ?1 WHERE id = ?2",
            params![status, pending_id],
        )?;
        for (id, role, mut s) in self.stored_messages(project_id)? {
            if role == "approval" && s.meta["pending_id"].as_i64() == Some(pending_id) {
                s.meta["status"] = json!(status);
                self.conn().execute(
                    "UPDATE agent_messages SET content_json = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&s)?, id],
                )?;
            }
        }
        self.push_tool_result(
            project_id,
            args["call_id"].as_str().unwrap_or_default(),
            &tool,
            result,
        )?;
        self.emit(Some(project_id));
        self.agent_turns(project_id, args["episode_id"].as_i64())
    }

    fn push_tool_result(
        &self,
        project_id: i64,
        call_id: &str,
        name: &str,
        result: Result<Value>,
    ) -> Result<()> {
        let (content, ok) = match result {
            Ok(v) => (json!({ "ok": v }).to_string(), true),
            Err(e) => (json!({ "error": format!("{e:#}") }).to_string(), false),
        };
        self.push_message(
            project_id,
            "tool",
            &Stored {
                message: ChatMessage {
                    role: "tool".into(),
                    content,
                    tool_call_id: Some(call_id.to_string()),
                    ..Default::default()
                },
                meta: json!({ "name": name, "ok": ok }),
            },
        )?;
        Ok(())
    }

    fn system_prompt(&self, project_id: i64, episode_id: Option<i64>) -> Result<String> {
        let project = self.get_project(project_id)?;
        let episodes = self.list_episodes(project_id)?;
        let episode = episode_id
            .and_then(|id| episodes.iter().find(|e| e.id == id))
            .or(episodes.first());
        render(
            TPL,
            &[
                ("title", &project.title),
                ("project_id", &project_id.to_string()),
                (
                    "episode_number",
                    &episode.map_or("-".into(), |e| e.number.to_string()),
                ),
                (
                    "episode_id",
                    &episode.map_or("-".into(), |e| e.id.to_string()),
                ),
                ("episode_count", &episodes.len().to_string()),
            ],
        )
    }

    /// One line for an approval card.
    fn approval_summary(&self, call: &ToolCall) -> String {
        match call.name.as_str() {
            "commit_plan" => {
                let plan: Option<(String, String)> =
                    call.arguments["plan_id"].as_i64().and_then(|id| {
                        self.conn()
                            .query_row(
                                "SELECT estimate_json, items_json FROM plans WHERE id = ?1",
                                [id],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .ok()
                    });
                match plan {
                    Some((estimate, items)) => {
                        let e: Value = serde_json::from_str(&estimate).unwrap_or_default();
                        let n = serde_json::from_str::<Vec<Value>>(&items).map_or(0, |v| v.len());
                        t!(
                            "assistant.plan_summary",
                            label = e["label"]
                                .as_str()
                                .map_or_else(|| t!("assistant.run_plan"), Into::into),
                            n = n,
                            total = format!("{:.2}", e["total"].as_f64().unwrap_or(0.0))
                        )
                        .into()
                    }
                    None => t!("assistant.run_plan").into(),
                }
            }
            name => format!("{name} {}", call.arguments),
        }
    }

    fn agent_turns(&self, project_id: i64, episode_id: Option<i64>) -> Result<()> {
        let tc = self.text_client("agent.showrunner")?;
        let tool_list: Vec<(String, String, Value)> = tools::all()
            .map(|t| {
                let mut schema = serde_json::to_value((t.input_schema)()).unwrap_or_default();
                if let Some(o) = schema.as_object_mut() {
                    o.remove("$schema");
                }
                (t.name.to_string(), t.description.to_string(), schema)
            })
            .collect();
        let agent = Caller {
            origin: Origin::Agent,
            project_id: Some(project_id),
        };
        let skills: String = self
            .list_skills()
            .iter()
            .map(|k| format!("- {}: {}\n", k.name, k.description))
            .collect();
        for _ in 0..MAX_STEPS {
            // A failed summary only costs a bigger request; the full history still works.
            let _ = self.compact(project_id, &tc);
            let mut system = self.system_prompt(project_id, episode_id)?;
            let (summary, history) = self.history(project_id)?;
            if !skills.is_empty() {
                system += &format!(
                    "\n\nAvailable skills (when a task matches one, read its full steps with read_skill first):\n{skills}"
                );
            }
            if let Some(s) = summary {
                system += &format!("\n\nSummary of the earlier conversation:\n{s}");
            }
            let mut messages = vec![ChatMessage::system(system)];
            messages.extend(history);
            let reply = tc.client.chat(&ChatRequest {
                model: tc.model.clone(),
                messages,
                temperature: Some(0.3),
                tools: tool_list.clone(),
                ..Default::default()
            })?;
            self.record_tokens(project_id, &tc, reply.usage.as_ref())?;
            self.push_message(
                project_id,
                "assistant",
                &Stored {
                    message: ChatMessage {
                        role: "assistant".into(),
                        content: reply.content.clone(),
                        tool_calls: reply.tool_calls.clone(),
                        ..Default::default()
                    },
                    meta: Value::Null,
                },
            )?;
            self.emit(Some(project_id));
            if reply.tool_calls.is_empty() {
                return Ok(());
            }
            let mut stopped = false;
            for call in &reply.tool_calls {
                if stopped {
                    // Every call needs an answer before the next model turn.
                    self.push_tool_result(
                        project_id,
                        &call.id,
                        &call.name,
                        Err(anyhow::anyhow!(t!("assistant.not_run"))),
                    )?;
                    continue;
                }
                if needs_approval(&call.name) {
                    let summary = self.approval_summary(call);
                    let args = json!({ "call_id": call.id, "args": call.arguments, "episode_id": episode_id });
                    let pending_id = {
                        let conn = self.conn();
                        conn.execute(
                            "INSERT INTO pending_actions (project_id, origin, tool, args_json, summary, status, created_at)
                             VALUES (?1, 'agent', ?2, ?3, ?4, 'pending', ?5)",
                            params![project_id, call.name, args.to_string(), summary, db::now()],
                        )?;
                        conn.last_insert_rowid()
                    };
                    self.push_message(
                        project_id,
                        "approval",
                        &Stored {
                            message: ChatMessage::default(),
                            meta: json!({ "pending_id": pending_id, "summary": summary, "status": "pending" }),
                        },
                    )?;
                    stopped = true;
                    continue;
                }
                let result = tools::call(self, &agent, &call.name, call.arguments.clone());
                self.push_tool_result(project_id, &call.id, &call.name, result)?;
            }
            self.emit(Some(project_id));
            if stopped {
                return Ok(());
            }
        }
        self.push_message(
            project_id,
            "assistant",
            &Stored {
                message: ChatMessage {
                    role: "assistant".into(),
                    content: t!("assistant.too_many_steps").into(),
                    ..Default::default()
                },
                meta: Value::Null,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{demo, temp_root};

    #[test]
    fn long_history_is_folded_into_a_summary() {
        let s = Studio::open_ephemeral(&temp_root("compact")).unwrap();
        let pid = demo(&s, "mock-text").id;
        let big = "很长的工具结果".repeat(3000);
        for _ in 0..10 {
            let user = Stored {
                message: ChatMessage::user("看看"),
                meta: Value::Null,
            };
            s.push_message(pid, "user", &user).unwrap();
            let tool = ChatMessage {
                role: "tool".into(),
                content: big.clone(),
                ..Default::default()
            };
            s.push_message(
                pid,
                "tool",
                &Stored {
                    message: tool,
                    meta: Value::Null,
                },
            )
            .unwrap();
        }
        // Before compaction, old tool results are cut but the current turn is not.
        let (_, msgs) = s.history(pid).unwrap();
        assert!(msgs[1].content.chars().count() < 2_100);
        assert_eq!(msgs[19].content, big);

        s.showrunner_send(pid, None, "你好").unwrap();
        let (summary, covered, rows) = s.live(pid).unwrap();
        assert!(summary.is_some());
        assert_eq!(covered, 20);
        assert_eq!(rows[0].1.message.content, "你好");
        // The panel still shows the whole conversation.
        assert!(s.conversation(pid).unwrap().len() >= 22);
    }

    #[test]
    fn a_long_turn_is_folded_mid_way_and_keeps_the_request() {
        let s = Studio::open_ephemeral(&temp_root("compact-turn")).unwrap();
        let pid = demo(&s, "mock-text").id;
        let tc = s.text_client("agent.showrunner").unwrap();
        let big = "很长的工具结果".repeat(3000);
        let step = |i: usize| {
            let call = ToolCall {
                id: format!("c{i}"),
                name: "list_shots".into(),
                arguments: json!({}),
            };
            let asst = ChatMessage {
                role: "assistant".into(),
                tool_calls: vec![call],
                ..Default::default()
            };
            s.push_message(
                pid,
                "assistant",
                &Stored {
                    message: asst,
                    meta: Value::Null,
                },
            )
            .unwrap();
            let tool = ChatMessage {
                role: "tool".into(),
                content: big.clone(),
                tool_call_id: Some(format!("c{i}")),
                ..Default::default()
            };
            s.push_message(
                pid,
                "tool",
                &Stored {
                    message: tool,
                    meta: Value::Null,
                },
            )
            .unwrap();
        };
        let ask = Stored {
            message: ChatMessage::user("把整部剧做完"),
            meta: Value::Null,
        };
        s.push_message(pid, "user", &ask).unwrap();
        (0..4).for_each(step);

        s.compact(pid, &tc).unwrap();
        let (_, covered, rows) = s.live(pid).unwrap();
        assert_eq!((covered, rows.len()), (7, 2), "only the last step stays");
        let (summary, msgs) = s.history(pid).unwrap();
        assert!(summary.is_some());
        let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool"]);
        assert_eq!(msgs[0].content, "把整部剧做完");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("c3"));

        // Nothing left to fold: no new summary. Two more steps: folded again, request carried.
        s.compact(pid, &tc).unwrap();
        (4..6).for_each(step);
        s.compact(pid, &tc).unwrap();
        let (_, covered, _) = s.live(pid).unwrap();
        assert_eq!(covered, 11);
        let (_, msgs) = s.history(pid).unwrap();
        assert_eq!(msgs[0].content, "把整部剧做完");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("c5"));
        let summaries: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM agent_messages WHERE role = 'summary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(summaries, 2);
    }
}
