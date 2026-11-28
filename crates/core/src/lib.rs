//! studio-core: all business logic, no GPUI. The GUI, the MCP server and tools all go through
//! [`Studio`].

#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("../../locales", fallback = "en");

pub mod agents;
pub mod assets;
pub mod bench;
pub mod compiler;
pub mod db;
pub mod engine;
pub mod export;
pub mod formats;
pub mod generations;
pub mod i18n;
pub mod mcp;
pub mod media;
pub mod metrics;
pub mod model;
pub mod performance;
pub mod pipeline;
pub mod production;
pub mod providers;
pub mod qa;
pub mod revisions;
pub mod router;
pub mod secrets;
pub mod shots;
pub mod skills;
pub mod sound;
pub mod storage;
pub mod story;
pub mod timeline;
pub mod tools;
pub mod video;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};

use model::{Account, NewAccount, NewProject, Project};
use providers::{ChatMessage, ChatRequest};
use secrets::Secrets;

/// Something in the database changed; views of `project_id` (or all, when `None`) should reload.
#[derive(Clone, Debug)]
pub enum StudioEvent {
    Changed { project_id: Option<i64> },
}

pub struct Studio {
    conn: Mutex<Connection>,
    root: PathBuf,
    /// Where project folders live; see [`storage::projects_root`].
    projects: PathBuf,
    secrets: Secrets,
    /// One sender per [`Studio::events`] subscriber; closed ones drop out on the next event.
    events: Mutex<Vec<flume::Sender<StudioEvent>>>,
    /// Nudges the runner when new work is queued.
    wake: (flume::Sender<()>, flume::Receiver<()>),
    /// `bench` pins every candidate template's rollout share (0 = baseline, 1 = candidate).
    rollout_override: Mutex<Option<f64>>,
}

impl Studio {
    /// Opens (and migrates) `<root>/app.db`, creating the data layout on first run. Project
    /// folders go to [`storage::projects_root`]; ones left in the old place are moved there.
    pub fn open(root: &Path) -> Result<Self> {
        storage::ensure_root(root)?;
        let secrets = Secrets::file(root.join("secrets.json"))?;
        let mut s = Self::new(root, db::open(&root.join("app.db"))?, secrets);
        s.projects = storage::projects_root(root);
        std::fs::create_dir_all(&s.projects)
            .with_context(|| t!("error.mkdir", path = s.projects.display()))?;
        match storage::move_old_projects(root, &s.projects) {
            Ok(0) => {}
            Ok(n) => log::info!("moved {n} project folders to {}", s.projects.display()),
            Err(e) => log::error!("moving project folders failed: {e:#}"),
        }
        Ok(s)
    }

    /// Where project folders live (`~/Movies/ai-drama-studio` for the real data dir).
    pub fn projects_root(&self) -> &Path {
        &self.projects
    }

    /// In-memory database and secrets; files still go under `root`. For tests.
    pub fn open_ephemeral(root: &Path) -> Result<Self> {
        storage::ensure_root(root)?;
        Ok(Self::new(root, db::open_in_memory()?, Secrets::memory()))
    }

    fn new(root: &Path, conn: Connection, secrets: Secrets) -> Self {
        Self {
            conn: Mutex::new(conn),
            root: root.to_path_buf(),
            projects: root.join("projects"),
            secrets,
            events: Mutex::default(),
            wake: flume::bounded(1),
            rollout_override: Mutex::new(None),
        }
    }

    /// File database with in-memory secrets: lets tests drop and reopen a "process".
    #[cfg(test)]
    pub(crate) fn open_test_file(root: &Path) -> Result<Self> {
        storage::ensure_root(root)?;
        Ok(Self::new(
            root,
            db::open(&root.join("app.db"))?,
            Secrets::memory(),
        ))
    }

    /// Change notifications for the one UI listening.
    /// Every subscriber gets every event (a reopened window must not lose one to a closed one).
    pub fn events(&self) -> flume::Receiver<StudioEvent> {
        let (tx, rx) = flume::unbounded();
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // --- projects ---

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{PROJECT_SELECT} ORDER BY updated_at DESC, id DESC"
        ))?;
        let rows = stmt
            .query_map([], project_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_project(&self, id: i64) -> Result<Project> {
        self.conn()
            .query_row(
                &format!("{PROJECT_SELECT} WHERE id = ?1"),
                [id],
                project_row,
            )
            .optional()?
            .with_context(|| t!("error.no_project", id = id))
    }

    pub fn create_project(&self, new: NewProject) -> Result<Project> {
        let title = new.title.trim();
        if title.is_empty() {
            bail!(t!("error.empty_project_name"));
        }
        let format = new.format.as_deref().unwrap_or("drama");
        if formats::get(format).is_none() {
            bail!(t!("error.unknown_format_named", format = format));
        }
        let aspect = new.aspect_ratio.as_deref().unwrap_or("9:16");
        if !["9:16", "16:9", "1:1", "3:4", "4:3"].contains(&aspect) {
            bail!(t!("error.bad_aspect", aspect = aspect));
        }
        let source = new
            .source_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if source.is_some_and(|s| s.chars().count() > MAX_NOVEL_CHARS) {
            bail!(t!("error.novel_too_long"));
        }
        let folder = storage::folder_name(title);
        let now = db::now();
        let id = {
            let conn = self.conn();
            conn.execute(
                "INSERT INTO projects (title, format, logline, aspect_ratio, folder, created_at, updated_at, source_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
                params![title, format, new.logline.as_deref().map(str::trim), aspect, folder, now, source],
            )?;
            conn.last_insert_rowid()
        };
        let dir = storage::project_dir(&self.projects, id, &folder);
        std::fs::create_dir_all(&dir)
            .with_context(|| t!("error.mkdir_project", path = dir.display()))?;
        self.get_project(id)
    }

    /// Renames a project. Its folder keeps the name it was created with (paths stay valid).
    pub fn rename_project(&self, project_id: i64, title: &str) -> Result<Project> {
        let title = title.trim();
        if title.is_empty() {
            bail!(t!("error.empty_project_name"));
        }
        let n = self.conn().execute(
            "UPDATE projects SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![title, db::now(), project_id],
        )?;
        if n == 0 {
            bail!(t!("error.no_project", id = project_id));
        }
        self.emit(Some(project_id));
        self.get_project(project_id)
    }

    /// Deletes a project, its history and its folder. Refused while it still has work queued or
    /// running, so no job writes into a folder that is gone.
    pub fn delete_project(&self, project_id: i64) -> Result<()> {
        let project = self.get_project(project_id)?;
        let dir = self.project_dir(&project);
        {
            let mut conn = self.conn();
            let busy: i64 = conn.query_row(
                "SELECT count(*) FROM jobs WHERE project_id = ?1 AND status IN ('queued', 'running', 'waiting_external')",
                [project_id],
                |r| r.get(0),
            )?;
            if busy > 0 {
                anyhow::bail!(t!("error.project_busy", n = busy));
            }
            let tx = conn.transaction()?;
            // Tables without a cascade to projects (jobs go with their runs).
            for table in ["costs", "pending_actions", "runs", "plans"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE project_id = ?1"),
                    [project_id],
                )?;
            }
            tx.execute("DELETE FROM jobs WHERE project_id = ?1", [project_id])?;
            tx.execute("DELETE FROM projects WHERE id = ?1", [project_id])?;
            tx.commit()?;
        }
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| t!("error.folder_left", path = dir.display()))?;
        }
        self.emit(None);
        Ok(())
    }

    /// Merges `patch` into the project policy (top-level keys; `null` removes one).
    pub fn set_policy(&self, project_id: i64, patch: &serde_json::Value) -> Result<Project> {
        let mut policy = self.get_project(project_id)?.policy;
        if !policy.is_object() {
            policy = serde_json::json!({});
        }
        for (k, v) in patch.as_object().context(t!("error.policy_object"))? {
            if v.is_null() {
                policy.as_object_mut().unwrap().remove(k);
            } else {
                policy[k] = v.clone();
            }
        }
        self.conn().execute(
            "UPDATE projects SET policy_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![policy.to_string(), db::now(), project_id],
        )?;
        self.emit(Some(project_id));
        self.get_project(project_id)
    }

    /// Picks a style preset and/or custom style words. Every image goes stale.
    pub fn set_style(
        &self,
        project_id: i64,
        key: Option<&str>,
        custom: Option<&str>,
    ) -> Result<Project> {
        if let Some(k) = key
            && !compiler::vocab::styles().contains_key(k)
        {
            bail!(t!("error.no_style", key = k));
        }
        self.conn().execute(
            "UPDATE projects SET style_key = ?1, style_custom = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                key,
                custom.map(str::trim).filter(|s| !s.is_empty()),
                db::now(),
                project_id
            ],
        )?;
        self.emit(Some(project_id));
        self.get_project(project_id)
    }

    pub fn project_dir(&self, project: &Project) -> PathBuf {
        storage::project_dir(&self.projects, project.id, &project.folder)
    }

    // --- accounts ---

    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{ACCOUNT_SELECT} ORDER BY id"))?;
        let rows = stmt
            .query_map([], account_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_account(&self, id: i64) -> Result<Account> {
        self.conn()
            .query_row(
                &format!("{ACCOUNT_SELECT} WHERE id = ?1"),
                [id],
                account_row,
            )
            .optional()?
            .with_context(|| t!("error.no_account", id = id))
    }

    /// Trimmed and checked fields of an account form: name, base URL, models JSON, key.
    fn account_fields(
        new: &NewAccount,
    ) -> Result<(String, Option<String>, String, Option<String>)> {
        let name = new.name.trim();
        if name.is_empty() {
            bail!(t!("error.empty_account_name"));
        }
        if new.protocol != model::MOCK_PROTOCOL
            && !model::PROTOCOLS.contains(&new.protocol.as_str())
        {
            bail!(t!("error.unsupported_protocol", protocol = new.protocol));
        }
        let base_url = new
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if new.protocol != "mock" && base_url.is_none() {
            bail!(t!("error.need_base_url"));
        }
        let models: Vec<&str> = new
            .models
            .iter()
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
            .collect();
        if models.is_empty() {
            bail!(t!("error.need_model"));
        }
        let key = new
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        Ok((
            name.to_string(),
            base_url.map(String::from),
            serde_json::to_string(&models)?,
            key.map(String::from),
        ))
    }

    pub fn add_account(&self, new: NewAccount) -> Result<Account> {
        let (name, base_url, models, key) = Self::account_fields(&new)?;
        let id = {
            let conn = self.conn();
            conn.execute(
                "INSERT INTO accounts (name, protocol, base_url, models_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, new.protocol, base_url, models, db::now()],
            )?;
            conn.last_insert_rowid()
        };
        if let Some(key) = key.as_deref() {
            let key_ref = format!("account:{id}");
            // Roll the row back if the keychain refuses, so no account points at a missing key.
            if let Err(e) = self.secrets.set(&key_ref, key) {
                self.conn()
                    .execute("DELETE FROM accounts WHERE id = ?1", [id])?;
                return Err(e);
            }
            self.conn().execute(
                "UPDATE accounts SET key_ref = ?1 WHERE id = ?2",
                params![key_ref, id],
            )?;
        }
        self.get_account(id)
    }

    /// Changes an account. An empty key keeps the one in the keychain.
    pub fn update_account(&self, id: i64, new: NewAccount) -> Result<Account> {
        let old = self.get_account(id)?;
        let (name, base_url, models, key) = Self::account_fields(&new)?;
        // Key first: a refused keychain write leaves the account as it was.
        let key_ref = match key.as_deref() {
            Some(key) => {
                let r = old
                    .key_ref
                    .clone()
                    .unwrap_or_else(|| format!("account:{id}"));
                self.secrets.set(&r, key)?;
                Some(r)
            }
            None => old.key_ref,
        };
        self.conn().execute(
            "UPDATE accounts SET name = ?1, protocol = ?2, base_url = ?3, models_json = ?4, key_ref = ?5 WHERE id = ?6",
            params![name, new.protocol, base_url, models, key_ref, id],
        )?;
        self.get_account(id)
    }

    /// The account was given a key that is not stored here (older versions kept keys in the
    /// keychain, which is no longer read): it has to be entered again.
    pub fn key_missing(&self, account: &Account) -> bool {
        account
            .key_ref
            .as_deref()
            .is_some_and(|r| !matches!(self.secrets.get(r), Ok(Some(_))))
    }

    /// A disabled account is skipped when picking text / image models and when routing video.
    pub fn set_account_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.get_account(id)?;
        self.conn().execute(
            "UPDATE accounts SET enabled = ?1 WHERE id = ?2",
            params![enabled as i64, id],
        )?;
        Ok(())
    }

    pub fn delete_account(&self, id: i64) -> Result<()> {
        let account = self.get_account(id)?;
        self.conn()
            .execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        if let Some(key_ref) = account.key_ref {
            self.secrets.delete(&key_ref)?;
        }
        Ok(())
    }

    /// Sends a tiny chat to the account's first model. Returns the reply text.
    pub fn test_account(&self, id: i64) -> Result<String> {
        let account = self.get_account(id)?;
        let key = match &account.key_ref {
            Some(r) => self.secrets.get(r)?,
            None => None,
        };
        let model = account
            .models
            .first()
            .context(t!("error.account_no_model"))?
            .clone();
        if model::SPEECH_PROTOCOLS.contains(&account.protocol.as_str()) {
            // Two characters of speech cost next to nothing and prove key, address and model.
            let bytes = providers::speech_model(&account, key)?.speak(
                &providers::speech::SpeechRequest {
                    model,
                    text: "你好".into(),
                    voice: None,
                    speed: 1.0,
                },
            )?;
            return Ok(t!("test.speech_ok", n = bytes.len().div_ceil(1024)).into());
        }
        if !model::TEXT_PROTOCOLS.contains(&account.protocol.as_str()) {
            // A test image would be billed; the first real generation verifies the key instead.
            return Ok(t!("test.image_skipped").into());
        }
        let client = providers::text_model(&account, key)?;
        let reply = client.chat(&ChatRequest {
            model,
            messages: vec![ChatMessage::user("ping")],
            max_tokens: Some(16),
            ..Default::default()
        })?;
        // Reasoning models can spend the whole budget thinking and return no text.
        Ok(if reply.content.trim().is_empty() {
            t!("test.empty_reply").into()
        } else {
            reply.content
        })
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;

    use crate::Studio;
    use crate::model::{NewAccount, NewProject, Project};

    pub fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ads-{tag}-{}-{nanos}", std::process::id()))
    }

    /// A mock text account serving `model`, and a drama project.
    pub fn demo(s: &Studio, model: &str) -> Project {
        s.add_account(NewAccount {
            name: "演示".into(),
            protocol: "mock".into(),
            models: vec![model.into()],
            ..Default::default()
        })
        .unwrap();
        s.create_project(NewProject {
            title: "甜宠逆袭".into(),
            logline: Some("雨夜重逢".into()),
            ..Default::default()
        })
        .unwrap()
    }
}

const PROJECT_SELECT: &str =
    "SELECT id, title, format, logline, aspect_ratio, folder, created_at, updated_at,
    style_key, style_custom, policy_json, source_text FROM projects";

/// Whole novel goes into one prompt; 100,000 characters still fit a 128k-token context.
const MAX_NOVEL_CHARS: usize = 100_000;

/// A `.txt` novel as text: UTF-8 (BOM allowed), else GB18030 (what most Chinese `.txt` files are).
pub fn read_novel(path: &std::path::Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("读不了 {}", path.display()))?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (s, _, bad) = encoding_rs::GB18030.decode(bytes);
            if bad {
                bail!("无法识别文件编码，请另存为 UTF-8 的 .txt");
            }
            s.into_owned()
        }
    };
    if text.trim().is_empty() {
        bail!("文件是空的");
    }
    Ok(text)
}

fn project_row(r: &Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        title: r.get(1)?,
        format: r.get(2)?,
        logline: r.get(3)?,
        aspect_ratio: r.get(4)?,
        folder: r.get(5)?,
        created_at: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        updated_at: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        style_key: r.get(8)?,
        style_custom: r.get(9)?,
        policy: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
        source_text: r.get(11)?,
    })
}

const ACCOUNT_SELECT: &str = "SELECT id, name, protocol, base_url, key_ref, models_json, max_concurrency, enabled FROM accounts";

fn account_row(r: &Row) -> rusqlite::Result<Account> {
    let models: Option<String> = r.get(5)?;
    Ok(Account {
        id: r.get(0)?,
        name: r.get(1)?,
        protocol: r.get(2)?,
        base_url: r.get(3)?,
        key_ref: r.get(4)?,
        models: models
            .and_then(|m| serde_json::from_str(&m).ok())
            .unwrap_or_default(),
        max_concurrency: r.get::<_, Option<i64>>(6)?.unwrap_or(2),
        enabled: r.get::<_, Option<i64>>(7)?.unwrap_or(1) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn studio() -> (Studio, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("ads-test-{}-{}", std::process::id(), rand_suffix()));
        (Studio::open_ephemeral(&dir).unwrap(), dir)
    }

    fn rand_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn novel_upload_decodes_and_is_capped() {
        let (s, dir) = studio();
        std::fs::create_dir_all(&dir).unwrap();
        let gbk = dir.join("gbk.txt");
        std::fs::write(&gbk, encoding_rs::GB18030.encode("第一章 雨夜").0).unwrap();
        assert_eq!(read_novel(&gbk).unwrap(), "第一章 雨夜");
        let utf8 = dir.join("utf8.txt");
        std::fs::write(&utf8, "\u{feff}第一章").unwrap();
        assert_eq!(read_novel(&utf8).unwrap(), "第一章");

        let new = |text: String| NewProject {
            title: "改编".into(),
            source_text: Some(text),
            ..Default::default()
        };
        let p = s.create_project(new("第一章".into())).unwrap();
        assert_eq!(
            s.get_project(p.id).unwrap().source_text.as_deref(),
            Some("第一章")
        );
        assert!(
            s.create_project(new("字".repeat(MAX_NOVEL_CHARS + 1)))
                .is_err()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn creates_and_lists_projects() {
        let (s, dir) = studio();
        let p = s
            .create_project(NewProject {
                title: "甜宠逆袭".into(),
                logline: Some("雨夜重逢".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(p.format, "drama");
        assert_eq!(p.aspect_ratio, "9:16");
        assert!(s.project_dir(&p).is_dir());
        assert_eq!(s.list_projects().unwrap().len(), 1);
        assert!(
            s.create_project(NewProject {
                title: " ".into(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            s.create_project(NewProject {
                title: "x".into(),
                format: Some("opera".into()),
                ..Default::default()
            })
            .is_err()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn every_subscriber_gets_every_event() {
        let (s, dir) = studio();
        let (a, b) = (s.events(), s.events());
        s.emit(Some(1));
        assert!(a.try_recv().is_ok() && b.try_recv().is_ok());
        // A closed window's receiver is dropped; the other still hears everything.
        drop(a);
        s.emit(Some(2));
        assert!(b.try_recv().is_ok());
        assert_eq!(s.events.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rename_project_keeps_folder() {
        let (s, dir) = studio();
        let p = s
            .create_project(NewProject {
                title: "旧名".into(),
                ..Default::default()
            })
            .unwrap();
        let r = s.rename_project(p.id, "  新名字 ").unwrap();
        assert_eq!(
            (r.title.as_str(), r.folder.as_str()),
            ("新名字", p.folder.as_str())
        );
        assert!(s.rename_project(p.id, "  ").is_err());
        assert!(s.rename_project(9999, "x").is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn delete_project_removes_rows_and_folder() {
        let (s, dir) = studio();
        let p = s
            .create_project(NewProject {
                title: "删掉我".into(),
                ..Default::default()
            })
            .unwrap();
        let folder = s.project_dir(&p);
        std::fs::create_dir_all(&folder).unwrap();
        // Work still queued blocks it.
        s.conn()
            .execute("INSERT INTO jobs (project_id, kind, lane, priority, status) VALUES (?1, 'frame.image', 'image', 0, 'queued')", [p.id])
            .unwrap();
        assert!(s.delete_project(p.id).is_err());
        s.conn()
            .execute("UPDATE jobs SET status = 'succeeded'", [])
            .unwrap();
        s.delete_project(p.id).unwrap();
        assert!(s.get_project(p.id).is_err());
        assert!(!folder.exists());
        assert!(s.list_projects().unwrap().iter().all(|x| x.id != p.id));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn mock_account_tests_ok_and_key_stays_out_of_db() {
        let (s, dir) = studio();
        let a = s
            .add_account(NewAccount {
                name: "演示".into(),
                protocol: "mock".into(),
                api_key: Some("sk-secret".into()),
                models: vec!["mock-text".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(a.key_ref.as_deref(), Some("account:1"));
        assert_eq!(s.test_account(a.id).unwrap(), "pong");
        let dump: String = s
            .conn()
            .query_row(
                "SELECT group_concat(coalesce(key_ref,'') || models_json) FROM accounts",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!dump.contains("sk-secret"));
        s.delete_account(a.id).unwrap();
        assert!(s.secrets.get("account:1").unwrap().is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn openai_account_requires_url() {
        let (s, dir) = studio();
        let err = s
            .add_account(NewAccount {
                name: "x".into(),
                protocol: "openai".into(),
                models: vec!["m".into()],
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("base URL"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn editing_an_account_keeps_the_key_unless_given() {
        let (s, dir) = studio();
        let form = |key: &str, model: &str| NewAccount {
            name: "MiMo".into(),
            protocol: "openai".into(),
            base_url: Some("https://a/v1".into()),
            api_key: Some(key.into()),
            models: vec![model.into()],
        };
        let a = s.add_account(form("k1", "m1")).unwrap();
        let key = |s: &Studio| s.secrets.get(a.key_ref.as_deref().unwrap()).unwrap();
        let b = s.update_account(a.id, form("", "m2")).unwrap();
        assert_eq!(
            (b.models, key(&s)),
            (vec!["m2".to_string()], Some("k1".into()))
        );
        s.update_account(a.id, form("k2", "m2")).unwrap();
        assert_eq!(key(&s), Some("k2".into()));
        assert!(
            s.update_account(a.id, form("", " ")).is_err(),
            "same checks as adding"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_speech_service_voices_with_any_model_it_names() {
        let (s, dir) = studio();
        let a = s
            .add_account(NewAccount {
                name: "配音".into(),
                protocol: "openai_speech".into(),
                base_url: Some("https://a/v1".into()),
                models: vec!["cosyvoice-v2".into()],
                ..Default::default()
            })
            .unwrap();
        let p = s
            .create_project(model::NewProject {
                title: "x".into(),
                ..Default::default()
            })
            .unwrap();
        let r = s.route_tts(&p).unwrap();
        assert_eq!(
            r.ranked
                .iter()
                .map(|c| (c.account_id, c.model.as_str()))
                .collect::<Vec<_>>(),
            [(a.id, "cosyvoice-v2")]
        );
        // …and is never picked for text.
        assert!(s.text_client("agent.writer").is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn disabled_accounts_are_skipped() {
        let (s, dir) = studio();
        let add = |name: &str, model: &str| {
            s.add_account(NewAccount {
                name: name.into(),
                protocol: "openai".into(),
                base_url: Some("https://a/v1".into()),
                models: vec![model.into()],
                ..Default::default()
            })
            .unwrap()
        };
        let old = add("DeepSeek", "deepseek-chat");
        let mimo = add("MiMo", "mimo-v2.6-pro");
        assert_eq!(s.text_client("agent.writer").unwrap().account_id, old.id);
        s.set_account_enabled(old.id, false).unwrap();
        let tc = s.text_client("agent.writer").unwrap();
        assert_eq!(
            (tc.account_id, tc.model.as_str()),
            (mimo.id, "mimo-v2.6-pro")
        );
        assert!(!s.get_account(old.id).unwrap().enabled);
        s.set_account_enabled(mimo.id, false).unwrap();
        assert!(
            s.text_client("agent.writer").is_err(),
            "nothing left to use"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
