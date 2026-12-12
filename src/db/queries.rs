use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
};

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use super::Database;
use crate::ingest::{
    parser::{ParsedEvent, Usage},
    pricing,
    state::{ACTIVE_MS, Runtime, Status},
};
use crate::notify::Alert;
use crate::proc::OrphanCandidate;

#[derive(Debug, PartialEq, Serialize)]
pub struct OrphanRecord {
    #[serde(flatten)]
    pub process: OrphanCandidate,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

#[derive(Serialize)]
pub struct SessionSummary {
    pub status: String,
    pub session_id: String,
    pub harness: String,
    pub location: String,
    pub cwd: String,
    pub repo_root: Option<String>,
    pub git_branch: Option<String>,
    pub started_at: String,
    pub last_event_at: String,
    pub last_tool_name: Option<String>,
    pub consecutive_errors: i64,
    pub model: String,
    /// Uncached input only, exclusive of both cache categories on all harnesses.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub est_cost_usd: f64,
    pub priced: bool,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct SearchHit {
    pub session_id: String,
    pub role: String,
    pub snippet: String,
    pub recorded_at: String,
}

impl Database {
    /// Switch the derived index and checkpoint together in the first new batch.
    pub fn select_antigravity_source(&self, session: &str, path: &str) -> Result<()> {
        let previous: Option<String> = self
            .conn
            .query_row(
                "SELECT path FROM antigravity_sources WHERE session_id=?1",
                [session],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(previous) = previous {
            self.conn
                .execute("DELETE FROM file_offsets WHERE path=?1", [previous])?;
            self.conn
                .execute("DELETE FROM transcript_fts WHERE session_id=?1", [session])?;
            // Usage, snapshots and pending calls reference the session with ON DELETE CASCADE.
            self.conn.execute(
                "DELETE FROM sessions WHERE session_id=?1 AND harness='antigravity'",
                [session],
            )?;
        }
        self.conn.execute(
            "INSERT INTO antigravity_sources(session_id,path) VALUES (?1,?2)",
            (session, path),
        )?;
        Ok(())
    }

    /// Return only identities newly inserted by this transaction.
    pub fn sync_orphan_processes<'a>(
        &self,
        orphans: &'a [OrphanCandidate],
        now: &str,
    ) -> Result<Vec<&'a OrphanCandidate>> {
        let tx = self.begin_batch()?;
        let mut stale = tx
            .prepare("SELECT pid,start_time_sec FROM orphan_processes")?
            .query_map([], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u64>(1)?)))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut new = Vec::new();
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO orphan_processes
                 (pid,start_time_sec,name,cmdline,cwd,repo_root,bound_ports,memory_bytes,
                  cpu_pct,reason,first_seen_at,last_seen_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)
                 ON CONFLICT(pid,start_time_sec) DO UPDATE SET
                    name=excluded.name, cmdline=excluded.cmdline, cwd=excluded.cwd,
                    repo_root=excluded.repo_root, bound_ports=excluded.bound_ports,
                    memory_bytes=excluded.memory_bytes, cpu_pct=excluded.cpu_pct,
                    reason=excluded.reason, last_seen_at=excluded.last_seen_at",
            )?;
            for p in orphans {
                if !stale.remove(&(p.pid, p.start_time_sec)) {
                    new.push(p);
                }
                upsert.execute(params![
                    p.pid,
                    p.start_time_sec,
                    p.name,
                    p.cmdline,
                    p.cwd,
                    p.repo_root,
                    serde_json::to_string(&p.bound_ports)?,
                    p.memory_bytes,
                    p.cpu_pct,
                    p.reason,
                    now
                ])?;
            }
            // Use the complete identity, even if two scans share a timestamp.
            let mut delete = tx.prepare_cached(
                "DELETE FROM orphan_processes WHERE pid=?1 AND start_time_sec=?2",
            )?;
            for identity in stale {
                delete.execute(identity)?;
            }
        }
        tx.commit()?;
        Ok(new)
    }

    pub fn list_orphan_processes(&self) -> Result<Vec<OrphanRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT pid,start_time_sec,name,cmdline,cwd,repo_root,coalesce(bound_ports,'[]'),
                    memory_bytes,cpu_pct,reason,first_seen_at,last_seen_at
             FROM orphan_processes ORDER BY pid,start_time_sec",
        )?;
        let mut rows = stmt.query([])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            records.push(OrphanRecord {
                process: OrphanCandidate {
                    pid: row.get(0)?,
                    start_time_sec: row.get(1)?,
                    name: row.get(2)?,
                    cmdline: row.get(3)?,
                    cwd: row.get(4)?,
                    repo_root: row.get(5)?,
                    bound_ports: serde_json::from_str(&row.get::<_, String>(6)?)?,
                    memory_bytes: row.get(7)?,
                    cpu_pct: row.get(8)?,
                    reason: row.get(9)?,
                },
                first_seen_at: row.get(10)?,
                last_seen_at: row.get(11)?,
            });
        }
        Ok(records)
    }

    /// Returns whether this is the first event for the session.
    pub fn upsert_session(&self, e: &ParsedEvent) -> Result<bool> {
        let inserted = self.conn.prepare_cached(
            "INSERT INTO sessions(session_id,harness,parent_session_id,parent_uuid,cwd,repo_root,
                                  git_branch,model,started_at,last_event_at,last_tool_name,consecutive_errors)
             VALUES (?1,?2,?3,?4,coalesce(?5,''),?6,?7,?8,?9,?9,?10,?11)
             ON CONFLICT(session_id) DO NOTHING"
        )?.execute(params![e.session_id, e.harness, e.parent_session_id, e.parent_uuid, e.cwd,
            e.repo_root, e.git_branch, e.model, e.timestamp, e.tool, e.errors])?;
        if inserted != 0 {
            return Ok(true);
        }
        // An older history copy can extend the start without undoing live state.
        self.conn.prepare_cached(
            "UPDATE sessions SET
                started_at = CASE WHEN started_at='' OR (?2<>'' AND ?2<started_at) THEN ?2 ELSE started_at END,
                parent_session_id = coalesce(?3,parent_session_id),
                parent_uuid = coalesce(parent_uuid,?4),
                last_event_at = max(last_event_at,?2),
                cwd = CASE WHEN ?2='' OR ?2 >= last_event_at OR cwd='' THEN coalesce(?5,cwd) ELSE cwd END,
                repo_root = CASE WHEN ?5 IS NOT NULL AND (?2='' OR ?2 >= last_event_at OR cwd='') THEN ?6 ELSE repo_root END,
                git_branch = CASE WHEN ?2='' OR ?2 >= last_event_at OR git_branch IS NULL THEN coalesce(?7,git_branch) ELSE git_branch END,
                model = CASE WHEN ?2='' OR ?2 >= last_event_at OR model IS NULL THEN coalesce(?8,model) ELSE model END,
                last_tool_name = CASE WHEN ?2='' OR ?2 >= last_event_at THEN coalesce(?9,last_tool_name) ELSE last_tool_name END,
                consecutive_errors = CASE WHEN ?2<>'' AND ?2 < last_event_at THEN consecutive_errors
                    WHEN ?10 THEN ?11 ELSE consecutive_errors + ?11 END
             WHERE session_id=?1"
        )?.execute(params![e.session_id,e.timestamp,e.parent_session_id,e.parent_uuid,e.cwd,
            e.repo_root,e.git_branch,e.model,e.tool,e.reset_errors,e.errors])?;
        Ok(false)
    }

    /// Called inside the same write transaction as the log offset and session.
    pub fn record_activity(&self, event: &ParsedEvent, now: i64, live: bool) -> Result<()> {
        let at = match chrono::DateTime::parse_from_rfc3339(&event.timestamp) {
            Ok(time) => time.timestamp_millis().min(now),
            Err(_) if live => now,
            Err(_) => return Ok(()),
        };
        if now.saturating_sub(at) > ACTIVE_MS {
            return Ok(());
        }
        let (latest, saved): (String, Option<String>) = self
            .conn
            .prepare_cached(
                "SELECT s.last_event_at,r.signals FROM sessions s
             LEFT JOIN session_runtime r USING(session_id) WHERE s.session_id=?1",
            )?
            .query_row([&event.session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if !event.timestamp.is_empty() && event.timestamp < latest {
            return Ok(());
        }
        let mut runtime: Runtime = saved
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        runtime.apply(at, &event.signals);
        self.conn
            .prepare_cached(
                "INSERT INTO session_runtime(session_id,signals) VALUES (?1,?2)
             ON CONFLICT(session_id) DO UPDATE SET signals=excluded.signals",
            )?
            .execute(params![event.session_id, serde_json::to_string(&runtime)?])?;
        Ok(())
    }

    /// Return the current alertable set only after committing the corresponding statuses.
    pub fn evaluate_sessions(&self, now: i64) -> Result<Vec<Alert>> {
        let tx = self.begin_batch()?;
        let mut alerts = Vec::new();
        let mut changes = Vec::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT session_id,signals,consecutive_errors,status,harness,coalesce(repo_root,cwd)
                 FROM session_runtime JOIN sessions USING(session_id)"
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let runtime: Runtime = serde_json::from_str(&row.get::<_, String>(1)?)?;
                let previous: String = row.get(3)?;
                let status = runtime.classify(now, row.get(2)?, &previous);
                if matches!(status, Status::Waiting | Status::Looping) {
                    alerts.push(Alert {
                        session_id: row.get(0)?,
                        status,
                        harness: row.get(4)?,
                        location: row.get(5)?,
                    });
                }
                if status == Status::Idle || status.as_str() != previous {
                    changes.push((row.get::<_, String>(0)?, status));
                }
            }
        }
        for (session, status) in changes {
            tx.prepare_cached("UPDATE sessions SET status=?2 WHERE session_id=?1")?
                .execute(params![session, status.as_str()])?;
            if status == Status::Idle {
                tx.prepare_cached("DELETE FROM session_runtime WHERE session_id=?1")?
                    .execute([session])?;
            }
        }
        tx.commit()?;
        Ok(alerts)
    }

    pub fn record_message_usage(&self, e: &ParsedEvent, usage: &Usage) -> Result<()> {
        let model = match &e.model {
            Some(model) => model.clone(),
            None => self
                .conn
                .prepare_cached("SELECT coalesce(model,'') FROM sessions WHERE session_id=?1")?
                .query_row([&e.session_id], |row| row.get(0))?,
        };
        let tokens = usage.tokens;
        let cost = e
            .reported_cost
            .unwrap_or_else(|| pricing::estimate(&model, tokens));
        self.conn
            .prepare_cached(
                "INSERT INTO message_usage
             (message_id,session_id,model,input_tokens,output_tokens,cache_read_tokens,
              cache_creation_tokens,est_cost_usd,recorded_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(message_id) DO UPDATE SET
                model=excluded.model,input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens,
                cache_read_tokens=excluded.cache_read_tokens,cache_creation_tokens=excluded.cache_creation_tokens,
                est_cost_usd=excluded.est_cost_usd,recorded_at=excluded.recorded_at
             WHERE ?10 AND excluded.session_id=message_usage.session_id",
            )?
            .execute(params![
                usage.message_id,
                e.session_id,
                model,
                tokens.input,
                tokens.output,
                tokens.cache_read,
                tokens.cache_creation,
                cost,
                e.timestamp,
                e.message_key.is_some()
            ])?;
        Ok(())
    }

    // The caller holds the writer transaction. FTS rows for one snapshot are contiguous.
    pub fn index_snapshot(&self, e: &ParsedEvent, key: &str) -> Result<bool> {
        fn fingerprint(value: &impl Hash) -> i64 {
            let mut hash = DefaultHasher::new();
            value.hash(&mut hash);
            hash.finish() as i64
        }
        let signals = fingerprint(&e.signals);
        let entries = fingerprint(&e.entries);
        let previous = self
            .conn
            .prepare_cached(
                "SELECT signals_hash, entries_hash, first_entry, last_entry FROM message_snapshots
             WHERE message_id=?1 AND session_id=?2",
            )?
            .query_row(params![key, e.session_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })
            .optional()?;
        let changed = previous.is_none_or(|p| p.0 != signals);
        if previous.is_some_and(|p| p.1 == entries) || (previous.is_some() && e.entries.is_empty())
        {
            if changed && !e.signals.is_empty() {
                self.conn
                    .prepare_cached(
                        "UPDATE message_snapshots SET signals_hash=?2 WHERE message_id=?1",
                    )?
                    .execute(params![key, signals])?;
            }
            return Ok(changed);
        }
        if let Some((_, _, Some(first), Some(last))) = previous {
            self.conn
                .prepare_cached("DELETE FROM transcript_fts WHERE rowid BETWEEN ?1 AND ?2")?
                .execute((first, last))?;
        }
        let mut first = None;
        let mut last = None;
        for (role, text) in &e.entries {
            self.insert_transcript_entry(&e.session_id, role, text, &e.timestamp)?;
            last = Some(self.conn.last_insert_rowid());
            first = first.or(last);
        }
        self.conn.prepare_cached("INSERT OR REPLACE INTO message_snapshots
            (message_id,session_id,signals_hash,entries_hash,first_entry,last_entry) VALUES (?1,?2,?3,?4,?5,?6)")?
            .execute(params![key,e.session_id,signals,entries,first,last])?;
        Ok(changed)
    }

    pub fn insert_transcript_entry(
        &self,
        session: &str,
        role: &str,
        text: &str,
        time: &str,
    ) -> Result<()> {
        let content = &text[..text.floor_char_boundary(16 * 1024)];
        self.conn.prepare_cached(
            "INSERT INTO transcript_fts (session_id,role,content,recorded_at) VALUES (?1,?2,?3,?4)"
        )?.execute(params![session,role,content,time])?;
        Ok(())
    }

    pub fn list_sessions_summary(&self) -> Result<Vec<SessionSummary>> {
        self.session_summaries(None)
    }

    pub fn session_summary(&self, id: &str) -> Result<Option<SessionSummary>> {
        Ok(self.session_summaries(Some(id))?.pop())
    }

    fn session_summaries(&self, id: Option<&str>) -> Result<Vec<SessionSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.session_id,s.harness,coalesce(s.repo_root,s.cwd),coalesce(s.model,''),
                    coalesce(sum(u.input_tokens),0),
                    coalesce(sum(u.est_cost_usd),0.0),s.status,s.cwd,s.repo_root,s.git_branch,
                    s.started_at,s.last_event_at,s.consecutive_errors,s.last_tool_name,
                    coalesce(sum(u.output_tokens),0),coalesce(sum(u.cache_read_tokens),0),
                    coalesce(sum(u.cache_creation_tokens),0)
             FROM sessions s LEFT JOIN message_usage u ON s.session_id=u.session_id
             WHERE ?1 IS NULL OR s.session_id=?1
             GROUP BY s.session_id ORDER BY s.last_event_at DESC,s.session_id",
        )?;
        let rows = stmt.query_map([id], |row| {
            let harness: String = row.get(1)?;
            let model: String = row.get(3)?;
            let est_cost_usd = row.get(5)?;
            let input_tokens = row.get(4)?;
            let output_tokens = row.get(14)?;
            let cache_read_tokens = row.get(15)?;
            let cache_creation_tokens = row.get(16)?;
            let total_tokens =
                input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens;
            let priced = est_cost_usd != 0.
                || (pricing::is_priced(&model)
                    && (total_tokens > 0 || !matches!(harness.as_str(), "cursor" | "antigravity")));
            Ok(SessionSummary {
                session_id: row.get(0)?,
                harness,
                location: row.get(2)?,
                priced,
                model,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                total_tokens,
                est_cost_usd,
                status: row.get(6)?,
                cwd: row.get(7)?,
                repo_root: row.get(8)?,
                git_branch: row.get(9)?,
                started_at: row.get(10)?,
                last_event_at: row.get(11)?,
                consecutive_errors: row.get(12)?,
                last_tool_name: row.get(13)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn search_transcripts(&self, query: &str, limit: u32) -> Result<Vec<SearchHit>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id,role,snippet(transcript_fts,2,'[',']','…',18),recorded_at
             FROM transcript_fts WHERE transcript_fts MATCH ?1 ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, limit], |row| {
            Ok(SearchHit {
                session_id: row.get(0)?,
                role: row.get(1)?,
                snippet: row.get(2)?,
                recorded_at: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn snapshots_preserve_first_seen_and_prune_by_process_identity() -> Result<()> {
        let db = Database::open(Path::new(":memory:"))?;
        let mut snapshot = [OrphanCandidate {
            pid: 7,
            start_time_sec: 99,
            name: "node".into(),
            cmdline: "node vite".into(),
            cwd: Some("work".into()),
            repo_root: None,
            bound_ports: vec![3000],
            memory_bytes: 100,
            cpu_pct: 1.0,
            reason: "dead_parent".into(),
        }];
        assert_eq!(db.sync_orphan_processes(&snapshot, "a")?, [&snapshot[0]]);
        snapshot[0].memory_bytes = 200;
        snapshot[0].cpu_pct = 5.5;
        snapshot[0].bound_ports = vec![4000, 5000];
        assert!(db.sync_orphan_processes(&snapshot, "b")?.is_empty());
        let rows = db.list_orphan_processes()?;
        assert_eq!(rows[0].process, snapshot[0]);
        assert_eq!(rows[0].first_seen_at, "a");
        assert_eq!(rows[0].last_seen_at, "b");
        snapshot[0].start_time_sec += 1;
        assert_eq!(db.sync_orphan_processes(&snapshot, "b")?, [&snapshot[0]]);
        let rows = db.list_orphan_processes()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].first_seen_at, "b");
        db.sync_orphan_processes(&[], "b")?;
        assert!(db.list_orphan_processes()?.is_empty());
        Ok(())
    }

    #[test]
    fn snippets_are_ranked_limited_and_utf8_safe() -> Result<()> {
        let db = Database::open(Path::new(":memory:"))?;
        let text = format!("running {}🦀 omitted", "x".repeat(16375));
        db.insert_transcript_entry("s1", "assistant", &text, "")?;
        let hits = db.search_transcripts("run", 1)?;
        assert_eq!(hits[0].session_id, "s1");
        assert!(hits[0].snippet.contains("[running]"));
        assert!(db.search_transcripts("omitted", 10)?.is_empty());
        assert!(db.search_transcripts("run", 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn older_events_preserve_latest_state_and_tool_success_resets_errors() -> Result<()> {
        let db = Database::open(Path::new(":memory:"))?;
        let mut event = ParsedEvent {
            session_id: "s".into(),
            timestamp: "2".into(),
            model: Some("latest".into()),
            tool: Some("tool".into()),
            errors: 1,
            ..Default::default()
        };
        assert!(db.upsert_session(&event)?);
        event.timestamp = "1".into();
        event.model = Some("older".into());
        assert!(!db.upsert_session(&event)?);
        event.timestamp = "3".into();
        event.model = None;
        db.upsert_session(&event)?;
        let query = "SELECT started_at,last_event_at,model,consecutive_errors FROM sessions";
        let row: (String, String, String, i64) = db.conn.query_row(query, [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        assert_eq!(row, ("1".into(), "3".into(), "latest".into(), 2));
        event.reset_errors = true;
        event.errors = 0;
        db.upsert_session(&event)?;
        assert_eq!(db.conn.query_row(query, [], |r| r.get::<_, i64>(3))?, 0);
        Ok(())
    }
}
