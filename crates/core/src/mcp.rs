//! MCP server over stdio or local Streamable HTTP: JSON-RPC 2.0 with `initialize`, `ping`,
//! `tools/list` and `tools/call`. It serves the same tool registry as the GUI and the
//! Showrunner, as `Origin::Mcp`: destructive tools are not listed (and refused if called),
//! one `commit_plan` is capped by the project policy `max_commit`, and long work returns a
//! `run_id` right away for the client to poll with `get_run`.
//
// shortcut: HTTP answers each POST with plain JSON (no SSE stream, no sessions) and listens on
// localhost only; add auth before ever binding another interface.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

use anyhow::Result;
use serde_json::{Value, json};

use crate::Studio;
use crate::tools::{self, Caller, Origin, Risk};

const PROTOCOL: &str = "2025-06-18";

const INSTRUCTIONS: &str = "AI Drama Studio: a short-drama production workbench. Paid work takes two steps: plan_generate / run_writer_step \
return a plan_id and an estimate, and only commit_plan runs it and returns a run_id; check progress with get_run. Edit shots \
with get_shot / patch_shot (addresses like S03-02). Deletions can only be done in the app.";

fn reply(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Answers one message; `None` for notifications.
pub fn handle(studio: &Studio, caller: &Caller, msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let params = &msg["params"];
    Some(match msg["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let version = params["protocolVersion"].as_str().unwrap_or(PROTOCOL);
            reply(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "ai-drama-studio", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => reply(&id, json!({})),
        "tools/list" => {
            let list: Vec<Value> = tools::all()
                .filter(|t| t.risk != Risk::Destructive)
                .map(|t| {
                    let mut schema = serde_json::to_value((t.input_schema)()).unwrap_or_default();
                    if let Some(o) = schema.as_object_mut() {
                        o.remove("$schema");
                    }
                    json!({ "name": t.name, "description": t.description, "inputSchema": schema })
                })
                .collect();
            reply(&id, json!({ "tools": list }))
        }
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Some(error(&id, -32602, &t!("mcp.no_tool_name")));
            };
            if tools::find(name).is_none() {
                return Some(error(&id, -32602, &t!("mcp.no_tool", name = name)));
            }
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            // Tool failures are results the model can read and react to, not protocol errors.
            let (text, is_error) = match tools::call(studio, caller, name, args) {
                Ok(v) => (serde_json::to_string_pretty(&v).unwrap_or_default(), false),
                Err(e) => (format!("{e:#}"), true),
            };
            reply(
                &id,
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
            )
        }
        other => error(&id, -32601, &t!("mcp.bad_method", method = other)),
    })
}

/// Serves until `input` closes. `project_id` binds the session to one project.
pub fn serve(
    studio: &Studio,
    project_id: Option<i64>,
    input: impl BufRead,
    mut out: impl Write,
) -> Result<()> {
    let caller = Caller {
        origin: Origin::Mcp,
        project_id,
    };
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(msg) if msg.is_object() => handle(studio, &caller, &msg),
            Ok(_) => Some(error(&Value::Null, -32600, &t!("mcp.single_object"))),
            Err(e) => Some(error(&Value::Null, -32700, &t!("mcp.bad_json", error = e))),
        };
        if let Some(a) = answer {
            writeln!(out, "{a}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Biggest request body accepted over HTTP.
const MAX_BODY: usize = 4 << 20;

/// Streamable HTTP (MCP 2025-06-18) on `listener`, one request at a time: `POST` a JSON-RPC
/// message, get the answer as `application/json` (202 for notifications). Browsers from other
/// sites are refused by their `Origin` (DNS rebinding).
pub fn serve_http(studio: &Studio, project_id: Option<i64>, listener: TcpListener) -> Result<()> {
    let caller = Caller {
        origin: Origin::Mcp,
        project_id,
    };
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log::warn!("mcp http accept: {e}");
                continue;
            }
        };
        if let Err(e) = http_exchange(studio, &caller, &mut stream) {
            log::warn!("mcp http: {e:#}");
        }
    }
    Ok(())
}

fn http_exchange(studio: &Studio, caller: &Caller, stream: &mut TcpStream) -> Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (mut length, mut origin) = (None::<usize>, None::<String>);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = v.trim().parse().ok(),
                "origin" => origin = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    let local_origin = origin.as_deref().is_none_or(|o| {
        let host = o.split_once("://").map_or(o, |(_, h)| h);
        let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
        matches!(host, "localhost" | "127.0.0.1" | "[::1]")
    });
    let (status, body) = if !local_origin {
        ("403 Forbidden", String::new())
    } else if target.split('?').next() != Some("/mcp") {
        ("404 Not Found", String::new())
    } else if method != "POST" {
        ("405 Method Not Allowed", String::new())
    } else {
        match length {
            Some(n) if n <= MAX_BODY => {
                let mut buf = vec![0; n];
                reader.read_exact(&mut buf)?;
                let answer = match serde_json::from_slice::<Value>(&buf) {
                    Ok(msg) if msg.is_object() => handle(studio, caller, &msg),
                    Ok(_) => Some(error(&Value::Null, -32600, &t!("mcp.single_object"))),
                    Err(e) => Some(error(&Value::Null, -32700, &t!("mcp.bad_json", error = e))),
                };
                match answer {
                    Some(a) => ("200 OK", a.to_string()),
                    None => ("202 Accepted", String::new()),
                }
            }
            Some(_) => ("413 Payload Too Large", String::new()),
            None => ("411 Length Required", String::new()),
        }
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{demo, temp_root};

    #[test]
    fn http_answers_posts_and_refuses_other_sites() {
        let s = std::sync::Arc::new(Studio::open_ephemeral(&temp_root("mcp-http")).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = s.clone();
        std::thread::spawn(move || serve_http(&server, None, listener));
        let send = |head: &str, body: &str| {
            let mut c = TcpStream::connect(addr).unwrap();
            write!(c, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let ok = send("POST /mcp HTTP/1.1\r\nOrigin: http://localhost:3000", ping);
        assert!(
            ok.starts_with("HTTP/1.1 200") && ok.ends_with(r#""result":{}}"#),
            "{ok}"
        );
        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(send("POST /mcp HTTP/1.1", note).starts_with("HTTP/1.1 202"));
        assert!(
            send("POST /mcp HTTP/1.1\r\nOrigin: https://evil.example", ping)
                .starts_with("HTTP/1.1 403")
        );
        assert!(send("GET /mcp HTTP/1.1", "").starts_with("HTTP/1.1 405"));
        assert!(send("POST /other HTTP/1.1", ping).starts_with("HTTP/1.1 404"));
    }

    fn session(s: &Studio, project: i64, lines: &[Value]) -> Vec<Value> {
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut out = vec![];
        serve(s, Some(project), input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn call(id: i64, name: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    fn text(v: &Value) -> Value {
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn plan_commit_and_poll_over_stdio() {
        let s = Studio::open_ephemeral(&temp_root("mcp")).unwrap();
        let p = demo(&s, "mock-text");
        let out = session(
            &s,
            p.id,
            &[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } } }),
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                call(3, "run_writer_step", json!({})),
            ],
        );
        assert_eq!(out.len(), 3, "no reply to the notification");
        assert_eq!(out[0]["result"]["serverInfo"]["name"], "ai-drama-studio");
        let names: Vec<&str> = out[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"commit_plan") && names.contains(&"get_run"));
        assert!(
            !names.contains(&"delete_shot"),
            "destructive tools are not offered"
        );
        let plan = text(&out[2]);
        assert_eq!(plan["label"], "Generate Concept");

        let out = session(
            &s,
            p.id,
            &[call(
                4,
                "commit_plan",
                json!({ "plan_id": plan["plan_id"] }),
            )],
        );
        let run = text(&out[0])["run_id"].as_i64().unwrap();
        s.run_until_idle().unwrap();
        let out = session(
            &s,
            p.id,
            &[
                call(5, "get_run", json!({ "run_id": run })),
                call(
                    6,
                    "delete_shot",
                    json!({ "episode_id": 1, "address": "S01-01" }),
                ),
                call(7, "list_shots", json!({ "episode_id": 999 })),
                json!({ "jsonrpc": "2.0", "id": 8, "method": "resources/list" }),
            ],
        );
        assert_eq!(text(&out[0])["status"], "succeeded");
        assert_eq!(out[1]["result"]["isError"], true);
        assert!(
            out[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("confirmed in the app")
        );
        assert!(
            out[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not in the current project")
        );
        assert_eq!(out[3]["error"]["code"], -32601);
    }

    #[test]
    fn one_commit_is_capped() {
        let root = temp_root("mcp-cap");
        let s = Studio::open_ephemeral(&root).unwrap();
        let p = demo(&s, "mock-text");
        s.set_policy(p.id, &json!({ "max_commit": -1.0 })).unwrap();
        let plan = s
            .plan(p.id, crate::engine::Scope::default(), "mcp")
            .unwrap();
        let out = session(
            &s,
            p.id,
            &[call(1, "commit_plan", json!({ "plan_id": plan.id }))],
        );
        assert_eq!(out[0]["result"]["isError"], true);
        assert!(
            out[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("over the single-run limit")
        );
        std::fs::remove_dir_all(root).ok();
    }
}
