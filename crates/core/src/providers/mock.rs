use serde_json::{Value, json};

use super::{ChatRequest, ChatResponse, ProviderError, TextModel, ToolCall, Usage};

/// Demo mode and tests: deterministic, offline.
///
/// Fault injection by model name: a model id containing `fail` answers `Unavailable`,
/// `ratelimit` answers `RateLimited`, `slow` sleeps 2 s first.
pub struct Mock;

impl TextModel for Mock {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        if req.model.contains("fail") {
            return Err(ProviderError::Unavailable(String::new()));
        }
        if req.model.contains("ratelimit") {
            return Err(ProviderError::RateLimited { retry_after: None });
        }
        if req.model.contains("slow") {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if !req.tools.is_empty() {
            return Ok(showrunner(req));
        }
        let last = req
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let content = match req.output {
            // A model named `…qa-flaws…` finds a serious anatomy problem in everything.
            Some("qa") if req.model.contains("qa-flaws") => {
                r#"{"verdict":"fail","score":0.2,"issues":[{"check":"anatomy","severity":"high","note":"左手六根手指","region":[0.1,0.5,0.3,0.8]}]}"#.to_string()
            }
            Some(output) => fixture(output).to_string(),
            None if last.trim() == "ping" => "pong".to_string(),
            None => format!("[mock] {last}"),
        };
        Ok(ChatResponse {
            tool_calls: vec![],
            content,
            usage: Some(Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
            }),
        })
    }
}

/// Fixed structured outputs, wrapped the way real models often answer (fenced, with chatter).
fn fixture(output: &str) -> &'static str {
    match output {
        "creative" => {
            r#"好的，创意如下：
```json
{"title":"雨夜重逢","logline":"落魄设计师林夏在雨夜重逢多年前不告而别的顾言，才发现他是自己新公司的继承人。","genre":"都市甜宠","hook":"开场即重逢，身份反转","selling_points":["身份反转","契约关系","双向暗恋"],"tone":"轻快、甜中带虐","episode_count":2}
```"#
        }
        "design" => {
            r#"```json
{"characters":[
 {"name":"林夏","role_type":"主角","age":"26","identity":"独立设计师","personality":"倔强、心软","appearance":"齐肩黑发，常穿米色风衣"},
 {"name":"顾言","role_type":"主角","age":"28","identity":"集团继承人","personality":"克制、深情","appearance":"高个，深灰西装，左手戴旧手表"}],
 "world":{"era":"当代","setting":"上海，写字楼与老弄堂","rules":[]},
 "episodes":[
 {"number":1,"title":"雨夜重逢","hook":"咖啡馆避雨撞见顾言","summary":"林夏应聘失败，在咖啡馆避雨时与顾言重逢。","cliffhanger":"顾言递来一份合同"},
 {"number":2,"title":"一纸合同","hook":"合同内容竟是假结婚","summary":"林夏为救工作室签下合同，搬进顾家。","cliffhanger":"顾言母亲突然到访"}]}
```"#
        }
        "episode" => {
            r#"{"title":"雨夜重逢","script":"【场 1】咖啡馆内 · 日\n林夏收起被拒的作品集，窗外暴雨。\n林夏：（自嘲）又一个“再联系”。\n门铃响，顾言走进来，雨水顺着伞尖滴落。\n\n【场 2】咖啡馆内 · 日\n顾言：你怎么在这？\n林夏：这句话该我问你。\n顾言把一份合同推到她面前。"}"#
        }
        "scenes" => {
            r#"{"scenes":[
 {"number":1,"location":"咖啡馆","time_of_day":"day","interior":true,"summary":"林夏避雨，顾言进门","cast":["林夏","顾言"],"beats":["林夏收起作品集","顾言进门"],"continuity":["窗外暴雨","顾言的伞在滴水"]},
 {"number":2,"location":"咖啡馆","time_of_day":"day","interior":true,"summary":"重逢对话，合同登场","cast":["林夏","顾言","路人甲"],"beats":["对视","合同推到桌上"],"continuity":["窗外暴雨"]}]}"#
        }
        "assets" => {
            r#"{"characters":[
 {"name":"林夏","anchors":["鹅蛋脸","左眼角一颗泪痣","齐肩黑发"],"appearance":"身形纤细，眼神倔强","costume":"米色风衣、白衬衫"},
 {"name":"顾言","anchors":["剑眉","高鼻梁","下颌线分明"],"appearance":"身高一米八五，气质清冷","costume":"深灰西装、旧手表"}],
 "locations":[{"name":"咖啡馆","description":"复古木质装修的街角咖啡馆，落地窗，暖黄吊灯"}],
 "props":[{"name":"合同","description":"白色 A4 合同，蓝色封皮"}]}"#
        }
        "shots" => {
            r#"{"shots":[
 {"scene":1,"spec":{"size":"ls","angle_v":"eye","movement":"static","duration_ms":4000},"cast":[{"character":"林夏","position":"窗边","action":"收起作品集","expression":"失落"}]},
 {"scene":1,"spec":{"size":"ms","angle_v":"eye","movement":"push_in","duration_ms":3000},"cast":[{"character":"顾言","position":"门口","action":"收伞走进来","expression":"平静"}]},
 {"scene":2,"spec":{"size":"mcu","angle_v":"eye","duration_ms":3000},"cast":[{"character":"顾言","action":"抬头"},{"character":"路人甲"}],"dialogue":[{"speaker":"顾言","text":"你怎么在这？"}]},
 {"scene":2,"spec":{"size":"cu","angle_v":"high","duration_ms":3000,"emotion":"倔强"},"cast":[{"character":"林夏","expression":"冷笑"}],"dialogue":[{"speaker":"林夏","text":"这句话该我问你。"}]}]}"#
        }
        "qa" => r#"{"verdict":"pass","score":0.9,"issues":[]}"#,
        "persons" => r#"{"persons":1}"#,
        _ => "{}",
    }
}

/// Digits right after `marker`, e.g. `episode_id=` → 7.
fn number_after(text: &str, marker: &str) -> Option<i64> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 「第 2 场第 1 镜」 (scene 2, shot 1) → `S02-01`.
fn address(text: &str) -> Option<String> {
    let scene = number_after(text, "第")?;
    let rest = &text[text.find("场")? + "场".len()..];
    let shot = number_after(rest, "第")?;
    Some(format!("S{scene:02}-{shot:02}"))
}

/// A scripted stand-in for the Showrunner, enough to walk the example offline: it reads
/// the last message and picks the next tool, or answers.
fn showrunner(req: &ChatRequest) -> ChatResponse {
    let system = req.messages.first().map_or("", |m| m.content.as_str());
    let episode = number_after(system, "episode_id=").unwrap_or(0);
    let user = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map_or("", |m| m.content.as_str());
    let n = req.messages.len();
    let call = |name: &str, arguments: Value| ChatResponse {
        content: String::new(),
        usage: Some(Usage::default()),
        tool_calls: vec![ToolCall {
            id: format!("call_{n}"),
            name: name.into(),
            arguments,
        }],
    };
    let say = |text: String| ChatResponse {
        content: text,
        usage: Some(Usage::default()),
        tool_calls: vec![],
    };
    let Some(last) = req.messages.last() else {
        return say("你好".into());
    };
    if last.role == "user" {
        let text = last.content.as_str();
        if let Some(ep) = number_after(text, "episode ") {
            return call("list_shots", json!({ "episode_id": ep }));
        }
        if text.contains("撤销") {
            // The most recent patch in this conversation.
            let patched = req.messages.iter().rev().find_map(|m| {
                let v: Value = serde_json::from_str(&m.content).ok()?;
                Some((v["ok"]["shot_id"].as_i64()?, v["ok"]["revision"].as_i64()?))
            });
            return match patched {
                Some((id, rev)) => call(
                    "undo",
                    json!({ "entity_kind": "shot", "entity_id": id, "version": rev - 1 }),
                ),
                None => say("还没有可以撤销的修改。".into()),
            };
        }
        if let Some(addr) = address(text) {
            let name = if text.contains("删除") {
                "delete_shot"
            } else {
                "get_shot"
            };
            return call(name, json!({ "episode_id": episode, "address": addr }));
        }
        if ["倍", "删减", "保持", "重新生成"]
            .iter()
            .any(|w| text.contains(w))
        {
            return call(
                "plan_generate",
                json!({ "stage": "storyboard", "episode_ids": [episode] }),
            );
        }
        return say("[mock] 可以说「把第 2 场第 1 镜改成仰拍，时长缩到 1 秒」。".into());
    }
    // A tool result: which tool, from the assistant message that called it.
    let name = req
        .messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .find(|c| Some(&c.id) == last.tool_call_id.as_ref())
        .map_or("", |c| c.name.as_str());
    let result: Value = serde_json::from_str(&last.content).unwrap_or_default();
    if let Some(e) = result["error"].as_str() {
        return say(format!("没能完成：{e}"));
    }
    let ok = &result["ok"];
    match name {
        "get_shot" => {
            let mut patch = json!({});
            if user.contains("仰拍") {
                patch["angle_v"] = json!("仰拍");
            }
            if let Some(s) = number_after(user, "时长缩到") {
                patch["duration_ms"] = json!(s * 1000);
            }
            if patch.as_object().is_some_and(|p| p.is_empty()) {
                return say(format!(
                    "{} 现在是：{}",
                    ok["address"].as_str().unwrap_or(""),
                    ok["camera"]
                ));
            }
            call(
                "patch_shot",
                json!({ "episode_id": episode, "address": ok["address"], "patch": patch }),
            )
        }
        "patch_shot" => {
            let rev = ok["revision"].as_i64().unwrap_or(1);
            let stale = ok["stale"].to_string();
            match ok["conflicts"].as_array().and_then(|c| c.first()) {
                Some(c) => say(format!(
                    "已修改 {}，会重新生成：{stale}（可撤销到 v{}）。注意：{}。可以选：1) 语速提到 1.15 倍；2) 删减台词；3) 时长保持原样。",
                    ok["address"].as_str().unwrap_or(""),
                    rev - 1,
                    c.as_str().unwrap_or("")
                )),
                None => say(format!(
                    "已修改 {}，会重新生成：{stale}（可撤销到 v{}）。",
                    ok["address"].as_str().unwrap_or(""),
                    rev - 1
                )),
            }
        }
        "plan_generate" if ok["jobs"].as_i64().unwrap_or(0) > 0 => {
            call("commit_plan", json!({ "plan_id": ok["plan_id"] }))
        }
        "plan_generate" => say("没有需要重新生成的内容。".into()),
        "commit_plan" => say(format!(
            "已开始运行（run {}），完成后卡片会更新。",
            ok["run_id"]
        )),
        "undo" => say(format!("已撤销到 v{}。", ok["restored"])),
        "list_shots" => say(format!(
            "这一集有 {} 镜。",
            ok.as_array().map_or(0, |a| a.len())
        )),
        "delete_shot" => say(format!("已删除 {}。", ok["deleted"].as_str().unwrap_or(""))),
        _ => say("好的。".into()),
    }
}
