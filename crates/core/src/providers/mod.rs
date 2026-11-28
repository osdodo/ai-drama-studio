//! Model adapters: `chat()` for LLMs, image generation, and submit/poll video.

pub mod image;
mod mock;
mod openai;
pub mod speech;
pub mod video;

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::Account;

/// Every adapter maps vendor errors onto this; routing only ever sees these cases.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderError {
    RateLimited {
        retry_after: Option<Duration>,
    },
    /// 5xx and the like; carries what the service said (may be empty).
    Unavailable(String),
    Timeout,
    ContentRejected(String),
    InvalidParam(String),
    QuotaExhausted,
    Auth,
    Other(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited { .. } => write!(f, "{}", t!("provider.rate_limited")),
            Self::Unavailable(m) if m.is_empty() => write!(f, "{}", t!("provider.unavailable")),
            Self::Unavailable(m) => write!(f, "{}", t!("provider.unavailable_msg", message = m)),
            Self::Timeout => write!(f, "{}", t!("provider.timeout")),
            Self::ContentRejected(m) => {
                write!(f, "{}", t!("provider.content_rejected", message = m))
            }
            Self::InvalidParam(m) => write!(f, "{}", t!("provider.invalid_param", message = m)),
            Self::QuotaExhausted => write!(f, "{}", t!("provider.quota")),
            Self::Auth => write!(f, "{}", t!("provider.auth")),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    /// Stored as `jobs.error_kind` and `provider_calls.error_kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "rate_limited",
            Self::Unavailable(_) => "unavailable",
            Self::Timeout => "timeout",
            Self::ContentRejected(_) => "content_rejected",
            Self::InvalidParam(_) => "invalid_param",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Auth => "auth",
            Self::Other(_) => "error",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Assistant messages that call tools (OpenAI shape, kept as sent back to the model).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// `role = tool`: which call this answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// One function call requested by the model; `arguments` is parsed JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            ..Default::default()
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// Name of the structured output the caller expects (e.g. `creative`). Mock answers with a
    /// fixture for it; real models get the schema in the prompt instead.
    pub output: Option<&'static str>,
    /// Images for vision models, attached to the last user message in order.
    pub images: Vec<std::path::PathBuf>,
    /// Tools the model may call: (name, description, JSON Schema of the arguments).
    pub tools: Vec<(String, String, serde_json::Value)>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatResponse {
    pub content: String,
    pub usage: Option<Usage>,
    pub tool_calls: Vec<ToolCall>,
}

pub trait TextModel: Send + Sync {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, ProviderError>;
}

/// The text client for an account's protocol. `key` is the secret read from the keychain.
pub fn text_model(
    account: &Account,
    key: Option<String>,
) -> Result<Box<dyn TextModel>, ProviderError> {
    match account.protocol.as_str() {
        "mock" => Ok(Box::new(mock::Mock)),
        "openai" => {
            let base = account
                .base_url
                .clone()
                .filter(|u| !u.trim().is_empty())
                .ok_or_else(|| ProviderError::InvalidParam(t!("provider.no_base_url").into()))?;
            Ok(Box::new(openai::OpenAi::new(base, key)))
        }
        other => Err(ProviderError::InvalidParam(
            t!("provider.unsupported_protocol", protocol = other).into(),
        )),
    }
}

/// Image client for an account's protocol.
pub fn image_model(
    account: &Account,
    key: Option<String>,
) -> Result<Box<dyn image::ImageModel>, ProviderError> {
    match account.protocol.as_str() {
        "mock" => Ok(Box::new(image::MockImage)),
        "openai_image" => Ok(Box::new(image::Seedream::openai(base_url(account)?, key))),
        "seedream" => {
            let base = account
                .base_url
                .clone()
                .filter(|u| !u.trim().is_empty())
                .ok_or_else(|| ProviderError::InvalidParam(t!("provider.no_base_url").into()))?;
            Ok(Box::new(image::Seedream::new(base, key)))
        }
        other => Err(ProviderError::InvalidParam(
            t!("provider.no_image", protocol = other).into(),
        )),
    }
}

/// Speech client for an account's protocol.
pub fn speech_model(
    account: &Account,
    key: Option<String>,
) -> Result<Box<dyn speech::SpeechModel>, ProviderError> {
    match account.protocol.as_str() {
        "mock" => Ok(Box::new(speech::MockSpeech)),
        "openai_speech" => Ok(Box::new(speech::OpenAiSpeech::new(base_url(account)?, key))),
        "volc_speech" => Ok(Box::new(speech::VolcSpeech::new(base_url(account)?, key))),
        "dashscope_speech" => Ok(Box::new(speech::DashScopeSpeech::new(
            base_url(account)?,
            key,
        ))),
        "mimo_speech" => Ok(Box::new(speech::MimoSpeech::new(base_url(account)?, key))),
        other => Err(ProviderError::InvalidParam(
            t!("provider.no_speech", protocol = other).into(),
        )),
    }
}

fn base_url(account: &Account) -> Result<String, ProviderError> {
    account
        .base_url
        .clone()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| ProviderError::InvalidParam(t!("provider.no_base_url").into()))
}

/// Video client for an account's protocol.
pub fn video_model(
    account: &Account,
    key: Option<String>,
) -> Result<Box<dyn video::VideoModel>, ProviderError> {
    use video::{TaskVideo, Vendor};
    let base = || {
        account
            .base_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| ProviderError::InvalidParam(t!("provider.no_base_url").into()))
    };
    match account.protocol.as_str() {
        "mock" => Ok(Box::new(video::MockVideo)),
        "openai_video" => Ok(Box::new(video::OpenAiVideo::new(base()?, key))),
        "videos_json" => Ok(Box::new(video::OpenAiVideo::json(base()?, key))),
        "seedance" => Ok(Box::new(TaskVideo::new(Vendor::Seedance, base()?, key))),
        "kling" => Ok(Box::new(TaskVideo::new(Vendor::Kling, base()?, key))),
        "wan" => Ok(Box::new(TaskVideo::new(Vendor::Wan, base()?, key))),
        other => Err(ProviderError::InvalidParam(
            t!("provider.no_video", protocol = other).into(),
        )),
    }
}

#[cfg(test)]
pub(crate) mod test_http {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use serde_json::Value;

    /// Serves canned replies in order, one connection each; returns the requests received.
    /// `{root}` in a reply becomes the server's address.
    pub fn serve(
        replies: Vec<(u16, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let r = root.clone();
        let handle = std::thread::spawn(move || {
            let mut seen = vec![];
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0);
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
                let mut req = vec![0; len];
                reader.read_exact(&mut req).unwrap();
                let body = body.replace("{root}", &r);
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                // Compact JSON bodies so tests can look for `"k":"v"`.
                let req = serde_json::from_slice::<Value>(&req).map_or_else(
                    |_| String::from_utf8_lossy(&req).into_owned(),
                    |v| v.to_string(),
                );
                seen.push(head + &req);
            }
            seen
        });
        (root, handle)
    }
}
