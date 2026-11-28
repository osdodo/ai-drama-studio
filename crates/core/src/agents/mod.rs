//! Role agents. They produce structured output only; the engine writes it to the database.

pub mod art;
pub mod director;
pub mod showrunner;
pub mod writer;

use anyhow::{Context, Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde::de::DeserializeOwned;

use crate::Studio;
use crate::model::{Account, IMAGE_PROTOCOLS, TEXT_PROTOCOLS};
use crate::providers::image::ImageModel;
use crate::providers::{self, ChatMessage, ChatRequest, TextModel, Usage};

/// A text model resolved for a role key such as `agent.writer`.
pub struct TextClient {
    pub client: Box<dyn TextModel>,
    pub account_id: i64,
    pub model: String,
}

pub struct ImageClient {
    pub client: Box<dyn ImageModel>,
    pub account_id: i64,
    pub model: String,
    /// Reference images this model takes: `max_refs` from its profile, else the adapter's cap.
    pub max_refs: usize,
}

impl Studio {
    /// `role_models[role]`, else the first enabled account speaking one of `protocols`.
    fn pick_account(
        &self,
        role: &str,
        protocols: &[&str],
    ) -> Result<(Account, String, Option<String>)> {
        let pinned: Option<(i64, Option<String>)> = self
            .conn()
            .query_row(
                "SELECT account_id, model FROM role_models WHERE key = ?1 AND account_id IS NOT NULL",
                params![role],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let account = match pinned {
            Some((id, _)) => self.get_account(id)?,
            None => self
                .list_accounts()?
                .into_iter()
                .find(|a| {
                    a.enabled && !a.models.is_empty() && protocols.contains(&a.protocol.as_str())
                })
                .with_context(|| {
                    if protocols == IMAGE_PROTOCOLS {
                        t!("error.no_image_model")
                    } else {
                        t!("error.no_text_model")
                    }
                })?,
        };
        let model = pinned
            .and_then(|(_, m)| m)
            .or_else(|| account.models.first().cloned())
            .context(t!("error.account_no_model"))?;
        let key = match &account.key_ref {
            Some(r) => self.secrets.get(r)?,
            None => None,
        };
        Ok((account, model, key))
    }

    pub fn text_client(&self, role: &str) -> Result<TextClient> {
        let (account, model, key) = self.pick_account(role, TEXT_PROTOCOLS)?;
        Ok(TextClient {
            client: providers::text_model(&account, key)?,
            account_id: account.id,
            model,
        })
    }

    pub fn image_client(&self, role: &str) -> Result<ImageClient> {
        let (account, model, key) = self.pick_account(role, IMAGE_PROTOCOLS)?;
        let client = providers::image_model(&account, key)?;
        let max_refs = self
            .profile(&account.protocol, &model)
            .map(|p| p.max_refs)
            .filter(|&n| n > 0)
            .unwrap_or_else(|| client.max_refs());
        Ok(ImageClient {
            client,
            account_id: account.id,
            model,
            max_refs,
        })
    }
}

/// Ledger lines for the LLM calls behind one job.
pub fn tokens(tc: &TextClient, usages: &[Usage]) -> Vec<crate::engine::CostLine> {
    usages
        .iter()
        .map(|u| crate::engine::CostLine {
            account_id: tc.account_id,
            model: tc.model.clone(),
            unit: "token",
            units: (u.prompt_tokens + u.completion_tokens) as f64,
        })
        .collect()
}

/// Asks for JSON of type `T`; on a parse failure sends the error back for one repair.
/// Returns the value and the usage of every call made.
pub fn structured<T: DeserializeOwned>(
    tc: &TextClient,
    output: &'static str,
    messages: Vec<ChatMessage>,
) -> Result<(T, Vec<Usage>)> {
    structured_with_images(tc, output, messages, &[])
}

/// [`structured`] for vision models: `images` go with the last user message.
pub fn structured_with_images<T: DeserializeOwned>(
    tc: &TextClient,
    output: &'static str,
    mut messages: Vec<ChatMessage>,
    images: &[std::path::PathBuf],
) -> Result<(T, Vec<Usage>)> {
    let mut usages = vec![];
    for attempt in 0..2 {
        let reply = tc.client.chat(&ChatRequest {
            model: tc.model.clone(),
            messages: messages.clone(),
            temperature: Some(0.8),
            output: Some(output),
            images: images.to_vec(),
            ..Default::default()
        })?;
        usages.push(reply.usage.clone().unwrap_or_default());
        let parsed = extract_json(&reply.content)
            .ok_or_else(|| anyhow!(t!("error.no_json")))
            .and_then(|j| serde_json::from_str::<T>(j).map_err(Into::into));
        match parsed {
            Ok(v) => return Ok((v, usages)),
            Err(e) if attempt == 0 => {
                messages.push(ChatMessage {
                    role: "assistant".into(),
                    content: reply.content,
                    ..Default::default()
                });
                messages.push(ChatMessage::user(format!(
                    "The output above could not be parsed: {e}. Output only the corrected, complete JSON, with no other text."
                )));
            }
            Err(e) => return Err(e.context(t!("error.bad_json"))),
        }
    }
    unreachable!()
}

/// Fills `{{name}}` placeholders. A placeholder with no value is an error, never left blank.
pub fn render(template: &str, vars: &[(&str, &str)]) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let end = rest[start..]
            .find("}}")
            .ok_or_else(|| anyhow!(t!("error.template_unclosed")))?;
        let name = rest[start + 2..start + end].trim();
        let value = vars
            .iter()
            .find(|(k, _)| *k == name)
            .ok_or_else(|| anyhow!(t!("error.template_missing_var", name = name)))?
            .1;
        out.push_str(&rest[..start]);
        out.push_str(value);
        rest = &rest[start + end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The first balanced `{…}` or `[…]` in `text`, skipping code fences and chatter.
/// `None` when the value is cut off.
pub fn extract_json(text: &str) -> Option<&str> {
    let start = text.find(['{', '['])?;
    let (mut depth, mut in_str, mut escaped) = (0usize, false, false);
    for (i, c) in text[start..].char_indices() {
        if in_str {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..start + i + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{extract_json, render};

    #[test]
    fn render_fills_and_rejects_missing() {
        assert_eq!(
            render("a{{x}}b{{ y }}", &[("x", "1"), ("y", "2")]).unwrap(),
            "a1b2"
        );
        assert!(
            render("{{x}}{{z}}", &[("x", "1")])
                .unwrap_err()
                .to_string()
                .contains("z")
        );
    }

    #[test]
    fn extracts_fenced_and_nested_json() {
        assert_eq!(
            extract_json("好的：\n```json\n{\"a\":{\"b\":\"}\"}}\n```\n完毕"),
            Some("{\"a\":{\"b\":\"}\"}}")
        );
        assert_eq!(extract_json("[1,[2]] tail"), Some("[1,[2]]"));
        assert_eq!(extract_json(r#"{"s":"a\"}"}"#), Some(r#"{"s":"a\"}"}"#));
        assert_eq!(extract_json("{\"cut\": [1, 2"), None);
        assert_eq!(extract_json("no json"), None);
    }
}
