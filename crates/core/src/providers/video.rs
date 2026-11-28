//! Video generation as submit → poll. `poll` downloads the result as soon as it is done,
//! because vendor URLs expire.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use super::ProviderError;
use super::image::data_uri;
use super::openai::{code_error, status_error, transport_error};

#[derive(Clone, Debug, Default)]
pub struct VideoRequest {
    pub model: String,
    pub prompt: String,
    /// Image-to-video start frame; `None` = text-to-video.
    pub first_frame: Option<PathBuf>,
    pub duration_s: u32,
    /// `9:16` etc.; image-to-video vendors mostly follow the first frame instead.
    pub aspect: String,
    pub width: u32,
    pub height: u32,
    /// Character swap: the reference performance, and `replace` | `animate`.
    pub drive_video: Option<PathBuf>,
    pub mode: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum PollState {
    Pending,
    /// The encoded video (mp4).
    Done(Vec<u8>),
}

pub trait VideoModel: Send + Sync {
    /// Returns the vendor task id.
    fn submit(&self, req: &VideoRequest) -> Result<String, ProviderError>;
    fn poll(&self, task: &str) -> Result<PollState, ProviderError>;
    fn cancel(&self, _task: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// Offline stand-in: `ffmpeg testsrc` at a quarter of the size. Fault injection by model suffix:
/// `ratelimit` (Retry-After 10 min), `fail`, `reject`, `invalid`, `quota`.
pub struct MockVideo;

impl VideoModel for MockVideo {
    fn submit(&self, req: &VideoRequest) -> Result<String, ProviderError> {
        let m = req.model.as_str();
        if m.contains("ratelimit") {
            return Err(ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(600)),
            });
        }
        if m.contains("fail") {
            return Err(ProviderError::Unavailable(String::new()));
        }
        // Rejects until the prompt went through the mock text model's safe rewrite (`[mock] …`).
        if m.contains("reject") && !req.prompt.starts_with("[mock]") {
            return Err(ProviderError::ContentRejected("mock 拒绝".into()));
        }
        if m.contains("invalid") {
            return Err(ProviderError::InvalidParam("mock 参数错误".into()));
        }
        if m.contains("quota") {
            return Err(ProviderError::QuotaExhausted);
        }
        let even = |v: u32| (v / 4).max(16) / 2 * 2;
        Ok(format!(
            "mock:{}:{}:{}",
            req.duration_s,
            even(req.width),
            even(req.height)
        ))
    }

    fn poll(&self, task: &str) -> Result<PollState, ProviderError> {
        let parts: Vec<u32> = task
            .strip_prefix("mock:")
            .map(|t| t.split(':').filter_map(|p| p.parse().ok()).collect())
            .unwrap_or_default();
        let [secs, w, h] = parts[..] else {
            return Err(ProviderError::Other(
                t!("provider.unknown_task", task = task).into(),
            ));
        };
        let out = std::env::temp_dir().join(format!(
            "ads-mock-{}-{}.mp4",
            std::process::id(),
            crate::engine::hash(&[task, &format!("{:?}", std::time::Instant::now())])
        ));
        crate::media::testsrc(&out, secs * 1000, w, h)
            .map_err(|e| ProviderError::Other(format!("{e:#}")))?;
        let bytes = std::fs::read(&out).map_err(|e| ProviderError::Other(e.to_string()));
        std::fs::remove_file(&out).ok();
        Ok(PollState::Done(bytes?))
    }
}

/// OpenAI Videos API and compatible relays / self-hosted wrappers:
/// `POST {base}/videos` (multipart), `GET {base}/videos/{id}`, `GET {base}/videos/{id}/content`.
/// `json` = the relay dialect (Tokvi etc., checked 2026-11): JSON body with `seconds`,
/// `resolution` (`480P`…), `ratio`, and `image` instead of a multipart file.
pub struct OpenAiVideo {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
    json: bool,
}

impl OpenAiVideo {
    pub fn json(base: String, key: Option<String>) -> Self {
        Self {
            json: true,
            ..Self::new(base, key)
        }
    }

    /// The relay JSON body. Image-to-video sends the first frame inline and leaves the ratio to it.
    fn json_body(req: &VideoRequest) -> Result<Value, ProviderError> {
        // KKRICH Seedance (sd_*, docs 2026-08): strict fields, resolution is in the model name, and
        // images must be public HTTPS URLs (no data:), so only text-to-video.
        // shortcut: no first frame until we have a public image host; add `reference_image` then.
        if req.model.starts_with("sd_") {
            if req.first_frame.is_some() {
                return Err(ProviderError::Other(
                    t!("provider.seedance_https_only").into(),
                ));
            }
            return Ok(json!({
                "model": req.model,
                "prompt": req.prompt,
                "duration": req.duration_s,
                "ratio": req.aspect,
                // We dub separately; generated audio would clash.
                "generate_audio": false,
            }));
        }
        // MiniMax-H3 only renders 768P; Wan picks a tier from the short side.
        let resolution = if req.model.starts_with("MiniMax") {
            "768P"
        } else {
            match req.width.min(req.height) {
                0..=480 => "480P",
                481..=720 => "720P",
                _ => "1080P",
            }
        };
        let mut body = json!({
            "model": req.model,
            "prompt": req.prompt,
            "seconds": req.duration_s,
            "resolution": resolution,
        });
        match &req.first_frame {
            // shortcut: inline data URI; the docs only show https URLs. If refused, add an upload step.
            Some(path) => body["image"] = json!(super::image::data_uri(path)?),
            None => body["ratio"] = json!(req.aspect),
        }
        if req.model.starts_with("wan") {
            // We dub separately; generated audio would clash.
            body["audio"] = json!(false);
        }
        Ok(body)
    }

    pub fn new(base: String, key: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .into();
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent,
            json: false,
        }
    }

    fn auth<B>(&self, r: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match self.key.as_deref().filter(|k| !k.is_empty()) {
            Some(key) => r.header("Authorization", format!("Bearer {key}")),
            None => r,
        }
    }

    fn get(&self, path: &str) -> Result<(u16, Vec<u8>), ProviderError> {
        let response = self
            .auth(self.agent.get(format!("{}{path}", self.base)))
            .call()
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .with_config()
            .limit(1 << 30)
            .read_to_vec()
            .map_err(|e| ProviderError::Other(t!("provider.read_failed", error = e).into()))?;
        Ok((status, body))
    }
}

/// `multipart/form-data` body for text fields plus optional files `(name, filename, mime, bytes)`.
pub fn multipart(
    boundary: &str,
    fields: &[(&str, String)],
    files: &[(&str, &str, &str, Vec<u8>)],
) -> Vec<u8> {
    let mut out = vec![];
    for (name, value) in fields {
        out.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    for (name, filename, mime, bytes) in files {
        out.extend(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        ).as_bytes());
        out.extend(bytes);
        out.extend(b"\r\n");
    }
    out.extend(format!("--{boundary}--\r\n").as_bytes());
    out
}

impl VideoModel for OpenAiVideo {
    fn submit(&self, req: &VideoRequest) -> Result<String, ProviderError> {
        if self.json {
            let response = self
                .auth(self.agent.post(format!("{}/videos", self.base)))
                .send_json(&Self::json_body(req)?)
                .map_err(transport_error)?;
            return Self::task_id(response);
        }
        let fields = vec![
            ("model", req.model.clone()),
            ("prompt", req.prompt.clone()),
            ("seconds", req.duration_s.to_string()),
            ("size", format!("{}x{}", req.width, req.height)),
        ];
        let mut files = vec![];
        if let Some(path) = &req.first_frame {
            // The reference must match the output size exactly.
            let img = image::open(path)
                .map_err(|e| {
                    ProviderError::Other(
                        t!("provider.no_first_frame", path = path.display(), error = e).into(),
                    )
                })?
                .resize_to_fill(req.width, req.height, image::imageops::FilterType::Lanczos3);
            files.push((
                "input_reference",
                "first.png",
                "image/png",
                super::image::encode_png(&img)?,
            ));
        }
        let boundary = format!("ads{}", &crate::engine::hash(&[&req.prompt])[..24]);
        let body = multipart(&boundary, &fields, &files);
        let response = self
            .auth(self.agent.post(format!("{}/videos", self.base)))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(&body[..])
            .map_err(transport_error)?;
        Self::task_id(response)
    }

    fn poll(&self, task: &str) -> Result<PollState, ProviderError> {
        self.poll_task(task)
    }
}

impl OpenAiVideo {
    fn task_id(response: ureq::http::Response<ureq::Body>) -> Result<String, ProviderError> {
        let status = response.status().as_u16();
        let text = response
            .into_body()
            .read_to_string()
            .map_err(|e| ProviderError::Other(t!("provider.read_failed", error = e).into()))?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &text, None));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ProviderError::Other(t!("provider.not_json", error = e).into()))?;
        v["id"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| ProviderError::Other(t!("provider.no_task_id").into()))
    }

    fn poll_task(&self, task: &str) -> Result<PollState, ProviderError> {
        let (status, body) = self.get(&format!("/videos/{task}"))?;
        let text = String::from_utf8_lossy(&body);
        if !(200..300).contains(&status) {
            return Err(status_error(status, &text, None));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ProviderError::Other(t!("provider.not_json", error = e).into()))?;
        match v["status"].as_str() {
            Some("completed") => {
                let (status, bytes) = self.get(&format!("/videos/{task}/content"))?;
                if !(200..300).contains(&status) {
                    return Err(status_error(status, &String::from_utf8_lossy(&bytes), None));
                }
                Ok(PollState::Done(bytes))
            }
            Some("failed") => {
                let e = &v["error"];
                let msg = e["message"]
                    .as_str()
                    .map_or_else(|| t!("provider.generation_failed").into(), String::from);
                let code = e["code"].as_str().unwrap_or_default();
                Err(if code.contains("moderation") || code.contains("content") {
                    ProviderError::ContentRejected(msg)
                } else {
                    ProviderError::Other(msg)
                })
            }
            _ => Ok(PollState::Pending),
        }
    }
}

/// The async task APIs of Volcengine Ark Seedance, Kling and Bailian Wan: create a task, poll it,
/// download the result URL. Field names follow each vendor's docs (checked 2026-11):
/// - Seedance: `POST {base}/contents/generations/tasks`, `GET …/tasks/{id}`, `DELETE` cancels a queued task.
///   base e.g. `https://ark.cn-beijing.volces.com/api/v3`.
/// - Kling: `POST {base}/v1/videos/image2video`, `GET …/image2video/{id}`, Bearer API key, `code != 0` is an error.
///   base e.g. `https://api-beijing.klingai.com`.
/// - Wan: `POST {base}/api/v1/services/aigc/video-generation/video-synthesis` with `X-DashScope-Async`,
///   `GET {base}/api/v1/tasks/{id}`. base e.g. `https://dashscope.aliyuncs.com`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Vendor {
    Seedance,
    Kling,
    Wan,
}

pub struct TaskVideo {
    vendor: Vendor,
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl TaskVideo {
    pub fn new(vendor: Vendor, base: String, key: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .into();
        Self {
            vendor,
            base: base.trim_end_matches('/').to_string(),
            key,
            agent,
        }
    }

    /// Bearer key; for Kling an `AccessKey:SecretKey` pair is signed into a short-lived JWT.
    fn auth<B>(&self, r: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match self.key.as_deref().filter(|k| !k.is_empty()) {
            Some(key) => {
                let token = match key.split_once(':') {
                    Some((ak, sk)) if self.vendor == Vendor::Kling => {
                        let now = chrono::Utc::now().timestamp();
                        kling_jwt(ak.trim(), sk.trim(), now)
                    }
                    _ => key.to_string(),
                };
                r.header("Authorization", format!("Bearer {token}"))
            }
            None => r,
        }
    }

    /// JSON reply of a request; non-2xx statuses become `ProviderError`s.
    fn json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, ProviderError> {
        let url = format!("{}{path}", self.base);
        let response = match (method, body) {
            ("POST", Some(body)) => {
                let mut r = self.auth(self.agent.post(&url));
                if self.vendor == Vendor::Wan {
                    r = r.header("X-DashScope-Async", "enable");
                }
                r.send_json(body)
            }
            ("DELETE", _) => self.auth(self.agent.delete(&url)).call(),
            _ => self.auth(self.agent.get(&url)).call(),
        }
        .map_err(transport_error)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = response
            .into_body()
            .read_to_string()
            .map_err(|e| ProviderError::Other(t!("provider.read_failed", error = e).into()))?;
        if !(200..300).contains(&status) {
            return Err(match self.vendor {
                Vendor::Kling => {
                    kling_error(&text).unwrap_or_else(|| status_error(status, &text, retry_after))
                }
                _ => status_error(status, &text, retry_after),
            });
        }
        let v: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .map_err(|e| ProviderError::Other(t!("provider.not_json", error = e).into()))?
        };
        if self.vendor == Vendor::Kling
            && let Some(e) = kling_error(&text)
        {
            return Err(e);
        }
        Ok(v)
    }

    /// Result URLs are public and short-lived: fetched without our key.
    fn download(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
        let response = self.agent.get(url).call().map_err(transport_error)?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(ProviderError::Other(
                t!("provider.download_video_status", status = status).into(),
            ));
        }
        response
            .into_body()
            .with_config()
            .limit(1 << 30)
            .read_to_vec()
            .map_err(|e| ProviderError::Other(t!("provider.download_video", error = e).into()))
    }
}

/// A short video as `data:video/mp4;base64,…`.
pub(super) fn video_data_uri(path: &std::path::Path) -> Result<String, ProviderError> {
    let bytes = std::fs::read(path).map_err(|e| {
        ProviderError::Other(t!("provider.no_ref_video", path = path.display(), error = e).into())
    })?;
    if bytes.len() > 50 << 20 {
        return Err(ProviderError::InvalidParam(
            t!("provider.ref_video_too_big").into(),
        ));
    }
    Ok(format!(
        "data:video/mp4;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// Kling answers `{code, message}`; 0 is success. Codes from the Kling API docs.
fn kling_error(text: &str) -> Option<ProviderError> {
    let v: Value = serde_json::from_str(text).ok()?;
    let code = v["code"].as_i64()?;
    let msg = v["message"].as_str().unwrap_or_default().to_string();
    Some(match code {
        0 => return None,
        1000..=1004 => ProviderError::Auth,
        1100..=1199 => ProviderError::QuotaExhausted,
        1200..=1299 => ProviderError::InvalidParam(msg),
        1300 | 1301 => ProviderError::ContentRejected(msg),
        1302 | 1303 => ProviderError::RateLimited { retry_after: None },
        5000..=5999 => ProviderError::Unavailable(String::new()),
        _ => ProviderError::Other(t!("provider.kling_error", code = code, message = msg).into()),
    })
}

/// A task that ended without a video.
fn task_failed(code: &str, message: &str) -> ProviderError {
    let failed = t!("provider.generation_failed");
    let message = if message.is_empty() { &failed } else { message };
    code_error(code, message)
        .unwrap_or_else(|| ProviderError::Other(format!("{message}（{code}）")))
}

impl VideoModel for TaskVideo {
    fn submit(&self, req: &VideoRequest) -> Result<String, ProviderError> {
        let s = |v: &Value| v.as_str().map(String::from);
        let id = match self.vendor {
            Vendor::Seedance => {
                let mut content = vec![json!({ "type": "text", "text": req.prompt })];
                if let Some(f) = &req.first_frame {
                    content.push(json!({ "type": "image_url", "image_url": { "url": data_uri(f)? }, "role": "first_frame" }));
                }
                let body = json!({
                    "model": req.model,
                    "content": content,
                    // The first frame already has the project's aspect.
                    "ratio": if req.first_frame.is_some() { "adaptive" } else { req.aspect.as_str() },
                    "duration": req.duration_s,
                    "resolution": "720p",
                    "watermark": false,
                });
                s(&self.json("POST", "/contents/generations/tasks", Some(&body))?["id"])
            }
            Vendor::Kling => {
                let mut body = json!({
                    "model_name": req.model,
                    "prompt": req.prompt,
                    "duration": req.duration_s.to_string(),
                    "mode": "std",
                });
                let path = match &req.first_frame {
                    Some(f) => {
                        // Raw base64: Kling rejects the `data:` prefix.
                        let bytes = std::fs::read(f).map_err(|e| {
                            ProviderError::Other(
                                t!("provider.no_first_frame", path = f.display(), error = e).into(),
                            )
                        })?;
                        body["image"] =
                            json!(base64::engine::general_purpose::STANDARD.encode(bytes));
                        "/v1/videos/image2video"
                    }
                    None => {
                        body["aspect_ratio"] = json!(req.aspect);
                        "/v1/videos/text2video"
                    }
                };
                // The poll path differs by kind, so it travels in the task id.
                s(&self.json("POST", path, Some(&body))?["data"]["task_id"])
                    .map(|id| format!("{}/{id}", &path["/v1/videos/".len()..]))
            }
            // Wan video person swap / image animation (wan2.2-animate-mix / -move): person image + reference video,
            // no prompt; output follows the reference. Official API wants public URLs; files are
            // sent as data URIs, which works only where the service (or relay) accepts them.
            // shortcut: no upload endpoint yet for services that insist on http(s) URLs.
            Vendor::Wan if req.drive_video.is_some() => {
                let image = req.first_frame.as_ref().ok_or_else(|| {
                    ProviderError::InvalidParam(t!("provider.no_person_image").into())
                })?;
                let video = req.drive_video.as_ref().ok_or_else(|| {
                    ProviderError::InvalidParam(t!("provider.no_reference_video").into())
                })?;
                let body = json!({
                    "model": req.model,
                    "input": { "image_url": data_uri(image)?, "video_url": video_data_uri(video)?, "watermark": false },
                    "parameters": { "mode": if req.model.contains("pro") { "wan-pro" } else { "wan-std" } },
                });
                s(&self.json(
                    "POST",
                    "/api/v1/services/aigc/image2video/video-synthesis",
                    Some(&body),
                )?["output"]["task_id"])
            }
            Vendor::Wan => {
                let mut input = json!({ "prompt": req.prompt });
                if let Some(f) = &req.first_frame {
                    input["img_url"] = json!(data_uri(f)?);
                }
                let body = json!({
                    "model": req.model,
                    "input": input,
                    "parameters": { "resolution": "720P", "duration": req.duration_s, "watermark": false },
                });
                s(&self.json(
                    "POST",
                    "/api/v1/services/aigc/video-generation/video-synthesis",
                    Some(&body),
                )?["output"]["task_id"])
            }
        };
        id.ok_or_else(|| ProviderError::Other(t!("provider.no_task_id").into()))
    }

    fn poll(&self, task: &str) -> Result<PollState, ProviderError> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let (status, url, code, message) = match self.vendor {
            Vendor::Seedance => {
                let v = self.json("GET", &format!("/contents/generations/tasks/{task}"), None)?;
                let st = match v["status"].as_str() {
                    Some("succeeded") => "done",
                    Some("failed" | "expired" | "cancelled") => "failed",
                    _ => "pending",
                };
                (
                    st,
                    text(&v["content"]["video_url"]),
                    text(&v["error"]["code"]),
                    text(&v["error"]["message"]),
                )
            }
            Vendor::Kling => {
                let v = self.json("GET", &format!("/v1/videos/{task}"), None)?;
                let d = &v["data"];
                let st = match d["task_status"].as_str() {
                    Some("succeed") => "done",
                    Some("failed") => "failed",
                    _ => "pending",
                };
                (
                    st,
                    text(&d["task_result"]["videos"][0]["url"]),
                    String::new(),
                    text(&d["task_status_msg"]),
                )
            }
            Vendor::Wan => {
                let v = self.json("GET", &format!("/api/v1/tasks/{task}"), None)?;
                let o = &v["output"];
                let st = match o["task_status"].as_str() {
                    Some("SUCCEEDED") => "done",
                    Some("FAILED" | "CANCELED" | "UNKNOWN") => "failed",
                    _ => "pending",
                };
                // Text-to-video puts the link at output.video_url, person swap at output.results.video_url.
                let url = o["video_url"]
                    .as_str()
                    .or(o["results"]["video_url"].as_str())
                    .unwrap_or_default();
                (st, url.to_string(), text(&o["code"]), text(&o["message"]))
            }
        };
        match status {
            "done" if url.is_empty() => {
                Err(ProviderError::Other(t!("provider.no_video_url").into()))
            }
            "done" => Ok(PollState::Done(self.download(&url)?)),
            "failed" => Err(task_failed(&code, &message)),
            _ => Ok(PollState::Pending),
        }
    }

    fn cancel(&self, task: &str) -> Result<(), ProviderError> {
        if self.vendor == Vendor::Seedance {
            self.json(
                "DELETE",
                &format!("/contents/generations/tasks/{task}"),
                None,
            )?;
        }
        Ok(())
    }
}

/// Kling's legacy AK/SK auth: an HS256 JWT `{iss: ak, exp: now + 30 min, nbf: now - 5 s}`.
fn kling_jwt(ak: &str, sk: &str, now: i64) -> String {
    use base64::Engine as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let header = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
    let claims = b64(json!({ "iss": ak, "exp": now + 1800, "nbf": now - 5 })
        .to_string()
        .as_bytes());
    let signing = format!("{header}.{claims}");
    format!(
        "{signing}.{}",
        b64(&hmac_sha256(sk.as_bytes(), signing.as_bytes()))
    )
}

/// RFC 2104 HMAC over SHA-256.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.map(|x| x ^ b);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kling_ak_sk_signs_an_hs256_jwt() {
        // RFC 4231 test case 2.
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let jwt = kling_jwt("ak", "sk", 1_000_000);
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        use base64::Engine as _;
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .unwrap();
        let claims: Value = serde_json::from_slice(&claims).unwrap();
        assert_eq!(
            claims,
            json!({ "iss": "ak", "exp": 1_001_800, "nbf": 999_995 })
        );
    }

    use crate::providers::test_http::serve;

    fn i2v(model: &str) -> VideoRequest {
        let path =
            std::env::temp_dir().join(format!("ads-first-{}-{model}.png", std::process::id()));
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4));
        std::fs::write(&path, super::super::image::encode_png(&img).unwrap()).unwrap();
        VideoRequest {
            model: model.into(),
            prompt: "推近".into(),
            first_frame: Some(path),
            duration_s: 5,
            aspect: "9:16".into(),
            width: 720,
            height: 1280,
            ..Default::default()
        }
    }

    #[test]
    fn seedance_create_poll_download() {
        let (root, server) = serve(vec![
            (200, r#"{"id":"cgt-1"}"#),
            (200, r#"{"id":"cgt-1","status":"running"}"#),
            (
                200,
                r#"{"status":"succeeded","content":{"video_url":"{root}/v.mp4"}}"#,
            ),
            (200, "MP4"),
        ]);
        let v = TaskVideo::new(Vendor::Seedance, format!("{root}/api/v3"), Some("k".into()));
        let task = v.submit(&i2v("doubao-seedance-2-0-260128")).unwrap();
        assert_eq!(task, "cgt-1");
        assert_eq!(v.poll(&task).unwrap(), PollState::Pending);
        assert_eq!(v.poll(&task).unwrap(), PollState::Done(b"MP4".to_vec()));
        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /api/v3/contents/generations/tasks "));
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer k")
        );
        for part in [
            r#""role":"first_frame""#,
            "data:image/png;base64,",
            r#""ratio":"adaptive""#,
            r#""duration":5"#,
        ] {
            assert!(reqs[0].contains(part), "{part} in {}", reqs[0]);
        }
        assert!(reqs[1].starts_with("GET /api/v3/contents/generations/tasks/cgt-1 "));
        assert!(
            !reqs[3].to_ascii_lowercase().contains("authorization"),
            "no key to the CDN"
        );
    }

    #[test]
    fn kling_create_poll_download() {
        let (root, server) = serve(vec![
            (
                200,
                r#"{"code":0,"message":"SUCCEED","data":{"task_id":"t1","task_status":"submitted"}}"#,
            ),
            (
                200,
                r#"{"code":0,"data":{"task_status":"succeed","task_result":{"videos":[{"url":"{root}/v.mp4"}]}}}"#,
            ),
            (200, "MP4"),
        ]);
        let v = TaskVideo::new(Vendor::Kling, root, Some("k".into()));
        let task = v.submit(&i2v("kling-v2-5-turbo")).unwrap();
        assert_eq!(task, "image2video/t1");
        assert_eq!(v.poll(&task).unwrap(), PollState::Done(b"MP4".to_vec()));
        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /v1/videos/image2video "));
        assert!(reqs[0].contains(r#""duration":"5""#) && reqs[0].contains(r#""image":"iVBOR"#));
        assert!(reqs[1].starts_with("GET /v1/videos/image2video/t1 "));
        assert_eq!(
            kling_error(r#"{"code":1301,"message":"risk"}"#),
            Some(ProviderError::ContentRejected("risk".into()))
        );
        assert_eq!(
            kling_error(r#"{"code":1303,"message":"busy"}"#),
            Some(ProviderError::RateLimited { retry_after: None })
        );
    }

    #[test]
    fn wan_async_header_and_failed_task() {
        let (root, server) = serve(vec![
            (
                200,
                r#"{"output":{"task_id":"w1","task_status":"PENDING"},"request_id":"r"}"#,
            ),
            (
                200,
                r#"{"output":{"task_status":"FAILED","code":"DataInspectionFailed","message":"bad"}}"#,
            ),
        ]);
        let v = TaskVideo::new(Vendor::Wan, root, Some("k".into()));
        let task = v.submit(&i2v("wan2.6-i2v-flash")).unwrap();
        assert_eq!(task, "w1");
        assert_eq!(
            v.poll(&task),
            Err(ProviderError::ContentRejected("bad".into()))
        );
        let reqs = server.join().unwrap();
        assert!(
            reqs[0].starts_with("POST /api/v1/services/aigc/video-generation/video-synthesis ")
        );
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("x-dashscope-async: enable")
        );
        assert!(reqs[0].contains(r#""img_url":"data:image/png;base64,"#));
        assert!(reqs[1].starts_with("GET /api/v1/tasks/w1 "));
    }

    #[test]
    fn wan_animate_mix_sends_both_files_and_reads_results_url() {
        let (root, server) = serve(vec![
            (
                200,
                r#"{"output":{"task_id":"m1","task_status":"PENDING"}}"#,
            ),
            (
                200,
                r#"{"output":{"task_status":"SUCCEEDED","results":{"video_url":"{root}/out.mp4"}}}"#,
            ),
            (200, "MP4"),
        ]);
        let v = TaskVideo::new(Vendor::Wan, format!("{root}/qwen"), Some("k".into()));
        let mut req = i2v("wan2.2-animate-mix");
        let drive = std::env::temp_dir().join(format!("ads-drive-{}.mp4", std::process::id()));
        std::fs::write(&drive, b"fake mp4").unwrap();
        req.drive_video = Some(drive);
        req.mode = Some("replace".into());
        let task = v.submit(&req).unwrap();
        assert_eq!(v.poll(&task).unwrap(), PollState::Done(b"MP4".to_vec()));
        let reqs = server.join().unwrap();
        assert!(
            reqs[0].starts_with("POST /qwen/api/v1/services/aigc/image2video/video-synthesis ")
        );
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("x-dashscope-async: enable")
        );
        for part in [
            r#""image_url":"data:image/png;base64,"#,
            r#""video_url":"data:video/mp4;base64,"#,
            r#""mode":"wan-std""#,
        ] {
            assert!(reqs[0].contains(part), "{part} in {}", reqs[0]);
        }
        assert!(
            !reqs[0].contains("\"prompt\""),
            "animate-mix takes no prompt"
        );
        assert!(reqs[1].starts_with("GET /qwen/api/v1/tasks/m1 "));
    }

    #[test]
    fn videos_json_relay_dialect() {
        let (root, server) = serve(vec![
            (200, r#"{"id":"task_1","status":"queued"}"#),
            (200, r#"{"id":"task_1","status":"in_progress"}"#),
            (200, r#"{"id":"task_1","status":"completed"}"#),
            (200, "MP4"),
            (200, r#"{"id":"task_2","status":"queued"}"#),
        ]);
        let v = OpenAiVideo::json(format!("{root}/v1"), Some("k".into()));
        let task = v.submit(&i2v("wan3.0-video-prime")).unwrap();
        assert_eq!(v.poll(&task).unwrap(), PollState::Pending);
        assert_eq!(v.poll(&task).unwrap(), PollState::Done(b"MP4".to_vec()));
        let mut t2v = i2v("MiniMax-H3");
        t2v.first_frame = None;
        v.submit(&t2v).unwrap();
        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /v1/videos "));
        for part in [
            r#""seconds":5"#,
            r#""resolution":"720P""#,
            r#""image":"data:image/png;base64,"#,
            r#""audio":false"#,
        ] {
            assert!(reqs[0].contains(part), "{part} in {}", reqs[0]);
        }
        assert!(!reqs[0].contains("\"ratio\""), "i2v follows the image");
        assert!(reqs[1].starts_with("GET /v1/videos/task_1 "));
        assert!(reqs[3].starts_with("GET /v1/videos/task_1/content "));
        assert!(
            reqs[4].contains(r#""resolution":"768P""#) && reqs[4].contains(r#""ratio":"9:16""#)
        );
        assert!(!reqs[4].contains("audio"));
    }

    #[test]
    fn videos_json_kkrich_seedance() {
        let mut t2v = i2v("sd_2.0_fast_special_720p");
        assert!(
            OpenAiVideo::json_body(&t2v).is_err(),
            "no data: first frames"
        );
        t2v.first_frame = None;
        let body = OpenAiVideo::json_body(&t2v).unwrap();
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(keys.len(), 5, "only documented fields: {body}");
        assert_eq!(
            (body["duration"].as_u64(), body["generate_audio"].as_bool()),
            (Some(5), Some(false))
        );
        assert_eq!(body["ratio"], t2v.aspect.as_str());
    }

    /// Real vendors, one short clip each; billed. Set ADS_SMOKE_<VENDOR>_{BASE,KEY,MODEL}
    /// (VENDOR = SEEDANCE | KLING | WAN | OPENAI_VIDEO | VIDEOS_JSON) and run `cargo test -- --ignored smoke`.
    #[test]
    #[ignore]
    fn smoke_real_vendors() {
        for (name, protocol) in [
            ("SEEDANCE", "seedance"),
            ("KLING", "kling"),
            ("WAN", "wan"),
            ("OPENAI_VIDEO", "openai_video"),
            ("VIDEOS_JSON", "videos_json"),
        ] {
            let var = |k: &str| std::env::var(format!("ADS_SMOKE_{name}_{k}")).ok();
            let (Some(base), Some(key), Some(model)) = (var("BASE"), var("KEY"), var("MODEL"))
            else {
                continue;
            };
            let account = crate::model::Account {
                id: 0,
                name: name.into(),
                protocol: protocol.into(),
                base_url: Some(base),
                key_ref: None,
                models: vec![model.clone()],
                max_concurrency: 1,
                enabled: true,
            };
            let client = super::super::video_model(&account, Some(key)).unwrap();
            let mut req = i2v(&model);
            let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                720,
                1280,
                image::Rgb([90, 120, 160]),
            ));
            img.save(req.first_frame.as_ref().unwrap()).unwrap();
            req.prompt = "蓝色墙面，镜头缓缓推近".into();
            req.duration_s = match protocol {
                "openai_video" => 4,
                // wan3.0 bills per second and takes 2 s; H3 needs at least 4.
                "videos_json" if model.starts_with("wan") => 2,
                "videos_json" => 4,
                _ => 5,
            };
            let task = client
                .submit(&req)
                .unwrap_or_else(|e| panic!("{name} submit: {e}"));
            let bytes = loop {
                match client
                    .poll(&task)
                    .unwrap_or_else(|e| panic!("{name} poll: {e}"))
                {
                    PollState::Done(b) => break b,
                    PollState::Pending => std::thread::sleep(Duration::from_secs(10)),
                }
            };
            assert!(bytes.len() > 1000, "{name}: {} bytes", bytes.len());
            let out = std::env::temp_dir().join(format!("ads-smoke-{protocol}.mp4"));
            std::fs::write(&out, bytes).unwrap();
            eprintln!("{name}: {}", out.display());
        }
    }

    /// Wan video person swap against a real service or relay; billed. Needs real files, because the service
    /// checks the image shows a person: ADS_SMOKE_WAN_{BASE,KEY}, ADS_SMOKE_WAN_REMAKE_MODEL
    /// (e.g. wan2.2-animate-mix), ADS_SMOKE_WAN_IMAGE (one person, front), ADS_SMOKE_WAN_VIDEO (2–30 s).
    #[test]
    #[ignore]
    fn smoke_wan_animate() {
        let var = |k: &str| {
            std::env::var(format!("ADS_SMOKE_WAN_{k}"))
                .unwrap_or_else(|_| panic!("set ADS_SMOKE_WAN_{k}"))
        };
        let v = TaskVideo::new(Vendor::Wan, var("BASE"), Some(var("KEY")));
        let req = VideoRequest {
            model: var("REMAKE_MODEL"),
            first_frame: Some(var("IMAGE").into()),
            drive_video: Some(var("VIDEO").into()),
            mode: Some("replace".into()),
            ..Default::default()
        };
        let task = v.submit(&req).unwrap_or_else(|e| panic!("submit: {e}"));
        let bytes = loop {
            match v.poll(&task).unwrap_or_else(|e| panic!("poll: {e}")) {
                PollState::Done(b) => break b,
                PollState::Pending => std::thread::sleep(Duration::from_secs(15)),
            }
        };
        let out = std::env::temp_dir().join("ads-smoke-wan-animate.mp4");
        std::fs::write(&out, bytes).unwrap();
        eprintln!("{}", out.display());
    }

    #[test]
    fn multipart_layout() {
        let body = multipart(
            "B",
            &[("model", "sora-2".into())],
            &[("input_reference", "f.png", "image/png", vec![1, 2])],
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(
            "--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nsora-2\r\n"
        ));
        assert!(text.contains("name=\"input_reference\"; filename=\"f.png\"\r\nContent-Type: image/png\r\n\r\n\u{1}\u{2}\r\n"));
        assert!(text.ends_with("--B--\r\n"));
    }

    #[test]
    fn mock_faults() {
        let req = |m: &str| VideoRequest {
            model: m.into(),
            duration_s: 5,
            width: 720,
            height: 1280,
            ..Default::default()
        };
        assert!(matches!(
            MockVideo.submit(&req("mock-video-ratelimit")),
            Err(ProviderError::RateLimited { .. })
        ));
        assert_eq!(
            MockVideo.submit(&req("mock-video")).unwrap(),
            "mock:5:180:320"
        );
    }
}
