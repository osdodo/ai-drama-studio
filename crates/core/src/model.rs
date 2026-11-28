use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    pub id: i64,
    pub title: String,
    /// `drama` | `short`
    pub format: String,
    pub logline: Option<String>,
    /// Uploaded novel text. Kept out of JSON: it can be 100,000 characters.
    #[serde(skip)]
    #[schemars(skip)]
    pub source_text: Option<String>,
    pub aspect_ratio: String,
    /// Key into `data/styles.toml`.
    pub style_key: Option<String>,
    /// Extra style words appended to every image prompt.
    pub style_custom: Option<String>,
    /// Routing preset, budget, `keyframe` (single | grid), etc.
    pub policy: serde_json::Value,
    pub folder: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct NewProject {
    pub title: String,
    /// `drama` (default)
    #[serde(default)]
    pub format: Option<String>,
    /// One-line description (the drama's logline)
    #[serde(default)]
    pub logline: Option<String>,
    /// Novel text to adapt, at most 100,000 characters
    #[serde(default)]
    pub source_text: Option<String>,
    /// Default `9:16`
    #[serde(default)]
    pub aspect_ratio: Option<String>,
}

/// A model service endpoint. The key itself lives in the system keychain, never here.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub id: i64,
    pub name: String,
    /// A key of `PROTOCOLS`, e.g. `openai` (OpenAI-compatible chat/completions), `seedream` (image), `kling` (video)
    pub protocol: String,
    pub base_url: Option<String>,
    pub key_ref: Option<String>,
    /// Model ids this account serves.
    pub models: Vec<String>,
    pub max_concurrency: i64,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct NewAccount {
    pub name: String,
    pub protocol: String,
    pub base_url: Option<String>,
    /// Stored in the keychain; `None` or empty means no key.
    pub api_key: Option<String>,
    pub models: Vec<String>,
}

/// Protocols offered in settings; `protocol.<key>` in `locales/` names them.
pub const PROTOCOLS: &[&str] = &[
    "openai",
    "openai_speech",
    "volc_speech",
    "dashscope_speech",
    "mimo_speech",
    "openai_image",
    "seedream",
    "seedance",
    "kling",
    "wan",
    "openai_video",
    "videos_json",
];

/// Protocol of the built-in mock models: tests and screenshots only, never offered in the GUI.
pub const MOCK_PROTOCOL: &str = "mock";

/// Protocols that serve each capability. Mock serves everything.
pub const TEXT_PROTOCOLS: &[&str] = &["openai", "mock"];
/// Protocols that only speak (voice-over); any model they name is a speech model.
pub const SPEECH_PROTOCOLS: &[&str] = &[
    "openai_speech",
    "volc_speech",
    "dashscope_speech",
    "mimo_speech",
];
pub const IMAGE_PROTOCOLS: &[&str] = &["seedream", "openai_image", "mock"];
