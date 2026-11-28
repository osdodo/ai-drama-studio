use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{ChatRequest, ChatResponse, ProviderError, TextModel, Usage};

/// OpenAI-compatible `POST {base}/chat/completions` (OpenAI, DeepSeek, Doubao, Bailian, most relays).
pub struct OpenAi {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl OpenAi {
    pub fn new(base: String, key: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Reasoning models writing a whole episode's shot list run for minutes, unstreamed.
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into();
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent,
        }
    }
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct Choice {
    message: Message,
}
#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Option<String>,
    /// Some servers (e.g. MiMo) send `"tool_calls": null` rather than leaving it out.
    #[serde(default)]
    tool_calls: Option<Vec<WireCall>>,
}
#[derive(Deserialize)]
struct WireCall {
    id: String,
    function: WireFunction,
}
#[derive(Deserialize)]
struct WireFunction {
    name: String,
    /// A JSON string.
    #[serde(default)]
    arguments: String,
}

/// Our messages in the OpenAI wire shape (tool calls carry their arguments as a JSON string).
fn wire_messages(messages: &[super::ChatMessage]) -> Value {
    Value::Array(
        messages
            .iter()
            .map(|m| {
                let mut v = json!({ "role": m.role, "content": m.content });
                if !m.tool_calls.is_empty() {
                    v["tool_calls"] = json!(
                        m.tool_calls
                            .iter()
                            .map(|c| json!({ "id": c.id, "type": "function",
                            "function": { "name": c.name, "arguments": c.arguments.to_string() } }))
                            .collect::<Vec<_>>()
                    );
                }
                if let Some(id) = &m.tool_call_id {
                    v["tool_call_id"] = json!(id);
                }
                v
            })
            .collect(),
    )
}

impl TextModel for OpenAi {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let mut body = json!({ "model": req.model, "messages": wire_messages(&req.messages) });
        if !req.tools.is_empty() {
            body["tools"] = json!(req
                .tools
                .iter()
                .map(|(name, description, parameters)| json!({ "type": "function",
                    "function": { "name": name, "description": description, "parameters": parameters } }))
                .collect::<Vec<_>>());
        }
        if !req.images.is_empty()
            && let Some(last) = body["messages"].as_array_mut().and_then(|m| m.last_mut())
        {
            let mut parts = vec![json!({ "type": "text", "text": last["content"] })];
            for path in &req.images {
                parts.push(json!({ "type": "image_url", "image_url": { "url": super::image::data_uri(path)? } }));
            }
            last["content"] = json!(parts);
        }
        if let Some(t) = req.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(n) = req.max_tokens {
            body["max_tokens"] = json!(n);
        }
        let mut request = self.agent.post(format!("{}/chat/completions", self.base));
        if let Some(key) = self.key.as_deref().filter(|k| !k.is_empty()) {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let response = request.send_json(&body).map_err(transport_error)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = response.into_body().read_to_string().map_err(|e| match e {
            ureq::Error::Timeout(_) => ProviderError::Timeout,
            e => ProviderError::Other(t!("provider.read_failed", error = e).into()),
        })?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &text, retry_after));
        }
        let completion: Completion = serde_json::from_str(&text)
            .map_err(|e| ProviderError::Other(t!("provider.bad_chat", error = e).into()))?;
        let message = completion
            .choices
            .into_iter()
            .next()
            .map(|c| c.message)
            .ok_or_else(|| ProviderError::Other(t!("provider.no_content").into()))?;
        let tool_calls = message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .map(|c| super::ToolCall {
                id: c.id,
                name: c.function.name,
                arguments: serde_json::from_str(&c.function.arguments).unwrap_or(Value::Null),
            })
            .collect::<Vec<_>>();
        if message.content.is_none() && tool_calls.is_empty() {
            return Err(ProviderError::Other(t!("provider.no_content").into()));
        }
        Ok(ChatResponse {
            content: message.content.unwrap_or_default(),
            usage: completion.usage,
            tool_calls,
        })
    }
}

pub(super) fn transport_error(e: ureq::Error) -> ProviderError {
    match e {
        ureq::Error::Timeout(_) => ProviderError::Timeout,
        ureq::Error::HostNotFound => ProviderError::Other(t!("provider.host_not_found").into()),
        ureq::Error::Io(e) => ProviderError::Other(t!("provider.connect_failed", error = e).into()),
        e => ProviderError::Other(t!("provider.request_failed", error = e).into()),
    }
}

pub(super) fn status_error(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
) -> ProviderError {
    // OpenAI / Ark nest `{error:{code,message}}`; DashScope puts `code`/`message` at the top.
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .map(|v| match &v["error"] {
            e if e.is_object() => e.clone(),
            _ => v,
        });
    let field = |k: &str| {
        error
            .as_ref()
            .and_then(|e| e[k].as_str())
            .unwrap_or_default()
            .to_string()
    };
    let (code, kind) = (field("code"), field("type"));
    let message = match field("message") {
        // A web server's error page (nginx / openresty) means the path is not an API here.
        m if m.is_empty() && body.trim_start().starts_with('<') => {
            t!("provider.html_page", status = status).into()
        }
        m if m.is_empty() => body.chars().take(200).collect(),
        m => m,
    };
    let tag = format!("{code} {kind}");
    if (400..500).contains(&status)
        && let Some(e) = code_error(&tag, &message)
    {
        return e;
    }
    match status {
        401 | 403 => ProviderError::Auth,
        429 => ProviderError::RateLimited { retry_after },
        402 => ProviderError::QuotaExhausted,
        408 | 504 => ProviderError::Timeout,
        400 | 404 | 422 => ProviderError::InvalidParam(message),
        // Keep the service's words: relays answer 503 with a request id worth reporting.
        500..=599 => ProviderError::Unavailable(message),
        _ => ProviderError::Other(format!("HTTP {status}：{message}")),
    }
}

/// Vendor error codes that mean the same thing everywhere (OpenAI, Ark, DashScope): blocked
/// content or no money left. Also used for tasks that fail after submission.
pub(super) fn code_error(code: &str, message: &str) -> Option<ProviderError> {
    let c = code.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| c.contains(w));
    if any(&[
        "content",
        "sensitive",
        "inspection",
        "infringement",
        "moderation",
    ]) {
        Some(ProviderError::ContentRejected(message.to_string()))
    } else if any(&["quota", "arrearage", "overdue", "balance"]) {
        Some(ProviderError::QuotaExhausted)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::providers::ChatMessage;

    /// Serves one canned HTTP response and returns the request it received.
    fn serve_once(
        status: &str,
        headers: &str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut len = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
            head + &String::from_utf8(body).unwrap()
        });
        (base, handle)
    }

    fn ping() -> ChatRequest {
        ChatRequest {
            model: "m1".into(),
            messages: vec![ChatMessage::user("ping")],
            max_tokens: Some(8),
            ..Default::default()
        }
    }

    #[test]
    fn sends_key_and_parses_reply() {
        let (base, server) = serve_once(
            "200 OK",
            "",
            r#"{"choices":[{"message":{"role":"assistant","content":"pong"}}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
        );
        let reply = OpenAi::new(base, Some("sk-test".into()))
            .chat(&ping())
            .unwrap();
        assert_eq!(reply.content, "pong");
        assert_eq!(reply.usage.unwrap().completion_tokens, 1);
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-test")
        );
        assert!(request.contains(r#""model": "m1""#) || request.contains(r#""model":"m1""#));
    }

    #[test]
    fn an_html_error_page_is_not_shown_raw() {
        let page =
            "<html>\n<head><title>404 Not Found</title></head>\n<body>openresty</body>\n</html>";
        let msg = status_error(404, page, None).to_string();
        assert!(msg.contains("base URL") && !msg.contains("<html>"), "{msg}");
    }

    #[test]
    fn null_tool_calls_is_no_tool_calls() {
        let c: Completion = serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":"ok","tool_calls":null}}]}"#,
        )
        .unwrap();
        assert!(c.choices[0].message.tool_calls.is_none());
    }

    #[test]
    fn tool_calls_round_trip() {
        let (base, server) = serve_once(
            "200 OK",
            "",
            r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"get_shot","arguments":"{\"address\":\"S01-02\"}"}}]}}]}"#,
        );
        let mut req = ping();
        req.tools = vec![(
            "get_shot".into(),
            "读镜头".into(),
            serde_json::json!({"type": "object"}),
        )];
        req.messages.push(crate::providers::ChatMessage {
            role: "assistant".into(),
            tool_calls: vec![crate::providers::ToolCall {
                id: "c0".into(),
                name: "list_shots".into(),
                arguments: serde_json::json!({"episode_id": 1}),
            }],
            ..Default::default()
        });
        req.messages.push(crate::providers::ChatMessage {
            role: "tool".into(),
            content: "[]".into(),
            tool_call_id: Some("c0".into()),
            ..Default::default()
        });
        let reply = OpenAi::new(base, None).chat(&req).unwrap();
        assert_eq!(reply.tool_calls[0].name, "get_shot");
        assert_eq!(reply.tool_calls[0].arguments["address"], "S01-02");
        let sent = server.join().unwrap();
        let body: Value =
            serde_json::from_str(&sent[sent.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        assert_eq!(body["tools"][0]["function"]["name"], "get_shot");
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            r#"{"episode_id":1}"#
        );
        assert_eq!(body["messages"][2]["tool_call_id"], "c0");
    }

    #[test]
    fn maps_status_codes() {
        let (base, _s) = serve_once(
            "429 Too Many Requests",
            "Retry-After: 7\r\n",
            r#"{"error":{"message":"slow down"}}"#,
        );
        assert_eq!(
            OpenAi::new(base, None).chat(&ping()),
            Err(ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            })
        );
        assert_eq!(status_error(401, "", None), ProviderError::Auth);
        assert_eq!(
            status_error(
                429,
                r#"{"error":{"code":"insufficient_quota","message":"x"}}"#,
                None
            ),
            ProviderError::QuotaExhausted
        );
        assert_eq!(
            status_error(
                400,
                r#"{"error":{"code":"content_filter","message":"blocked"}}"#,
                None
            ),
            ProviderError::ContentRejected("blocked".into())
        );
        assert_eq!(
            status_error(400, r#"{"error":{"message":"bad model"}}"#, None),
            ProviderError::InvalidParam("bad model".into())
        );
        assert_eq!(
            status_error(503, "oops", None),
            ProviderError::Unavailable("oops".into())
        );
        // Ark and DashScope shapes.
        assert_eq!(
            status_error(
                400,
                r#"{"error":{"code":"InputTextSensitiveContentDetected","message":"m"}}"#,
                None
            ),
            ProviderError::ContentRejected("m".into())
        );
        assert_eq!(
            status_error(400, r#"{"code":"Arrearage","message":"m"}"#, None),
            ProviderError::QuotaExhausted
        );
        assert_eq!(
            status_error(
                403,
                r#"{"error":{"code":"AccountOverdueError","message":"m"}}"#,
                None
            ),
            ProviderError::QuotaExhausted
        );
    }
}
