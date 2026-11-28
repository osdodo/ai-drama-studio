//! `data/vocab.toml` and `data/styles.toml`, parsed once.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize)]
pub struct Entry {
    pub label: String,
    #[serde(default)]
    pub zh: Vec<String>,
    #[serde(default)]
    pub prompt_en: String,
}

pub type Vocab = BTreeMap<String, BTreeMap<String, Entry>>;

pub fn vocab() -> &'static Vocab {
    static V: OnceLock<Vocab> = OnceLock::new();
    V.get_or_init(|| {
        toml::from_str(include_str!("../../data/vocab.toml")).expect("data/vocab.toml")
    })
}

#[derive(Clone, Debug, Deserialize)]
pub struct Style {
    /// Heading in the picker, a `style_group.<group>` key, e.g. `realistic`.
    #[serde(default)]
    pub group: String,
    pub prompt_en: String,
}

const STYLES_TOML: &str = include_str!("../../data/styles.toml");

pub fn styles() -> &'static BTreeMap<String, Style> {
    static S: OnceLock<BTreeMap<String, Style>> = OnceLock::new();
    S.get_or_init(|| toml::from_str(STYLES_TOML).expect("data/styles.toml"))
}

/// Every style in file order (grouped there), for pickers.
pub fn style_list() -> Vec<(&'static str, &'static Style)> {
    STYLES_TOML
        .lines()
        .filter_map(|l| l.strip_prefix('[')?.strip_suffix(']'))
        .filter_map(|k| styles().get_key_value(k))
        .map(|(k, s)| (k.as_str(), s))
        .collect()
}

/// The snake_case string an enum value serializes to.
pub fn key_of(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub fn entry(field: &str, value: &impl Serialize) -> Option<&'static Entry> {
    vocab().get(field)?.get(&key_of(value))
}

/// The display name of an enum value, in the interface language.
pub fn label(field: &str, value: &impl Serialize) -> String {
    let key = key_of(value);
    match entry(field, value) {
        Some(_) => t!(format!("vocab.{field}.{key}")).into(),
        None => key,
    }
}

/// The display name of a style preset (`style.<key>`), or of a picker group.
pub fn style_label(key: &str) -> String {
    t!(format!("style.{key}")).into()
}

pub fn style_group_label(group: &str) -> String {
    t!(format!("style_group.{group}")).into()
}

pub fn phrase(field: &str, value: &impl Serialize) -> &'static str {
    entry(field, value).map_or("", |e| e.prompt_en.as_str())
}

/// Natural language → enum key: an exact key or alias first, else the longest alias found in
/// `text` (so 「极低仰拍」 "worm's-eye" beats 「仰拍」 "low angle").
pub fn parse(field: &str, text: &str) -> Option<String> {
    let entries = vocab().get(field)?;
    let text = text.trim();
    if let Some((k, _)) = entries
        .iter()
        .find(|(k, e)| *k == text || e.label == text || e.zh.iter().any(|z| z == text))
    {
        return Some(k.clone());
    }
    entries
        .iter()
        .flat_map(|(k, e)| e.zh.iter().map(move |z| (k, z)))
        .filter(|(_, z)| text.contains(z.as_str()))
        .max_by_key(|(_, z)| z.chars().count())
        .map(|(k, _)| k.clone())
}

#[cfg(test)]
mod tests {
    use super::super::spec::*;
    use super::*;

    fn variants<T: schemars::JsonSchema>() -> Vec<String> {
        let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
        schema["enum"]
            .as_array()
            .or_else(|| schema["oneOf"].as_array())
            .unwrap()
            .iter()
            .map(|v| {
                v.as_str()
                    .or_else(|| v["const"].as_str())
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn every_enum_value_has_a_vocab_entry() {
        let fields: Vec<(&str, Vec<String>)> = vec![
            ("size", variants::<ShotSize>()),
            ("angle_v", variants::<AngleV>()),
            ("angle_h", variants::<AngleH>()),
            ("lens", variants::<Lens>()),
            ("movement", variants::<Movement>()),
            ("move_dir", variants::<Dir>()),
            ("move_speed", variants::<Speed>()),
            ("composition", variants::<Composition>()),
            ("time_of_day", variants::<TimeOfDay>()),
            ("beat", variants::<Beat>()),
            ("transition_in", variants::<Transition>()),
            ("class", variants::<ShotClass>()),
            ("mode", variants::<GenMode>()),
        ];
        for (field, values) in fields {
            let entries = &vocab()[field];
            assert_eq!(entries.len(), values.len(), "{field}");
            for v in values {
                assert!(entries.contains_key(&v), "{field}.{v} missing");
                // A missing translation comes back as `en.<key>`.
                assert!(
                    !label(field, &v).starts_with("en."),
                    "vocab.{field}.{v} untranslated"
                );
            }
        }
        assert!(styles().contains_key("realistic"));
        let list = style_list();
        assert_eq!(list.len(), styles().len(), "every style is listed once");
        assert_eq!(list[0].0, "realistic");
        assert!(
            list.iter()
                .all(|(_, s)| !s.group.is_empty() && !s.prompt_en.is_empty())
        );
        for (key, s) in &list {
            assert!(
                !style_label(key).starts_with("en."),
                "style.{key} untranslated"
            );
            assert!(
                !style_group_label(&s.group).starts_with("en."),
                "style_group.{} untranslated",
                s.group
            );
        }
    }

    #[test]
    fn parses_natural_language() {
        assert_eq!(parse("angle_v", "仰拍").as_deref(), Some("low"));
        assert_eq!(parse("angle_v", "改成极低仰拍吧").as_deref(), Some("worm"));
        assert_eq!(parse("movement", "缓推").as_deref(), Some("push_in"));
        assert_eq!(parse("size", "cu").as_deref(), Some("cu"));
        assert_eq!(parse("size", "随便"), None);
        assert_eq!(label("movement", &Movement::r#static), "Static");
        assert_eq!(key_of(&Transition::r#match), "match");
    }
}
