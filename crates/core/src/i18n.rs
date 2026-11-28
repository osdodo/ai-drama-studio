//! Which language the interface speaks, and where that choice is remembered.
//!
//! The locale is global process state (`rust_i18n::set_locale`), so every view reads the same
//! language the next time it renders. Translations live in `locales/` at the workspace root.

use std::path::Path;

/// Locales this build ships translations for, in the order the picker lists them.
pub const LANGUAGES: &[(&str, &str)] = &[("en", "English"), ("zh-CN", "简体中文")];

pub const DEFAULT: &str = "en";

/// The locale for this launch: the saved choice wins, then `ADS_LOCALE`, then the system
/// language. Anything we do not translate falls back to English.
pub fn init(root: &Path) -> String {
    let saved = std::fs::read_to_string(root.join("locale")).ok();
    let locale = saved
        .as_deref()
        .and_then(normalize)
        .or_else(|| {
            std::env::var("ADS_LOCALE")
                .ok()
                .as_deref()
                .and_then(normalize)
        })
        .or_else(|| normalize(&sys_locale::get_locale().unwrap_or_default()))
        .unwrap_or(DEFAULT);
    rust_i18n::set_locale(locale);
    locale.to_string()
}

/// Switches the interface and remembers the choice; callers re-render their views.
pub fn save(root: &Path, locale: &str) -> std::io::Result<()> {
    let locale = normalize(locale).unwrap_or(DEFAULT);
    rust_i18n::set_locale(locale);
    std::fs::write(root.join("locale"), locale)
}

/// Maps a system or user locale onto one of [`LANGUAGES`].
pub fn normalize(locale: &str) -> Option<&'static str> {
    let locale = locale.trim().to_ascii_lowercase().replace('_', "-");
    if locale.starts_with("zh") {
        return Some("zh-CN");
    }
    let language = locale.split('-').next().unwrap_or_default();
    LANGUAGES
        .iter()
        .map(|(code, _)| *code)
        .find(|code| *code == language)
}

/// The locale currently in use.
pub fn current() -> String {
    rust_i18n::locale().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(code: &str) -> Vec<String> {
        let path = format!("{}/../../locales/{code}.yml", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).expect(&path);
        let mut keys: Vec<String> = text
            .lines()
            .filter_map(|line| line.split_once(':').map(|(key, _)| key.to_string()))
            .filter(|key| !key.is_empty() && !key.starts_with(' ') && !key.starts_with('#'))
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn maps_system_locales_to_shipped_ones() {
        assert_eq!(normalize("en-US"), Some("en"));
        assert_eq!(normalize("zh-Hans-CN"), Some("zh-CN"));
        assert_eq!(normalize("zh_TW"), Some("zh-CN"));
        assert_eq!(normalize("ja-JP"), None);
    }

    /// A key missing from a locale silently falls back to English, so check the files directly.
    #[test]
    fn every_locale_has_every_key() {
        let english = keys("en");
        let mut seen = english.clone();
        seen.dedup();
        assert_eq!(seen.len(), english.len(), "en.yml has duplicate keys");
        for (code, _) in LANGUAGES {
            assert_eq!(keys(code), english, "{code}.yml keys differ from en.yml");
        }
    }

    /// A typo in a literal key shows up as `en.typo` in the interface, so check every one.
    #[test]
    fn every_key_in_the_code_exists() {
        let english = keys("en");
        let mut missing = vec![];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut stack = vec![root.join("core/src"), root.join("app/src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (i, _) in text.match_indices("t!(\"") {
                    // Not `format!("`, `assert!("`, …
                    if text[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let key = text[i + 4..].split('"').next().unwrap_or_default();
                    if !english.iter().any(|k| k == key) {
                        missing.push(format!("{}: {key}", path.display()));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "keys missing from en.yml:\n{}",
            missing.join("\n")
        );
    }
}
