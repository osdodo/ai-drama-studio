use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `<data_dir>/ai-drama-studio`, or `AI_DRAMA_STUDIO_HOME` when set (tests, portable installs).
pub fn default_root() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("AI_DRAMA_STUDIO_HOME") {
        return Ok(PathBuf::from(dir));
    }
    Ok(dirs::data_dir()
        .context(t!("error.no_data_dir"))?
        .join("ai-drama-studio"))
}

pub fn ensure_root(root: &Path) -> Result<()> {
    for sub in ["logs", "skills", "library", "models.d"] {
        std::fs::create_dir_all(root.join(sub))
            .with_context(|| t!("error.mkdir", path = root.join(sub).display()))?;
    }
    Ok(())
}

/// Where project folders live. For the real data dir that is `~/Movies/ai-drama-studio` (the
/// system Movies / Videos folder), where people look for what they made; a custom or test root
/// keeps them inside itself (`<root>/projects`) so nothing leaks out.
pub fn projects_root(root: &Path) -> PathBuf {
    let default = std::env::var_os("AI_DRAMA_STUDIO_HOME").is_none()
        && default_root().is_ok_and(|d| d == root);
    match dirs::video_dir() {
        Some(movies) if default => movies.join("ai-drama-studio"),
        _ => root.join("projects"),
    }
}

/// Project folders made before they moved to `projects_root` come along, once. A folder that
/// already exists at the target is left where it is.
pub fn move_old_projects(root: &Path, projects: &Path) -> Result<usize> {
    let old = root.join("projects");
    if old == projects || !old.is_dir() {
        return Ok(0);
    }
    std::fs::create_dir_all(projects)?;
    let mut moved = 0;
    for entry in std::fs::read_dir(&old)? {
        let from = entry?.path();
        let Some(name) = from.file_name() else {
            continue;
        };
        let to = projects.join(name);
        if to.exists() {
            continue;
        }
        // Different disks cannot rename; copy, then remove the original.
        if std::fs::rename(&from, &to).is_err() {
            copy_dir(&from, &to).with_context(|| {
                t!(
                    "error.move_failed",
                    from = from.display(),
                    to = to.display()
                )
            })?;
            std::fs::remove_dir_all(&from).ok();
        }
        moved += 1;
    }
    // Leave nothing behind once everything is across.
    if std::fs::read_dir(&old).is_ok_and(|mut d| d.next().is_none()) {
        std::fs::remove_dir(&old).ok();
    }
    Ok(moved)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// `<projects>/<id>_<folder>`; `folder` is a filesystem-safe form of the title.
pub fn project_dir(projects: &Path, id: i64, folder: &str) -> PathBuf {
    projects.join(format!("{id}_{folder}"))
}

/// Keeps letters (any script), digits, `-` and `_`; everything else becomes `_`. Never empty.
pub fn folder_name(title: &str) -> String {
    let s: String = title
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if s.trim_matches('_').is_empty() {
        "untitled".into()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn old_project_folders_move_once() {
        let root = crate::testutil::temp_root("storage-move");
        let (old, new) = (root.join("projects"), root.join("Movies/ai-drama-studio"));
        std::fs::create_dir_all(old.join("1_a/canvas")).unwrap();
        std::fs::write(old.join("1_a/canvas/x.png"), b"x").unwrap();
        std::fs::create_dir_all(old.join("2_b")).unwrap();
        std::fs::create_dir_all(new.join("2_b")).unwrap(); // already there: left alone
        assert_eq!(super::move_old_projects(&root, &new).unwrap(), 1);
        assert_eq!(std::fs::read(new.join("1_a/canvas/x.png")).unwrap(), b"x");
        assert!(old.join("2_b").is_dir() && !old.join("1_a").exists());
        // Same place: nothing to do.
        assert_eq!(super::move_old_projects(&root, &old).unwrap(), 0);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_custom_root_keeps_its_projects_inside() {
        let root = crate::testutil::temp_root("storage-root");
        assert_eq!(super::projects_root(&root), root.join("projects"));
    }

    #[test]
    fn folder_name_is_safe() {
        assert_eq!(super::folder_name("甜宠 逆袭/第1部"), "甜宠_逆袭_第1部");
        assert_eq!(super::folder_name("../.."), "untitled");
        assert_eq!(super::folder_name("  "), "untitled");
    }
}
