//! Image generation. First real adapter: Seedream on Volcengine Ark (`POST {base}/images/generations`).
//! Field names follow the Ark docs as of writing; verify against the vendor docs when upgrading.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use super::ProviderError;
use super::openai::{status_error, transport_error};

#[derive(Clone, Debug, Default)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    pub width: u32,
    pub height: u32,
    /// Reference images in priority order; the prompt calls them image 1…image N.
    pub refs: Vec<PathBuf>,
    pub seed: Option<i64>,
}

pub trait ImageModel: Send + Sync {
    /// One encoded image (PNG or JPEG bytes).
    fn generate(&self, req: &ImageRequest) -> Result<Vec<u8>, ProviderError>;
    fn max_refs(&self) -> usize;
}

/// Offline stand-in: a solid colour derived from the prompt, at a quarter of the size.
pub struct MockImage;

impl ImageModel for MockImage {
    fn generate(&self, req: &ImageRequest) -> Result<Vec<u8>, ProviderError> {
        if req.model.contains("fail") {
            return Err(ProviderError::Unavailable(String::new()));
        }
        if req.model.contains("reject") {
            return Err(ProviderError::ContentRejected("mock 拒绝".into()));
        }
        let seed = req.seed.map(|s| s.to_string()).unwrap_or_default();
        let h = crate::engine::hash(&[&req.prompt, &seed]);
        let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(128);
        let (w, ht) = ((req.width / 4).max(8), (req.height / 4).max(8));
        let img = image::RgbImage::from_pixel(w, ht, image::Rgb([byte(0), byte(2), byte(4)]));
        encode_png(&image::DynamicImage::ImageRgb8(img))
    }
    fn max_refs(&self) -> usize {
        4
    }
}

pub fn encode_png(img: &image::DynamicImage) -> Result<Vec<u8>, ProviderError> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| ProviderError::Other(t!("provider.encode_image", error = e).into()))?;
    Ok(out.into_inner())
}

/// Also speaks the plain OpenAI Images dialect (`openai`, checked 2026-11 against Tokvi
/// `qwen-image-2.0-pro` and a new-api relay serving `gpt-image-2`): no `response_format` /
/// `watermark`, sides rounded up to multiples of 16 (gpt-image rejects 1080), result as
/// `data[0].url` or `b64_json`. References: Qwen takes them in the `input.messages` extension,
/// everything else via the standard multipart `POST /images/edits` with `image[]`.
pub struct Seedream {
    base: String,
    key: Option<String>,
    agent: ureq::Agent,
    openai: bool,
}

impl Seedream {
    pub fn openai(base: String, key: Option<String>) -> Self {
        Self {
            openai: true,
            ..Self::new(base, key)
        }
    }

    fn openai_body(req: &ImageRequest) -> Result<Value, ProviderError> {
        let mut body = json!({
            "model": req.model,
            "prompt": req.prompt,
            "n": 1,
            "size": openai_size(req),
        });
        if !req.refs.is_empty() {
            let mut content = req
                .refs
                .iter()
                .map(|p| Ok(json!({ "image": data_uri(p)? })))
                .collect::<Result<Vec<_>, ProviderError>>()?;
            content.push(json!({ "text": req.prompt }));
            body["input"] = json!({ "messages": [{ "role": "user", "content": content }] });
        }
        Ok(body)
    }

    pub fn new(base: String, key: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // gpt-image-2 took 45 s for one 2 MP image in testing; edits run longer.
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .into();
        Self {
            base: base.trim_end_matches('/').to_string(),
            key,
            agent,
            openai: false,
        }
    }
}

pub(super) fn data_uri(path: &PathBuf) -> Result<String, ProviderError> {
    let bytes = std::fs::read(path).map_err(|e| {
        ProviderError::Other(t!("provider.no_ref_image", path = path.display(), error = e).into())
    })?;
    let mime = match path.extension().and_then(|e| e.to_str()) {
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "image/png",
    };
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

impl ImageModel for Seedream {
    fn generate(&self, req: &ImageRequest) -> Result<Vec<u8>, ProviderError> {
        if self.openai {
            let bytes = if req.refs.is_empty() || req.model.starts_with("qwen") {
                self.post(&Self::openai_body(req)?)?
            } else {
                self.edits(req)?
            };
            return fit(bytes, req);
        }
        let mut body = json!({
            "model": req.model,
            "prompt": req.prompt,
            "size": format!("{}x{}", req.width, req.height),
            "response_format": "b64_json",
            "watermark": false,
        });
        if let Some(seed) = req.seed {
            body["seed"] = json!(seed);
        }
        if !req.refs.is_empty() {
            let refs = req
                .refs
                .iter()
                .map(data_uri)
                .collect::<Result<Vec<_>, _>>()?;
            body["image"] = json!(refs);
        }
        self.post(&body)
    }
    fn max_refs(&self) -> usize {
        // Fallback when the model's profile has no `max_refs`; qwen-image-2.0 edits take 1–3 images.
        if self.openai { 3 } else { 10 }
    }
}

/// `WxH` with both sides rounded up to a multiple of 16.
fn openai_size(req: &ImageRequest) -> String {
    format!(
        "{}x{}",
        req.width.div_ceil(16) * 16,
        req.height.div_ceil(16) * 16
    )
}

/// Back to exactly the requested size, so the rest of the pipeline sees what it asked for.
fn fit(bytes: Vec<u8>, req: &ImageRequest) -> Result<Vec<u8>, ProviderError> {
    let img = image::load_from_memory(&bytes)
        .map_err(|e| ProviderError::Other(t!("provider.bad_image", error = e).into()))?;
    if (img.width(), img.height()) == (req.width, req.height) {
        return Ok(bytes);
    }
    encode_png(&img.resize_to_fill(req.width, req.height, image::imageops::FilterType::Lanczos3))
}

impl Seedream {
    fn authed<B>(&self, mut r: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        if let Some(key) = self.key.as_deref().filter(|k| !k.is_empty()) {
            r = r.header("Authorization", format!("Bearer {key}"));
        }
        r
    }

    fn edits(&self, req: &ImageRequest) -> Result<Vec<u8>, ProviderError> {
        let fields = [
            ("model", req.model.clone()),
            ("prompt", req.prompt.clone()),
            ("n", "1".to_string()),
            ("size", openai_size(req)),
        ];
        let files = req
            .refs
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let bytes = std::fs::read(p).map_err(|e| {
                    ProviderError::Other(
                        t!("provider.no_ref_image", path = p.display(), error = e).into(),
                    )
                })?;
                let jpeg = matches!(p.extension().and_then(|e| e.to_str()), Some("jpg" | "jpeg"));
                let (name, mime) = if jpeg {
                    ("jpg", "image/jpeg")
                } else {
                    ("png", "image/png")
                };
                Ok(("image[]", format!("ref{i}.{name}"), mime, bytes))
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        let files: Vec<_> = files
            .iter()
            .map(|(n, f, m, b)| (*n, f.as_str(), *m, b.clone()))
            .collect();
        let boundary = format!("ads{}", &crate::engine::hash(&[&req.prompt])[..24]);
        let body = super::video::multipart(&boundary, &fields, &files);
        let response = self
            .authed(self.agent.post(format!("{}/images/edits", self.base)))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(&body[..])
            .map_err(transport_error)?;
        self.result(response)
    }

    fn post(&self, body: &Value) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .authed(self.agent.post(format!("{}/images/generations", self.base)))
            .send_json(body)
            .map_err(transport_error)?;
        self.result(response)
    }

    fn result(&self, response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, ProviderError> {
        let status = response.status().as_u16();
        let text = response
            .into_body()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(|e| ProviderError::Other(t!("provider.read_failed", error = e).into()))?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &text, None));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ProviderError::Other(t!("provider.not_json", error = e).into()))?;
        if let Some(b64) = v["data"][0]["b64_json"].as_str() {
            return base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| ProviderError::Other(t!("provider.image_decode", error = e).into()));
        }
        let url = v["data"][0]["url"]
            .as_str()
            .ok_or_else(|| ProviderError::Other(t!("provider.no_image_in_response").into()))?;
        // The link is signed; sending our key to a third-party host would leak it.
        let response = self.agent.get(url).call().map_err(transport_error)?;
        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .with_config()
            .limit(64 << 20)
            .read_to_vec()
            .map_err(|e| ProviderError::Other(t!("provider.download_image", error = e).into()))?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &String::from_utf8_lossy(&bytes), None));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4×4 grey PNG.
    const PNG4: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAADklEQVR4nGNoQAIMxHEAcFIYAYPG8BkAAAAASUVORK5CYII=";

    fn png4() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(PNG4)
            .unwrap()
    }

    fn reference() -> PathBuf {
        let path = std::env::temp_dir().join(format!("ads-ref-{}.png", std::process::id()));
        std::fs::write(&path, png4()).unwrap();
        path
    }

    fn request(model: &str) -> ImageRequest {
        ImageRequest {
            model: model.into(),
            prompt: "林夏".into(),
            width: 1080,
            height: 1920,
            refs: vec![reference()],
            seed: None,
        }
    }

    #[test]
    fn openai_dialect_qwen_refs_inline_and_url_downloaded_without_key() {
        let (root, server) = crate::providers::test_http::serve(vec![
            (200, r#"{"data":[{"url":"{root}/img.png"}]}"#),
            (200, "not an image"),
        ]);
        let client = Seedream::openai(format!("{root}/v1"), Some("k".into()));
        let out = client.generate(&request("qwen-image-2.0-pro"));
        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /v1/images/generations "));
        for part in [
            r#""size":"1088x1920""#,
            r#""n":1"#,
            r#""image":"data:image/png;base64,"#,
            r#""text":"林夏""#,
        ] {
            assert!(reqs[0].contains(part), "{part} in {}", reqs[0]);
        }
        assert!(!reqs[0].contains("response_format") && !reqs[0].contains("watermark"));
        assert!(!reqs[1].to_ascii_lowercase().contains("authorization"));
        assert!(out.is_err(), "a non-image download is an error");
    }

    #[test]
    fn openai_dialect_other_models_use_edits_and_fit_the_size() {
        let reply: &'static str =
            Box::leak(format!(r#"{{"data":[{{"b64_json":"{PNG4}"}}]}}"#).into_boxed_str());
        let (root, server) = crate::providers::test_http::serve(vec![(200, reply)]);
        let client = Seedream::openai(format!("{root}/v1"), Some("k".into()));
        let bytes = client.generate(&request("gpt-image-2")).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (1080, 1920));
        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /v1/images/edits "));
        assert!(reqs[0].contains("name=\"image[]\"; filename=\"ref0.png\""));
        assert!(reqs[0].contains("1088x1920"));
    }

    /// One real image with one reference (billed): ADS_SMOKE_IMAGE_{BASE,KEY,MODEL,REF}.
    #[test]
    #[ignore]
    fn smoke_openai_image() {
        let var = |k: &str| {
            std::env::var(format!("ADS_SMOKE_IMAGE_{k}"))
                .unwrap_or_else(|_| panic!("set ADS_SMOKE_IMAGE_{k}"))
        };
        let client = Seedream::openai(var("BASE"), Some(var("KEY")));
        let req = ImageRequest {
            model: var("MODEL"),
            prompt: "图1 的杯子换成蓝色，其余不变".into(),
            width: 1080,
            height: 1920,
            refs: vec![var("REF").into()],
            seed: None,
        };
        let bytes = client.generate(&req).unwrap_or_else(|e| panic!("{e}"));
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (1080, 1920));
        let out = std::env::temp_dir().join("ads-smoke-image.png");
        std::fs::write(&out, bytes).unwrap();
        eprintln!("{}", out.display());
    }

    #[test]
    fn mock_is_deterministic_png() {
        let req = ImageRequest {
            model: "mock-image".into(),
            prompt: "雨夜".into(),
            width: 1080,
            height: 1920,
            ..Default::default()
        };
        let a = MockImage.generate(&req).unwrap();
        assert_eq!(a, MockImage.generate(&req).unwrap());
        let img = image::load_from_memory(&a).unwrap();
        assert_eq!((img.width(), img.height()), (270, 480));
    }
}
