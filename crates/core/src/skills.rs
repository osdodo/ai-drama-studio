//! Skills: playbooks the Showrunner reads on demand with `read_skill`. Only names
//! and descriptions go in the system prompt, so they cost little until used.
//! Built-ins ship in the binary; `<root>/skills/<name>/SKILL.md` adds one or overrides a built-in.

use anyhow::{Result, bail};
use serde::Serialize;

use crate::Studio;

const BUILTIN: &[(&str, &str)] = &[(
    "short-drama",
    include_str!("../skills/short-drama/SKILL.md"),
)];

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// Names become a folder path, so only `[A-Za-z0-9_-]`.
fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `description:` from the `---` front matter, else empty.
fn description(text: &str) -> String {
    let Some(front) = text
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---"))
    else {
        return String::new();
    };
    front
        .0
        .lines()
        .find_map(|l| l.trim().strip_prefix("description:"))
        .map_or(String::new(), |d| d.trim().to_string())
}

impl Studio {
    fn user_skill(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join("skills").join(name).join("SKILL.md")).ok()
    }

    /// Built-ins and user skills, sorted by name; a user skill replaces a built-in of that name.
    pub fn list_skills(&self) -> Vec<SkillInfo> {
        let mut names: Vec<String> = BUILTIN.iter().map(|(n, _)| n.to_string()).collect();
        if let Ok(dir) = std::fs::read_dir(self.root.join("skills")) {
            names.extend(
                dir.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| valid(n) && self.user_skill(n).is_some()),
            );
        }
        names.sort();
        names.dedup();
        names
            .into_iter()
            .filter_map(|name| {
                let text = self.read_skill(&name).ok()?;
                Some(SkillInfo {
                    description: description(&text),
                    name,
                })
            })
            .collect()
    }

    pub fn read_skill(&self, name: &str) -> Result<String> {
        if !valid(name) {
            bail!(t!("error.skill_name"));
        }
        if let Some(text) = self.user_skill(name) {
            return Ok(text);
        }
        match BUILTIN.iter().find(|(n, _)| *n == name) {
            Some((_, text)) => Ok(text.to_string()),
            None => bail!(t!("error.no_skill", name = name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Studio;
    use crate::testutil::temp_root;

    #[test]
    fn builtin_and_user_skills() {
        let root = temp_root("skills");
        let s = Studio::open_ephemeral(&root).unwrap();
        let list = s.list_skills();
        assert_eq!(list[0].name, "short-drama");
        assert!(list[0].description.contains("short-drama"));

        let dir = root.join("skills/house-style");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: house-style\ndescription: 我们的口味\n---\n全用冷色调。",
        )
        .unwrap();
        assert!(
            s.list_skills()
                .iter()
                .any(|k| k.description == "我们的口味")
        );
        assert!(s.read_skill("house-style").unwrap().contains("冷色调"));

        assert!(s.read_skill("../secrets").is_err());
        assert!(s.read_skill("nope").is_err());
    }
}
