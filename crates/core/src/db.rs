use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;

/// Applied in order; `PRAGMA user_version` records how many have run.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_scene_location.sql"),
    include_str!("../migrations/0003_provider_calls.sql"),
    include_str!("../migrations/0004_generation_uid.sql"),
    include_str!("../migrations/0005_remix.sql"),
    include_str!("../migrations/0006_remake.sql"),
    include_str!("../migrations/0007_cast.sql"),
    include_str!("../migrations/0008_canvas.sql"),
    include_str!("../migrations/0009_node_orphans.sql"),
    include_str!("../migrations/0010_retired_protocols.sql"),
    include_str!("../migrations/0011_novel.sql"),
];

pub fn open(path: &Path) -> Result<Connection> {
    let conn =
        Connection::open(path).with_context(|| t!("error.open_db", path = path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    setup(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    setup(Connection::open_in_memory()?)
}

fn setup(mut conn: Connection) -> Result<Connection> {
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut conn)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let done: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .with_context(|| t!("error.migration", n = i + 1))?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn migrates_twice_without_error() {
        let conn = super::open_in_memory().unwrap();
        let v: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v as usize, super::MIGRATIONS.len());
        let mut conn = conn;
        super::migrate(&mut conn).unwrap();
    }

    #[test]
    fn now_is_iso8601() {
        let s = super::now();
        assert_eq!(s.len(), 20);
        assert!(s.starts_with("20") && s.ends_with('Z'));
    }
}
