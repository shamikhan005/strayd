use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use walkdir::WalkDir;

use crate::config::Config;
use crate::db::{Database, FileOffset, SessionSummary};
use crate::notify::Alerts;

mod antigravity;
mod claude;
mod codex;
mod cursor;
mod gemini;
mod opencode;
pub mod parser;
pub mod pricing;
pub mod state;

pub struct RawLogLine<'a> {
    pub harness: &'a str,
    pub line: &'a str,
}

pub struct Tailer {
    opencode: Option<opencode::Source>,
    db: Database,
    stop: Arc<AtomicBool>,
    repos: parser::RepoCache,
    live: bool,
    alerts: Alerts,
}

impl Tailer {
    pub fn new(db: Database, stop: Arc<AtomicBool>) -> Self {
        Self {
            opencode: None,
            db,
            stop,
            repos: parser::RepoCache::default(),
            live: false,
            alerts: Alerts::default(),
        }
    }

    pub fn with_alerts(mut self, alerts: Alerts) -> Self {
        self.alerts = alerts;
        self
    }

    fn evaluate(&mut self, now: i64) -> Result<()> {
        let snapshot = self.db.evaluate_sessions(now)?;
        self.alerts.update(snapshot, self.live);
        Ok(())
    }

    fn roots(config: &Config) -> Result<Vec<(PathBuf, &'static str)>> {
        let mut roots = Vec::new();
        for (dir, harness) in [
            (&config.claude_projects_dir, "claude"),
            (&config.codex_sessions_dir, "codex"),
            (&config.gemini_tmp, "gemini"),
            (&config.cursor_projects_dir, "cursor"),
            (&config.grok_home, "grok"),
        ]
        .into_iter()
        .chain(
            config
                .antigravity_roots
                .iter()
                .map(|dir| (dir, "antigravity")),
        ) {
            if dir.is_dir() {
                roots.push((std::path::absolute(dir)?, harness));
            } else if harness == "antigravity" {
                tracing::debug!(path = %dir.display(), "Skipping missing Antigravity brain");
            } else {
                tracing::warn!(path = %dir.display(), "Log directory unavailable, skipping");
            }
        }
        Ok(roots)
    }

    pub fn summary(mut self, config: &Config) -> Result<Vec<SessionSummary>> {
        self.scan_roots(&Self::roots(config)?);
        self.poll_opencode(&config.opencode_db);
        self.evaluate(Utc::now().timestamp_millis())?;
        self.db.list_sessions_summary()
    }

    /// Scan and index on the same blocking worker, in file order.
    pub fn run(mut self, config: &Config) -> Result<()> {
        let (events, pending) = mpsc::sync_channel(256);
        let rescan = Arc::new(AtomicBool::new(false));
        let overflow = Arc::clone(&rescan);
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                match result {
                    Ok(event) if event.need_rescan() => overflow.store(true, Ordering::Release),
                    Ok(event)
                        if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
                            || (matches!(event.kind, EventKind::Remove(_))
                                && event
                                    .paths
                                    .iter()
                                    .any(|p| p.ends_with("transcript_full.jsonl"))) =>
                    {
                        // Never block the OS callback. A scan recovers any dropped paths.
                        if events.try_send(event).is_err() {
                            overflow.store(true, Ordering::Release);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "Filesystem notification failed"),
                }
            },
            notify::Config::default().with_follow_symlinks(false),
        )?;

        let roots = Self::roots(config)?;
        for (root, _) in &roots {
            if let Err(error) = watcher.watch(root, RecursiveMode::Recursive) {
                tracing::warn!(path = %root.display(), %error, "Could not watch log directory");
            }
        }

        // Register watches before scanning so writes during startup are queued.
        self.scan_roots(&roots);
        self.poll_opencode(&config.opencode_db);
        let interval = Duration::from_secs(3);
        let mut poll = Instant::now() + interval;
        if !self.stop.load(Ordering::Acquire) {
            self.evaluate(Utc::now().timestamp_millis())?;
            let rows = self.db.list_sessions_summary()?;
            let tokens: i64 = rows.iter().map(|r| r.total_tokens).sum();
            let cost: f64 = rows.iter().map(|r| r.est_cost_usd).sum();
            tracing::info!(
                sessions = rows.len(),
                tokens,
                api_equiv_usd = format_args!("{cost:.4}"),
                "Startup scan complete"
            );
            self.live = true;
        }
        let period = Duration::from_secs(2);
        let mut tick = Instant::now() + period;
        while !self.stop.load(Ordering::Acquire) {
            if Instant::now() >= poll {
                self.poll_opencode(&config.opencode_db);
                poll = Instant::now() + interval;
            }
            if Instant::now() >= tick {
                if let Err(error) = self.evaluate(Utc::now().timestamp_millis()) {
                    tracing::warn!(%error, "Could not update session states");
                }
                tick = Instant::now() + period;
            }
            if rescan.swap(false, Ordering::AcqRel) {
                self.scan_roots(&roots);
            }
            match pending.recv_timeout(
                tick.min(poll)
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250)),
            ) {
                Ok(event) => self.handle_event(&roots, event),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    fn scan_roots(&mut self, roots: &[(PathBuf, &str)]) {
        for (root, harness) in roots {
            if *harness == "antigravity" {
                antigravity::scan(self, roots, root);
            } else {
                self.scan(root, root, harness);
            }
        }
    }

    fn poll_opencode(&mut self, path: &Path) {
        if let Err(error) = opencode::poll(self, path) {
            tracing::warn!(%error, "Could not poll OpenCode");
        }
    }

    fn scan(&mut self, root: &Path, subtree: &Path, harness: &str) {
        for entry in WalkDir::new(subtree) {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            match entry {
                Ok(entry) if entry.file_type().is_file() => {
                    self.process(root, entry.path(), harness)
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "Could not scan log entry"),
            }
        }
    }

    fn handle_event(&mut self, roots: &[(PathBuf, &str)], event: Event) {
        for path in event.paths {
            let Some((root, harness)) = roots.iter().find(|(root, _)| path.starts_with(root))
            else {
                continue;
            };
            if *harness == "antigravity" {
                antigravity::changed(self, roots, root, &path);
                continue;
            }
            let Ok(metadata) = path.symlink_metadata() else {
                // A rename can include the old path after it has disappeared.
                continue;
            };
            if metadata.is_file() {
                self.process(root, &path, harness);
            } else if metadata.is_dir()
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
                )
            {
                // A new subtree may already contain logs before its watch is active.
                self.scan(root, &path, harness);
            }
        }
    }

    fn process(&mut self, root: &Path, path: &Path, harness: &str) {
        let Ok(relative) = path.strip_prefix(root) else {
            return;
        };
        let ext = path.extension().and_then(|s| s.to_str());
        let parent = relative.iter().nth(1);
        match harness {
            "gemini"
                if relative.iter().count() != 3
                    || !parent.is_some_and(|s| s == "chats")
                    || !path
                        .file_name()
                        .is_some_and(|s| s.to_string_lossy().starts_with("session-")) =>
            {
                return;
            }
            "cursor"
                if !parent.is_some_and(|s| s == "agent-transcripts")
                    || relative.iter().count() < 3 =>
            {
                return;
            }
            _ => {}
        }
        let result = match (harness, ext) {
            ("gemini", Some("json")) => gemini::legacy(self, path),
            ("grok", Some("jsonl")) => self.tail_file(path, "cursor"),
            (_, Some("jsonl")) => self.tail_file(path, harness),
            _ => return,
        };
        if let Err(error) = result {
            tracing::warn!(path = %path.display(), %error, "Could not tail log file");
        }
    }

    fn tail_file(&mut self, path: &Path, harness: &str) -> Result<()> {
        // Watch events and directory walks can spell the same path differently.
        let absolute = std::path::absolute(path)?;
        let path = absolute.as_path();
        let key = path.to_str().context("log path is not valid UTF-8")?;
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        let size = i64::try_from(metadata.len())?;
        let modified_ms = DateTime::<Utc>::from(metadata.modified()?).timestamp_millis();
        if self.db.get_file_offset(key)?.is_some_and(|saved| {
            saved.harness == harness
                && saved.byte_offset == size
                && saved.modified_ms == modified_ms
        }) {
            return Ok(());
        }
        // A second scanner (e.g. --summary) can advance the offset between
        // transactions. Read each batch from the latest committed checkpoint.
        let mut reader = BufReader::new(file);
        let mut bytes = Vec::new();
        while !self.stop.load(Ordering::Acquire) {
            let batch = self.db.begin_batch()?;
            let saved = self
                .db
                .get_file_offset(key)?
                .filter(|row| row.harness == harness && row.byte_offset >= 0);
            if harness == "antigravity" && saved.is_none() {
                self.db
                    .select_antigravity_source(&antigravity::session_id(path)?, key)?;
            }
            let mut offset = saved.unwrap_or_else(|| FileOffset {
                harness: harness.to_owned(),
                byte_offset: 0,
                file_size: size,
                modified_ms,
                parser_state: "{}".into(),
            });
            if offset.byte_offset > size {
                if reader.get_ref().metadata()?.len() > metadata.len() {
                    // Another scan has already read beyond this snapshot.
                    break;
                }
                offset.byte_offset = 0;
                offset.parser_state = "{}".into();
            }
            offset.file_size = size;
            offset.modified_ms = modified_ms;
            let mut state = parser::State::restore(harness, &offset.parser_state)?;
            let start = u64::try_from(offset.byte_offset)?;
            reader.seek(SeekFrom::Start(start))?;
            let mut chunk = reader.by_ref().take(metadata.len() - start);
            let mut finished = false;
            while !self.stop.load(Ordering::Acquire) {
                bytes.clear();
                let count = chunk.read_until(b'\n', &mut bytes)?;
                if bytes.last() != Some(&b'\n') {
                    // Keep incomplete bytes on disk, including split UTF-8 characters.
                    finished = true;
                    break;
                }
                let line = String::from_utf8_lossy(&bytes);
                let raw = RawLogLine {
                    harness,
                    line: line.trim_end_matches(['\r', '\n']),
                };
                for event in parser::parse(raw, &mut state, path, &mut self.repos) {
                    Self::persist(&self.db, event, self.live)?;
                }
                offset.byte_offset += i64::try_from(count)?;
                if offset.byte_offset - start as i64 >= 256 * 1024 {
                    break;
                }
            }
            offset.parser_state = serde_json::to_string(&state)?;
            self.db.upsert_file_offset(key, &offset)?;
            batch.commit()?;
            if self.live {
                self.evaluate(Utc::now().timestamp_millis())?;
            }
            if finished || offset.byte_offset == size {
                break;
            }
        }
        Ok(())
    }

    fn persist(db: &Database, mut event: parser::ParsedEvent, live: bool) -> Result<()> {
        let harness = event.harness;
        if let Some(key) = &event.message_key {
            if !db.index_snapshot(&event, key)? {
                event.signals.clear();
                event.reset_errors = false;
                event.had_tool_error = false;
                event.errors = 0;
            }
        } else {
            for (role, text) in &event.entries {
                db.insert_transcript_entry(&event.session_id, role, text, &event.timestamp)?;
            }
        }
        let new = db.upsert_session(&event)?;
        db.record_activity(&event, Utc::now().timestamp_millis(), live)?;
        if let Some(usage) = &event.usage {
            db.record_message_usage(&event, usage)?;
        }
        if live && new {
            tracing::info!(harness, session = %event.session_id, "New session");
        }
        if live && event.had_tool_error {
            tracing::info!(harness, session = %event.session_id, "Tool error");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use tempfile::tempdir;

    fn setup(root: &Path) -> Result<Tailer> {
        Ok(Tailer::new(
            Database::open(&root.join("strayd.db"))?,
            Arc::default(),
        ))
    }

    #[test]
    fn undated_live_metadata_does_not_mask_a_timestamped_approval() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("session.jsonl");
        let mut tailer = setup(temp.path())?;
        tailer.live = true;
        let request = json!({"type":"event_msg",
            "timestamp":Utc::now()-chrono::Duration::seconds(15),
            "payload":{"type":"approval_request","request_id":"r"}});
        let meta = json!({"type":"session_meta","payload":{"id":"live"}});
        fs::write(&path, format!("{meta}\n{request}\n"))?;
        tailer.tail_file(&path, "codex")?;
        assert_eq!(tailer.db.list_sessions_summary()?[0].status, "waiting");
        Ok(())
    }

    #[test]
    fn pending_codex_call_survives_restart_and_resolves_by_id() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("session.jsonl");
        let now = Utc::now();
        let line = |kind: &str, payload: serde_json::Value| {
            format!(
                "{}\n",
                json!({"timestamp":now,"type":kind,"payload":payload})
            )
        };
        fs::write(
            &path,
            line("session_meta", json!({"id":"session"}))
                + &line(
                    "response_item",
                    json!({"type":"function_call","name":"shell","call_id":"one","arguments":"test"}),
                ),
        )?;
        let mut tailer = setup(temp.path())?;
        tailer.tail_file(&path, "codex")?;
        let status = |tailer: &mut Tailer, elapsed: i64| -> Result<String> {
            tailer.evaluate(now.timestamp_millis() + elapsed)?;
            Ok(tailer.db.list_sessions_summary()?.remove(0).status)
        };
        assert_eq!(status(&mut tailer, 0)?, "working");
        drop(tailer);
        let mut tailer = setup(temp.path())?;
        assert_eq!(status(&mut tailer, 10_000)?, "waiting");
        for (id, expected) in [("two", "waiting"), ("one", "working")] {
            append(
                &path,
                line(
                    "response_item",
                    json!({"type":"function_call_output","call_id":id,"output":"ok"}),
                )
                .as_bytes(),
            )?;
            tailer.tail_file(&path, "codex")?;
            assert_eq!(status(&mut tailer, 11_000)?, expected);
        }
        append(
            &path,
            line("event_msg", json!({"type":"task_complete"})).as_bytes(),
        )?;
        tailer.tail_file(&path, "codex")?;
        assert_eq!(status(&mut tailer, 12_000)?, "idle");
        Ok(())
    }

    #[test]
    fn claude_failures_trigger_looping_until_success_then_inactivity() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        let now = Utc::now();
        for (i, expected) in ["working", "working", "looping", "working"]
            .iter()
            .enumerate()
        {
            let row = json!({"sessionId":"demo","type":"user","timestamp":now,
                "message":{"content":[{"type":"tool_result","tool_use_id":i.to_string(),"is_error":i<3}]}});
            append(&path, format!("{row}\n").as_bytes())?;
            tailer.tail_file(&path, "claude")?;
            tailer.evaluate(now.timestamp_millis())?;
            assert_eq!(tailer.db.list_sessions_summary()?[0].status, *expected);
        }
        tailer.evaluate(now.timestamp_millis() + 60_001)?;
        assert_eq!(tailer.db.list_sessions_summary()?[0].status, "idle");
        Ok(())
    }

    fn append(path: &Path, bytes: &[u8]) -> Result<()> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(bytes)?;
        Ok(())
    }

    fn offset(tailer: &Tailer, path: &Path) -> Result<FileOffset> {
        tailer
            .db
            .get_file_offset(path.to_str().unwrap())?
            .context("missing offset")
    }

    fn user(text: &str) -> String {
        format!(
            "{}\n",
            json!({"type":"user","sessionId":"a","message":{"content":text}})
        )
    }

    #[test]
    fn append_two_lines_and_repeat_modify_without_duplicates() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("log.jsonl");
        File::create(&path)?;
        tailer.tail_file(&path, "claude")?;
        let data = format!("{}\r\n\n \t\r\n{}", user("one").trim_end(), user("twø"));
        append(&path, data.as_bytes())?;
        let roots = [(temp.path().to_owned(), "claude")];
        for _ in 0..3 {
            tailer.handle_event(
                &roots,
                Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone()),
            );
        }
        assert_eq!(tailer.db.search_transcripts("one OR twø", 10)?.len(), 2);
        let saved = offset(&tailer, &path)?;
        assert_eq!(saved.harness, "claude");
        assert_eq!(saved.byte_offset, data.len() as i64);
        assert_eq!(saved.file_size, data.len() as i64);
        assert_eq!(
            saved.modified_ms,
            DateTime::<Utc>::from(path.metadata()?.modified()?).timestamp_millis()
        );
        Ok(())
    }

    #[test]
    fn recursive_scan_resumes_after_restart_and_ignores_other_extensions() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().join("sessions");
        let nested = root.join("2026/12/12");
        fs::create_dir_all(&nested)?;
        let path = nested.join("session.jsonl");
        fs::write(&path, user("first") + &user("second"))?;
        fs::write(nested.join("ignored.json"), user("ignored"))?;
        setup(temp.path())?.scan(&root, &root, "claude");
        let mut tailer = setup(temp.path())?;
        tailer.scan(&root, &root, "claude");
        append(&path, user("third").as_bytes())?;
        tailer.scan(&root, &root, "claude");
        let hits = tailer
            .db
            .search_transcripts("first OR second OR third OR ignored", 10)?;
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().any(|h| h.snippet.contains("third")));
        Ok(())
    }

    #[test]
    fn partial_utf8_and_crlf_stay_on_disk_until_complete() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        let data = user("café").replace('\n', "\r\n");
        let split = data.find('é').unwrap() + 1;
        fs::write(&path, &data.as_bytes()[..split])?;
        tailer.tail_file(&path, "claude")?;
        let saved = offset(&tailer, &path)?;
        assert_eq!((saved.byte_offset, saved.file_size), (0, split as i64));
        append(&path, &data.as_bytes()[split..data.len() - 1])?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(offset(&tailer, &path)?.byte_offset, 0);
        append(&path, b"\npart")?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(
            tailer.db.search_transcripts("café", 10)?[0].snippet,
            "[café]"
        );
        assert_eq!(offset(&tailer, &path)?.byte_offset, data.len() as i64);
        append(&path, b"ial\n")?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(offset(&tailer, &path)?.byte_offset, data.len() as i64 + 8);
        Ok(())
    }

    #[test]
    fn truncation_resets_the_offset_even_when_the_file_is_empty() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        for content in [user("original long line"), user("new"), String::new()] {
            fs::write(&path, &content)?;
            tailer.tail_file(&path, "claude")?;
            assert_eq!(offset(&tailer, &path)?.byte_offset, content.len() as i64);
        }
        assert_eq!(tailer.db.search_transcripts("new", 2)?.len(), 1);
        Ok(())
    }

    #[test]
    fn shutdown_and_failed_insert_never_checkpoint_unindexed_lines() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        fs::write(&path, user("first"))?;
        tailer.tail_file(&path, "claude")?;
        let saved = offset(&tailer, &path)?;
        append(&path, user("second").as_bytes())?;
        tailer.stop.store(true, Ordering::Release);
        tailer.tail_file(&path, "claude")?;
        assert_eq!(offset(&tailer, &path)?.byte_offset, saved.byte_offset);
        let conn = Connection::open(temp.path().join("strayd.db"))?;
        conn.execute_batch("CREATE TRIGGER fail BEFORE UPDATE ON file_offsets BEGIN SELECT RAISE(ABORT,'test'); END;")?;
        let mut resumed = setup(temp.path())?;
        assert!(resumed.tail_file(&path, "claude").is_err());
        assert!(resumed.db.search_transcripts("second", 2)?.is_empty());
        assert_eq!(offset(&resumed, &path)?.byte_offset, saved.byte_offset);
        conn.execute_batch("DROP TRIGGER fail;")?;
        resumed.tail_file(&path, "claude")?;
        assert_eq!(resumed.db.search_transcripts("second", 2)?.len(), 1);
        Ok(())
    }

    #[test]
    fn live_watches_cover_both_roots_and_stop_on_shutdown() -> Result<()> {
        let temp = tempdir()?;
        let config = Config {
            claude_projects_dir: temp.path().join("projects"),
            codex_sessions_dir: temp.path().join("sessions"),
            db_path: temp.path().join("strayd.db"),
            ..Config::fixture(temp.path())
        };
        let project = config.claude_projects_dir.join("nested");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&config.codex_sessions_dir)?;
        let claude = project.join("log.jsonl");
        let codex = config.codex_sessions_dir.join("new.jsonl");
        fs::write(&claude, user("ready"))?;
        let tailer = setup(temp.path())?;
        let db = Database::open(&config.db_path)?;
        let stop = tailer.stop.clone();
        let worker = std::thread::spawn(move || tailer.run(&config));
        let wait = |text| -> Result<()> {
            for _ in 0..200 {
                if !db.search_transcripts(text, 1)?.is_empty() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            anyhow::bail!("watch timeout");
        };
        let result = (|| -> Result<()> {
            wait("ready")?;
            append(&claude, user("appended").as_bytes())?;
            wait("appended")?;
            fs::write(
                &codex,
                r#"{"type":"session_meta","payload":{"id":"s"}}
{"type":"event_msg","payload":{"type":"user_message","message":"created"}}
"#,
            )?;
            wait("created")
        })();
        stop.store(true, Ordering::Release);
        worker.join().unwrap()?;
        result
    }

    #[test]
    fn claude_split_message_is_billed_once_even_across_history_copies() -> Result<()> {
        let temp = tempdir()?;
        let mut tailer = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        let mut data = String::new();
        for block in [
            json!({"type":"thinking","thinking":"hidden"}),
            json!({"type":"tool_use","name":"example_tool"}),
            json!({"type":"text","text":"sunflower"}),
        ] {
            let row = json!({
                "sessionId":"s","type":"assistant","gitBranch":"demo","cwd":"demo",
                "timestamp":"2026-01-01T00:00:00Z","message":{
                    "id":"shared","model":"claude-sonnet-4-6","content":[block],
                    "usage":{"input_tokens":100,"output_tokens":5,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}
                }
            });
            data.push_str(&format!("{row}\n"));
        }
        fs::write(&path, &data)?;
        tailer.tail_file(&path, "claude")?;
        let rows = tailer.db.list_sessions_summary()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total_tokens, 135);
        assert!((rows[0].est_cost_usd - 0.0004185).abs() < 1e-12);
        assert_eq!(tailer.db.search_transcripts("sunflower", 10)?.len(), 1);
        assert_eq!(tailer.db.search_transcripts("example", 10)?[0].role, "tool");
        assert!(tailer.db.search_transcripts("hidden", 10)?.is_empty());
        let copy = temp.path().join("copy.jsonl");
        fs::write(&copy, data.replace("\"s\"", "\"resumed\""))?;
        tailer.tail_file(&copy, "claude")?;
        let conn = Connection::open(temp.path().join("strayd.db"))?;
        assert_eq!(
            conn.query_row("SELECT count(*) FROM message_usage", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT last_tool_name FROM sessions WHERE session_id='s'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "example_tool"
        );
        Ok(())
    }

    #[test]
    fn codex_rollout_deduplicates_both_streams_and_resumes_context() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("session.jsonl");
        let data = r#"{"type":"session_meta","payload":{"id":"c","cwd":"demo","git":{"branch":"test-branch"},"timestamp":"2026-01-01T00:00:00Z"}}
{"type":"turn_context","payload":{"model":"gpt-5.3-codex","turn_id":"t"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"violet"}]}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":40,"cache_write_input_tokens":10,"output_tokens":10,"reasoning_output_tokens":6}}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":110},"last_token_usage":{"input_tokens":100,"output_tokens":10}}}}
{"type":"token_usage_record","payload":{"model":"gpt-5.3-codex","thread_token_usage":{"total_tokens":110},"usage":{"input_tokens":100,"output_tokens":10}}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"amethyst"}]}}
"#;
        fs::write(&path, data)?;
        setup(temp.path())?.tail_file(&path, "codex")?;
        let mut tailer = setup(temp.path())?;
        let rows = tailer.db.list_sessions_summary()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total_tokens, 110);
        assert_eq!(rows[0].input_tokens, 50);
        assert_eq!(rows[0].cache_read_tokens, 40);
        assert_eq!(rows[0].cache_creation_tokens, 10);
        assert_eq!(rows[0].output_tokens, 10);
        assert_eq!(rows[0].model, "gpt-5.3-codex");
        assert_eq!(rows[0].location, "demo");
        assert!((rows[0].est_cost_usd - 0.000252).abs() < 1e-12);
        let hits = tailer.db.search_transcripts("violet OR amethyst", 10)?;
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == "c"));
        append(&path,br#"{"type":"token_usage_record","payload":{"thread_token_usage":{"total_tokens":130},"usage":{"input_tokens":15,"output_tokens":5}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":130},"last_token_usage":{"input_tokens":15,"output_tokens":5}}}}
"#)?;
        tailer.tail_file(&path, "codex")?;
        assert_eq!(tailer.db.list_sessions_summary()?[0].total_tokens, 130);
        let conn = Connection::open(temp.path().join("strayd.db"))?;
        assert_eq!(
            conn.query_row("SELECT git_branch FROM sessions", [], |r| r
                .get::<_, String>(0))?,
            "test-branch"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM message_usage", [], |r| r
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn malformed_and_unrecognized_rows_do_not_stop_ingestion() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("broken.jsonl");
        let mut tailer = setup(temp.path())?;
        fs::write(
            &path,
            r#"{"type":"session_meta","payload":{"id":"s"}}
{bad
null
{"type":"future","payload":42}
{"type":"event_msg","payload":{"type":"future"}}
{"type":"event_msg","payload":{"type":"token_count","info":null}}
{"type":"event_msg","payload":{"type":"agent_message","message":"survived","future":123}}
"#,
        )?;
        tailer.tail_file(&path, "codex")?;
        let path = temp.path().join("other.jsonl");
        fs::write(
            &path,
            format!("bad\nnull\n{{\"type\":\"future\"}}\n{}", user("survived")),
        )?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(tailer.db.search_transcripts("survived", 10)?.len(), 2);
        assert_eq!(tailer.db.list_sessions_summary()?.len(), 2);
        Ok(())
    }
}
