use std::{fs, path::Path};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

mod queries;
pub use queries::{OrphanRecord, SearchHit, SessionSummary};

pub struct Database {
    conn: Connection,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileOffset {
    pub harness: String,
    pub byte_offset: i64,
    pub file_size: i64,
    pub modified_ms: i64,
    pub parser_state: String,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }

        let mut conn =
            Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;

        let tx = conn.transaction()?;
        tx.execute_batch(include_str!("schema.sql"))
            .context("could not apply SQLite schema")?;
        let has_state: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('file_offsets') WHERE name='parser_state')",
            [], |row| row.get(0),
        )?;
        if !has_state {
            // Step 2 only logged lines. Replay those files once to populate the index.
            tx.execute_batch(
                "ALTER TABLE file_offsets ADD COLUMN parser_state TEXT NOT NULL DEFAULT '{}';
                 UPDATE file_offsets SET byte_offset = 0;
                 ALTER TABLE sessions ADD COLUMN parent_uuid TEXT;",
            )?;
        }
        if tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == 0 {
            // Existing checkpoints skip old session metadata. Repair only the paths
            // without replaying log files or duplicating transcript entries.
            let mut repos = crate::ingest::parser::RepoCache::default();
            let mut select =
                tx.prepare("SELECT session_id,cwd FROM sessions WHERE cwd LIKE 'file://%'")?;
            let mut update =
                tx.prepare("UPDATE sessions SET cwd=?2,repo_root=?3 WHERE session_id=?1")?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                let (cwd, root) = repos.resolve(&row.get::<_, String>(1)?);
                update.execute(params![row.get::<_, String>(0)?, cwd, root])?;
            }
            tx.pragma_update(None, "user_version", 1)?;
        }
        tx.commit()?;
        Ok(Self { conn })
    }

    pub fn begin_batch(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }

    pub fn get_file_offset(&self, path: &str) -> Result<Option<FileOffset>> {
        self.conn
            .query_row(
                "SELECT harness, byte_offset, file_size, modified_ms, parser_state
                 FROM file_offsets WHERE path = ?1",
                [path],
                |row| {
                    Ok(FileOffset {
                        harness: row.get(0)?,
                        byte_offset: row.get(1)?,
                        file_size: row.get(2)?,
                        modified_ms: row.get(3)?,
                        parser_state: row.get(4)?,
                    })
                },
            )
            .optional()
            .context("could not read file offset")
    }

    pub fn upsert_file_offset(&self, path: &str, offset: &FileOffset) -> Result<()> {
        self.conn.execute(
            "INSERT INTO file_offsets (path, harness, byte_offset, file_size, modified_ms, parser_state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 harness = excluded.harness,
                 byte_offset = excluded.byte_offset,
                 file_size = excluded.file_size,
                 modified_ms = excluded.modified_ms,
                 parser_state = excluded.parser_state",
            params![
                path,
                offset.harness,
                offset.byte_offset,
                offset.file_size,
                offset.modified_ms,
                offset.parser_state,
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn repairs_checkpointed_file_uris_and_finds_git_root() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("old.db");
        let repo = temp.path().join("test repo #1");
        fs::create_dir_all(repo.join(".git"))?;
        let uri = format!(
            "file:///{}",
            repo.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
                .replace('%', "%25")
                .replace('#', "%23")
                .replace('?', "%3F")
                .replace(' ', "%20")
        );
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute(
            "INSERT INTO sessions(session_id,harness,cwd,started_at,last_event_at)
                       VALUES ('s','codex',?1,'','')",
            [format!("{uri}/subdir")],
        )?;
        drop(conn);
        let db = Database::open(&path)?;
        let (cwd, root): (String, String) =
            db.conn
                .query_row("SELECT cwd,repo_root FROM sessions", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
        assert_eq!(Path::new(&cwd), repo.join("subdir"));
        assert_eq!(Path::new(&root), repo);
        Ok(())
    }

    #[test]
    fn old_log_only_checkpoints_are_reset_exactly_once() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("legacy.db");
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute_batch(
            "ALTER TABLE file_offsets DROP COLUMN parser_state;
             ALTER TABLE sessions DROP COLUMN parent_uuid;
             INSERT INTO file_offsets VALUES ('example','codex',100,100,1);",
        )?;
        drop(conn);
        let db = Database::open(&path)?;
        let mut offset = db.get_file_offset("example")?.unwrap();
        assert_eq!(offset.byte_offset, 0);
        offset.byte_offset = 100;
        db.upsert_file_offset("example", &offset)?;
        drop(db);
        assert_eq!(
            Database::open(&path)?.get_file_offset("example")?,
            Some(offset)
        );
        Ok(())
    }

    #[test]
    fn enables_wal_normal_sync_and_foreign_keys() -> Result<()> {
        let temp = tempdir()?;
        let db = Database::open(&temp.path().join("strayd.db"))?;
        let mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let sync: i64 = db
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        let foreign_keys: bool = db
            .conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        assert_eq!(mode, "wal");
        assert_eq!(sync, 1);
        assert!(foreign_keys);
        Ok(())
    }

    #[test]
    fn transcript_fts_supports_stemmed_search() -> Result<()> {
        let temp = tempdir()?;
        let db = Database::open(&temp.path().join("strayd.db"))?;
        db.conn.execute(
            "INSERT INTO transcript_fts (session_id, role, content, recorded_at)
             VALUES ('s1', 'assistant', 'Running tests', '2026-01-01T00:00:00Z')",
            [],
        )?;
        let session_id: String = db.conn.query_row(
            "SELECT session_id FROM transcript_fts WHERE transcript_fts MATCH ?1",
            ["run"],
            |row| row.get(0),
        )?;
        assert_eq!(session_id, "s1");
        Ok(())
    }

    #[test]
    fn file_offset_upsert_survives_reopening_and_migration() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("strayd.db");
        let db = Database::open(&path)?;
        let log = "logs/session.jsonl";
        assert_eq!(db.get_file_offset(log)?, None);

        let initial = FileOffset {
            harness: "claude".into(),
            byte_offset: 32,
            file_size: 64,
            modified_ms: 1000,
            parser_state: "{}".into(),
        };
        db.upsert_file_offset(log, &initial)?;
        assert_eq!(db.get_file_offset(log)?, Some(initial));

        let updated = FileOffset {
            harness: "codex".into(),
            byte_offset: 80,
            file_size: 96,
            modified_ms: 2000,
            parser_state: "{}".into(),
        };
        db.upsert_file_offset(log, &updated)?;
        drop(db);

        let reopened = Database::open(&path)?;
        assert_eq!(reopened.get_file_offset(log)?, Some(updated));
        Ok(())
    }
}
