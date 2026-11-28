use std::{collections::HashMap, path::PathBuf, sync::Mutex};

use anyhow::{Context, Result};

/// Where API keys live. The database only ever holds the `key_ref`.
pub enum Secrets {
    /// `secrets.json` in the data directory, readable by the user only (0600 on Unix). Not the
    /// system keychain: unsigned builds are not on a keychain item's ACL, so every new build
    /// asked for the login password again.
    File {
        path: PathBuf,
        map: Mutex<HashMap<String, String>>,
    },
    /// For tests and headless runs that must not touch the user's files.
    Memory(Mutex<HashMap<String, String>>),
}

impl Secrets {
    pub fn memory() -> Self {
        Self::Memory(Mutex::default())
    }

    pub fn file(path: PathBuf) -> Result<Self> {
        let map = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| t!("error.key_file_corrupt", path = path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                return Err(e).with_context(|| t!("error.read_failed", path = path.display()));
            }
        };
        Ok(Self::File {
            path,
            map: Mutex::new(map),
        })
    }

    pub fn set(&self, key_ref: &str, secret: &str) -> Result<()> {
        match self {
            Self::File { path, map } => {
                let mut map = map.lock().unwrap();
                map.insert(key_ref.into(), secret.into());
                save(path, &map)
            }
            Self::Memory(map) => {
                map.lock().unwrap().insert(key_ref.into(), secret.into());
                Ok(())
            }
        }
    }

    pub fn get(&self, key_ref: &str) -> Result<Option<String>> {
        match self {
            // Keys older versions kept in the keychain are not read: that read is what asked
            // for the login password. Settings asks for those keys again (「需重新填写密钥」).
            Self::File { map, .. } => Ok(map.lock().unwrap().get(key_ref).cloned()),
            Self::Memory(map) => Ok(map.lock().unwrap().get(key_ref).cloned()),
        }
    }

    pub fn delete(&self, key_ref: &str) -> Result<()> {
        match self {
            Self::File { path, map } => {
                let mut map = map.lock().unwrap();
                if map.remove(key_ref).is_some() {
                    save(path, &map)?;
                }
                Ok(())
            }
            Self::Memory(map) => {
                map.lock().unwrap().remove(key_ref);
                Ok(())
            }
        }
    }
}

/// Writes the whole map to a temp file (user-only) and renames it over, so a crash never
/// leaves half a file.
fn save(path: &PathBuf, map: &HashMap<String, String>) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(&tmp)
        .with_context(|| t!("error.write_failed", path = tmp.display()))?;
    std::io::Write::write_all(&mut f, serde_json::to_string_pretty(map)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| t!("error.write_failed", path = path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_secrets_survive_a_restart_and_stay_private() {
        let dir = crate::testutil::temp_root("secrets-file");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.json");
        let s = Secrets::file(path.clone()).unwrap();
        s.set("account:1", "sk-1").unwrap();
        s.set("account:2", "sk-2").unwrap();
        s.delete("account:2").unwrap();
        assert_eq!(
            s.get("account:2").unwrap(),
            None,
            "never falls back to the keychain"
        );
        let again = Secrets::file(path.clone()).unwrap();
        assert_eq!(again.get("account:1").unwrap().as_deref(), Some("sk-1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
