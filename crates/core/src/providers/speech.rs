//! Text to speech. Returns encoded audio (WAV or MP3); callers re-encode with ffmpeg.

use std::time::Duration;

use serde_json::json;

use super::ProviderError;
use super::openai::{status_error, transport_error};

#[derive(Clone, Debug, Default)]
pub struct SpeechRequest {
    pub model: String,
    pub text: String,
    /// Vendor voice name; `None` = the vendor default.
    pub voice: Option<String>,
    /// 1.0 = normal.
    pub speed: f32,
}

pub trait SpeechModel: Send + Sync {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError>;
}

/// Offline stand-in: a tone lasting 180 ms per character (at least 0.6 s), pitch from the voice.
/// Model names containing `fail` answer `Unavailable`.
pub struct MockSpeech;

impl SpeechModel for MockSpeech {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError> {
        if req.model.contains("fail") {
            return Err(ProviderError::Unavailable(String::new()));
        }
        let ms = (req.text.chars().count() as u32 * 180).max(600);
        let h = crate::engine::hash(&[req.voice.as_deref().unwrap_or("")]);
        let freq = 220 + u32::from_str_radix(&h[..2], 16).unwrap_or(0);
        let out = std::env::temp_dir().join(format!(
            "ads-tts-{}-{}.wav",
            std::process::id(),
            crate::engine::hash(&[&req.text, &format!("{:?}", std::time::Instant::now())])
        ));
        crate::media::tone(&out, ms, freq).map_err(|e| ProviderError::Other(format!("{e:#}")))?;
        let bytes = std::fs::read(&out).map_err(|e| ProviderError::Other(e.to_string()));
        std::fs::remove_file(&out).ok();
        bytes
    }
}

/// OpenAI-compatible `POST {base}/audio/speech` → MP3.
pub struct OpenAiSpeech {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl OpenAiSpeech {
    pub fn new(base: String, key: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent: agent(),
        }
    }
}

impl SpeechModel for OpenAiSpeech {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError> {
        let body = json!({
            "model": req.model,
            "input": req.text,
            "voice": req.voice.as_deref().unwrap_or("alloy"),
            "speed": req.speed,
            "response_format": "mp3",
        });
        let mut request = self.agent.post(format!("{}/audio/speech", self.base));
        if let Some(key) = self.key.as_deref().filter(|k| !k.is_empty()) {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        read(request.send_json(&body).map_err(transport_error)?)
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into()
}

/// Reads a reply body (up to 64 MB) and turns a non-2xx status into a `ProviderError`.
fn read(response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, ProviderError> {
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .with_config()
        .limit(64 << 20)
        .read_to_vec()
        .map_err(|e| ProviderError::Other(t!("provider.read_failed", error = e).into()))?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &String::from_utf8_lossy(&bytes), None));
    }
    Ok(bytes)
}

/// Volcengine Doubao TTS, V3 HTTP Chunked one-shot (`POST {base}/api/v3/tts/unidirectional`,
/// base `https://openspeech.bytedance.com`). The model is the `X-Api-Resource-Id`
/// (`seed-tts-2.0`, `seed-tts-1.0`, `seed-icl-2.0`…), the voice the `speaker`. The key is the
/// new console's API Key, or `AppID:AccessToken` from the old console.
pub struct VolcSpeech {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl VolcSpeech {
    pub fn new(base: String, key: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent: agent(),
        }
    }
}

impl SpeechModel for VolcSpeech {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError> {
        use base64::Engine as _;
        // A speaker that every account of the resource can use; others need `voice` set.
        let speaker = match (req.voice.as_deref(), req.model.as_str()) {
            (Some(v), _) => v,
            (None, "seed-tts-2.0") => "zh_female_vv_uranus_bigtts",
            (None, m) if m.starts_with("seed-tts-1.0") => "zh_female_shuangkuaisisi_moon_bigtts",
            (None, _) => {
                return Err(ProviderError::InvalidParam(
                    t!("provider.voice_clone_needs_voice").into(),
                ));
            }
        };
        let body = json!({
            "user": { "uid": "ai-drama-studio" },
            "req_params": {
                "text": req.text,
                "speaker": speaker,
                // [-50, 100]: 0 = normal, 100 = 2×, -50 = 0.5×.
                "audio_params": { "format": "mp3", "sample_rate": 24000,
                    "speech_rate": ((req.speed - 1.0) * 100.0).round().clamp(-50.0, 100.0) as i32 },
            },
        });
        let mut request = self
            .agent
            .post(format!("{}/api/v3/tts/unidirectional", self.base))
            .header("X-Api-Resource-Id", &req.model);
        let key = self.key.as_deref().unwrap_or_default();
        request = match key.split_once(':') {
            Some((app, token)) => request
                .header("X-Api-App-Id", app)
                .header("X-Api-Access-Key", token),
            None => request.header("X-Api-Key", key),
        };
        let bytes = read(request.send_json(&body).map_err(transport_error)?)?;
        // The body is a run of JSON objects; audio pieces carry base64 in `data`.
        let mut audio = vec![];
        for item in serde_json::Deserializer::from_slice(&bytes).into_iter::<serde_json::Value>() {
            let item = item
                .map_err(|e| ProviderError::Other(t!("provider.bad_format", error = e).into()))?;
            let code = item["code"].as_i64().unwrap_or(0);
            if code != 0 && code != 20_000_000 {
                let message = item["message"].as_str().unwrap_or_default();
                return Err(if code == 45_000_000 || message.contains("permission") {
                    ProviderError::InvalidParam(
                        t!("provider.voice_unavailable", message = message).into(),
                    )
                } else if message.contains("quota") {
                    ProviderError::RateLimited { retry_after: None }
                } else {
                    ProviderError::Other(
                        t!("provider.volc_error", code = code, message = message).into(),
                    )
                });
            }
            if let Some(data) = item["data"].as_str() {
                audio.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|e| {
                            ProviderError::Other(t!("provider.audio_decode", error = e).into())
                        })?,
                );
            }
        }
        if audio.is_empty() {
            return Err(ProviderError::Other(t!("provider.volc_no_audio").into()));
        }
        Ok(audio)
    }
}

/// Alibaba Cloud Bailian (DashScope) non-realtime TTS (base `https://dashscope.aliyuncs.com` or the workspace domain).
/// CosyVoice / Qwen-Audio-TTS go to `audio/tts/SpeechSynthesizer`, Qwen3-TTS to
/// `aigc/multimodal-generation/generation`; both answer with `output.audio.url`, fetched here.
pub struct DashScopeSpeech {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl DashScopeSpeech {
    pub fn new(base: String, key: Option<String>) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            base: base.strip_suffix("/api/v1").unwrap_or(base).to_string(),
            key,
            agent: agent(),
        }
    }
}

impl SpeechModel for DashScopeSpeech {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError> {
        let m = req.model.as_str();
        let qwen3 = m.starts_with("qwen3-tts") || m.starts_with("qwen-tts");
        // System voices from the Bailian voice lists, one per model family.
        let voice = req.voice.as_deref().unwrap_or(if qwen3 {
            "Cherry"
        } else if m.starts_with("qwen-audio") {
            "longanhuan_v3.1"
        } else if m == "cosyvoice-v2" {
            "longxiaochun_v2"
        } else {
            "longanyang"
        });
        let (path, input) = if qwen3 {
            (
                "aigc/multimodal-generation/generation",
                json!({ "text": req.text, "voice": voice }),
            )
        } else {
            (
                "audio/tts/SpeechSynthesizer",
                json!({ "text": req.text, "voice": voice, "format": "mp3", "rate": req.speed.clamp(0.5, 2.0) }),
            )
        };
        let mut request = self
            .agent
            .post(format!("{}/api/v1/services/{path}", self.base));
        if let Some(key) = self.key.as_deref().filter(|k| !k.is_empty()) {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let reply = read(
            request
                .send_json(json!({ "model": m, "input": input }))
                .map_err(transport_error)?,
        )?;
        let reply: serde_json::Value = serde_json::from_slice(&reply)
            .map_err(|e| ProviderError::Other(t!("provider.bad_format", error = e).into()))?;
        let url = reply["output"]["audio"]["url"]
            .as_str()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                ProviderError::Other(
                    t!(
                        "provider.bailian_no_audio",
                        message = reply["message"]
                            .as_str()
                            .map_or_else(|| t!("provider.unknown_reason"), Into::into)
                    )
                    .into(),
                )
            })?;
        // The result URL is signed; no key goes with it.
        read(self.agent.get(url).call().map_err(transport_error)?)
    }
}

/// Xiaomi MiMo-TTS (`mimo-v2.5-tts`…): `POST {base}/chat/completions`, the text as an assistant
/// message, `audio: {format, voice}`; the audio comes back base64 in `choices[0].message.audio`.
pub struct MimoSpeech {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl MimoSpeech {
    pub fn new(base: String, key: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent: agent(),
        }
    }
}

impl SpeechModel for MimoSpeech {
    fn speak(&self, req: &SpeechRequest) -> Result<Vec<u8>, ProviderError> {
        use base64::Engine as _;
        let body = json!({
            "model": req.model,
            "messages": [{ "role": "assistant", "content": req.text }],
            // `mimo_default` is the Bingtang voice on the China cluster.
            "audio": { "format": "wav", "voice": req.voice.as_deref().unwrap_or("mimo_default") },
        });
        let mut request = self.agent.post(format!("{}/chat/completions", self.base));
        if let Some(key) = self.key.as_deref().filter(|k| !k.is_empty()) {
            // MiMo takes either header; relays usually only the Bearer one.
            request = request
                .header("Authorization", format!("Bearer {key}"))
                .header("api-key", key);
        }
        let reply = read(request.send_json(&body).map_err(transport_error)?)?;
        let reply: serde_json::Value = serde_json::from_slice(&reply)
            .map_err(|e| ProviderError::Other(t!("provider.bad_format", error = e).into()))?;
        let data = reply["choices"][0]["message"]["audio"]["data"]
            .as_str()
            .filter(|d| !d.is_empty())
            .ok_or_else(|| ProviderError::Other(t!("provider.mimo_no_audio").into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| ProviderError::Other(t!("provider.audio_decode", error = e).into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_http::serve;

    fn req(model: &str) -> SpeechRequest {
        SpeechRequest {
            model: model.into(),
            text: "你好".into(),
            voice: None,
            speed: 1.0,
        }
    }

    #[test]
    fn volc_joins_audio_pieces_and_sends_the_resource_and_key() {
        use base64::Engine as _;
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let body: &'static str = Box::leak(
            format!(
                "{{\"code\":0,\"message\":\"\",\"data\":\"{}\"}}\n{{\"code\":0,\"message\":\"\",\"data\":null,\"sentence\":{{}}}}\n{{\"code\":0,\"message\":\"\",\"data\":\"{}\"}}\n{{\"code\":20000000,\"message\":\"ok\",\"data\":null}}",
                b64("ab"),
                b64("cd")
            )
            .into_boxed_str(),
        );
        let (base, server) = serve(vec![(200, body)]);
        let audio = VolcSpeech::new(base, Some("app1:tok1".into()))
            .speak(&req("seed-tts-2.0"))
            .unwrap();
        assert_eq!(audio, b"abcd");
        let seen = server.join().unwrap().remove(0).to_ascii_lowercase();
        assert!(seen.starts_with("post /api/v3/tts/unidirectional"));
        assert!(seen.contains("x-api-resource-id: seed-tts-2.0"));
        assert!(seen.contains("x-api-app-id: app1") && seen.contains("x-api-access-key: tok1"));
        assert!(seen.contains("\"speaker\":\"zh_female_vv_uranus_bigtts\""));
    }

    #[test]
    fn volc_reports_a_refused_voice() {
        let (base, _server) = serve(vec![(
            200,
            r#"{"code":45000000,"message":"speaker permission denied: get resource id: access denied","data":null}"#,
        )]);
        let err = VolcSpeech::new(base, Some("k".into()))
            .speak(&req("seed-tts-1.0"))
            .unwrap_err();
        assert!(matches!(err, ProviderError::InvalidParam(_)), "{err:?}");
    }

    #[test]
    fn dashscope_routes_by_model_and_downloads_the_result() {
        let (base, server) = serve(vec![
            (
                200,
                r#"{"output":{"finish_reason":"stop","audio":{"data":"","url":"{root}/a.mp3"}}}"#,
            ),
            (200, "MP3"),
            (
                200,
                r#"{"output":{"finish_reason":"stop","audio":{"data":"","url":"{root}/b.wav"}}}"#,
            ),
            (200, "WAV"),
        ]);
        let s = DashScopeSpeech::new(format!("{base}/api/v1/"), Some("sk-1".into()));
        assert_eq!(s.speak(&req("cosyvoice-v3-flash")).unwrap(), b"MP3");
        assert_eq!(s.speak(&req("qwen3-tts-flash")).unwrap(), b"WAV");
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /api/v1/services/audio/tts/SpeechSynthesizer"));
        assert!(
            seen[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-1")
        );
        assert!(
            seen[0].contains("\"voice\":\"longanyang\"") && seen[0].contains("\"format\":\"mp3\"")
        );
        assert!(seen[1].starts_with("GET /a.mp3"));
        assert!(!seen[1].to_ascii_lowercase().contains("authorization"));
        assert!(seen[2].starts_with("POST /api/v1/services/aigc/multimodal-generation/generation"));
        assert!(seen[2].contains("\"voice\":\"Cherry\""));
    }

    #[test]
    fn mimo_reads_base64_audio_from_the_chat_reply() {
        let (base, server) = serve(vec![(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"","audio":{"data":"UklGRg=="}}}]}"#,
        )]);
        let audio = MimoSpeech::new(format!("{base}/v1"), Some("sk-m".into()))
            .speak(&req("mimo-v2.5-tts"))
            .unwrap();
        assert_eq!(audio, b"RIFF");
        let seen = server.join().unwrap().remove(0);
        assert!(seen.starts_with("POST /v1/chat/completions"));
        assert!(
            seen.to_ascii_lowercase()
                .contains("authorization: bearer sk-m")
        );
        assert!(
            seen.contains(r#""role":"assistant""#) && seen.contains(r#""voice":"mimo_default""#)
        );
    }

    #[test]
    fn dashscope_error_message_comes_through() {
        let (base, _server) = serve(vec![(
            400,
            r#"{"code":"InvalidParameter","message":"voice not found","request_id":"x"}"#,
        )]);
        let err = DashScopeSpeech::new(base, None)
            .speak(&req("cosyvoice-v2"))
            .unwrap_err();
        assert!(format!("{err}").contains("voice not found"), "{err}");
    }
}
