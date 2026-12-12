use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use tokio::sync::mpsc::Sender;
use walkdir::WalkDir;

use crate::config::Config;
use crate::db::{Database, FileOffset};

pub struct RawLogLine {
    pub path: PathBuf,
    pub harness: String,
    pub line: String,
}

pub struct Tailer {
    db: Database,
    lines: Sender<RawLogLine>,
}

impl Tailer {
    pub fn new(db: Database, lines: Sender<RawLogLine>) -> Self {
        Self { db, lines }
    }

    /// Run on a blocking worker. Closing the line receiver stops scans and live reads.
    pub fn run(self, config: &Config) -> Result<()> {
        let (events, pending) = mpsc::sync_channel(256);
        let rescan = Arc::new(AtomicBool::new(false));
        let overflow = Arc::clone(&rescan);
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                match result {
                    Ok(event) if event.need_rescan() => overflow.store(true, Ordering::Release),
                    Ok(event)
                        if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) =>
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

        let mut roots = Vec::new();
        for (dir, harness) in [
            (&config.claude_projects_dir, "claude"),
            (&config.codex_sessions_dir, "codex"),
        ] {
            if !dir.is_dir() {
                tracing::warn!(path = %dir.display(), "Log directory unavailable, skipping");
                continue;
            }
            let root = std::path::absolute(dir)?;
            if let Err(error) = watcher.watch(&root, RecursiveMode::Recursive) {
                tracing::warn!(path = %root.display(), %error, "Could not watch log directory");
            }
            roots.push((root, harness));
        }

        // Register both watches before scanning so writes during startup are queued.
        self.scan_roots(&roots);
        while !self.lines.is_closed() {
            if rescan.swap(false, Ordering::AcqRel) {
                self.scan_roots(&roots);
            }
            match pending.recv_timeout(Duration::from_millis(250)) {
                Ok(event) => self.handle_event(&roots, event),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    fn scan_roots(&self, roots: &[(PathBuf, &str)]) {
        for (root, harness) in roots {
            self.scan(root, harness);
        }
    }

    fn scan(&self, root: &Path, harness: &str) {
        for entry in WalkDir::new(root) {
            if self.lines.is_closed() {
                break;
            }
            match entry {
                Ok(entry) if entry.file_type().is_file() => self.process(entry.path(), harness),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "Could not scan log entry"),
            }
        }
    }

    fn handle_event(&self, roots: &[(PathBuf, &str)], event: Event) {
        for path in event.paths {
            let Some((_, harness)) = roots.iter().find(|(root, _)| path.starts_with(root)) else {
                continue;
            };
            let Ok(metadata) = path.symlink_metadata() else {
                // A rename can include the old path after it has disappeared.
                continue;
            };
            if metadata.is_file() {
                self.process(&path, harness);
            } else if metadata.is_dir()
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
                )
            {
                // A new subtree may already contain logs before its watch is active.
                self.scan(&path, harness);
            }
        }
    }

    fn process(&self, path: &Path, harness: &str) {
        if path.extension().is_some_and(|ext| ext == "jsonl")
            && let Err(error) = self.tail_file(path, harness)
        {
            tracing::warn!(path = %path.display(), %error, "Could not tail log file");
        }
    }

    fn tail_file(&self, path: &Path, harness: &str) -> Result<()> {
        let key = path.to_str().context("log path is not valid UTF-8")?;
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let size = i64::try_from(metadata.len())?;
        let saved = self.db.get_file_offset(key)?;
        let start = saved.as_ref().map_or(0, |row| row.byte_offset);
        let mut offset = FileOffset {
            harness: harness.to_owned(),
            byte_offset: if (0..=size).contains(&start) {
                start
            } else {
                0
            },
            file_size: size,
            modified_ms: DateTime::<Utc>::from(metadata.modified()?).timestamp_millis(),
        };
        if offset.byte_offset == size && saved.as_ref() == Some(&offset) {
            return Ok(());
        }

        // Cap the read at this snapshot. Later writes are handled by queued events.
        let start = u64::try_from(offset.byte_offset)?;
        file.seek(SeekFrom::Start(start))?;
        let mut reader = BufReader::new(file.take(metadata.len() - start));
        let mut bytes = Vec::new();
        let mut checkpoint = offset.byte_offset;
        while !self.lines.is_closed() {
            bytes.clear();
            let count = match reader.read_until(b'\n', &mut bytes) {
                Ok(count) => count,
                Err(error) => {
                    self.db.upsert_file_offset(key, &offset)?;
                    return Err(error.into());
                }
            };
            if bytes.last() != Some(&b'\n') {
                // Leave any incomplete bytes on disk, including split UTF-8 characters.
                break;
            }
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            let line = String::from_utf8_lossy(&bytes);
            if !line.trim().is_empty()
                && self
                    .lines
                    .blocking_send(RawLogLine {
                        path: path.to_owned(),
                        harness: harness.to_owned(),
                        line: line.into_owned(),
                    })
                    .is_err()
            {
                break;
            }
            offset.byte_offset += i64::try_from(count)?;
            if offset.byte_offset - checkpoint >= 256 * 1024 {
                self.db.upsert_file_offset(key, &offset)?;
                checkpoint = offset.byte_offset;
            }
        }
        self.db.upsert_file_offset(key, &offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use tempfile::tempdir;
    use tokio::sync::mpsc::{Receiver, channel, error::TryRecvError};

    fn setup(root: &Path) -> Result<(Tailer, Receiver<RawLogLine>)> {
        let (tx, rx) = channel(8);
        let db = Database::open(&root.join("strayd.db"))?;
        Ok((Tailer::new(db, tx), rx))
    }

    fn append(path: &Path, bytes: &[u8]) -> Result<()> {
        OpenOptions::new()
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

    #[test]
    fn append_two_lines_and_repeat_modify_without_duplicates() -> Result<()> {
        let temp = tempdir()?;
        let (tailer, mut rx) = setup(temp.path())?;
        let path = temp.path().join("log.jsonl");
        File::create(&path)?;
        tailer.tail_file(&path, "claude")?;
        let data = "one\r\n\n \t\r\n  twø  \n";
        append(&path, data.as_bytes())?;
        let roots = [(temp.path().to_owned(), "claude")];
        for _ in 0..3 {
            let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone());
            tailer.handle_event(&roots, event);
        }
        for expected in ["one", "  twø  "] {
            let line = rx.try_recv()?;
            assert_eq!(line.path, path);
            assert_eq!(line.harness, "claude");
            assert_eq!(line.line, expected);
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        let saved = offset(&tailer, &path)?;
        assert_eq!(saved.harness, "claude");
        assert_eq!(saved.byte_offset, data.len() as i64);
        assert_eq!(saved.file_size, data.len() as i64);
        let modified = DateTime::<Utc>::from(path.metadata()?.modified()?).timestamp_millis();
        assert_eq!(saved.modified_ms, modified);
        Ok(())
    }

    #[test]
    fn recursive_scan_resumes_after_restart_and_ignores_other_extensions() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().join("sessions");
        let nested = root.join("2026/12/12");
        fs::create_dir_all(&nested)?;
        let path = nested.join("session.jsonl");
        fs::write(&path, "first\nsecond\n")?;
        fs::write(nested.join("ignored.json"), "ignore me\n")?;
        {
            let (tailer, mut rx) = setup(temp.path())?;
            tailer.scan(&root, "codex");
            assert_eq!(rx.try_recv()?.line, "first");
            assert_eq!(rx.try_recv()?.line, "second");
            assert!(rx.is_empty());
        }
        let (tailer, mut rx) = setup(temp.path())?;
        tailer.scan(&root, "codex");
        assert!(rx.is_empty());
        append(&path, b"third\n")?;
        tailer.scan(&root, "codex");
        let line = rx.try_recv()?;
        assert_eq!(line.harness, "codex");
        assert_eq!(line.line, "third");
        assert!(rx.is_empty());
        Ok(())
    }

    #[test]
    fn partial_utf8_and_crlf_stay_on_disk_until_complete() -> Result<()> {
        let temp = tempdir()?;
        let (tailer, mut rx) = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        fs::write(&path, b"caf\xc3")?;
        tailer.tail_file(&path, "codex")?;
        assert!(rx.is_empty());
        let saved = offset(&tailer, &path)?;
        assert_eq!((saved.byte_offset, saved.file_size), (0, 4));

        append(&path, b"\xa9\r")?;
        tailer.tail_file(&path, "codex")?;
        assert!(rx.is_empty());
        append(&path, b"\npart")?;
        tailer.tail_file(&path, "codex")?;
        assert_eq!(rx.try_recv()?.line, "café");
        assert!(rx.is_empty());
        let saved = offset(&tailer, &path)?;
        assert_eq!((saved.byte_offset, saved.file_size), (7, 11));

        append(&path, b"ial\n")?;
        tailer.tail_file(&path, "codex")?;
        assert_eq!(rx.try_recv()?.line, "partial");
        assert!(rx.is_empty());
        Ok(())
    }

    #[test]
    fn truncation_resets_the_offset_even_when_the_file_is_empty() -> Result<()> {
        let temp = tempdir()?;
        let (tailer, mut rx) = setup(temp.path())?;
        let path = temp.path().join("session.jsonl");
        fs::write(&path, "original long line\n")?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(rx.try_recv()?.line, "original long line");
        fs::write(&path, "new\n")?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(rx.try_recv()?.line, "new");
        assert_eq!(offset(&tailer, &path)?.byte_offset, 4);
        fs::write(&path, "")?;
        tailer.tail_file(&path, "claude")?;
        assert_eq!(offset(&tailer, &path)?.byte_offset, 0);
        assert!(rx.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_does_not_advance_past_undelivered_lines() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("log.jsonl");
        fs::write(&path, "first\nsecond\n")?;
        let db = Database::open(&temp.path().join("strayd.db"))?;
        let (tx, mut rx) = channel(1);
        let log = path.clone();
        let worker =
            tokio::task::spawn_blocking(move || Tailer::new(db, tx).tail_file(&log, "claude"));
        // Wait for the first line to occupy the only slot without freeing that slot.
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.is_empty() && !rx.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        rx.close();
        worker.await??;
        assert_eq!(rx.try_recv()?.line, "first");
        assert!(rx.is_empty());
        let (tailer, mut resumed) = setup(temp.path())?;
        assert_eq!(offset(&tailer, &path)?.byte_offset, 6);
        tokio::task::spawn_blocking(move || tailer.tail_file(&path, "claude")).await??;
        assert_eq!(resumed.try_recv()?.line, "second");
        assert!(resumed.is_empty());
        Ok(())
    }

    async fn receive(rx: &mut Receiver<RawLogLine>) -> Result<RawLogLine> {
        tokio::time::timeout(Duration::from_secs(8), rx.recv())
            .await?
            .context("worker stopped")
    }

    #[tokio::test]
    async fn live_watches_cover_both_roots_and_stop_when_receiver_closes() -> Result<()> {
        let temp = tempdir()?;
        let config = Config {
            claude_projects_dir: temp.path().join("projects"),
            codex_sessions_dir: temp.path().join("sessions"),
            db_path: temp.path().join("strayd.db"),
        };
        let project = config.claude_projects_dir.join("nested");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&config.codex_sessions_dir)?;
        let claude = project.join("log.jsonl");
        let codex = config.codex_sessions_dir.join("new.jsonl");
        fs::write(&claude, "ready\n")?;
        let (tailer, mut rx) = setup(temp.path())?;
        let worker = tokio::task::spawn_blocking(move || tailer.run(&config));
        assert_eq!(receive(&mut rx).await?.line, "ready");
        append(&claude, b"appended\n")?;
        let line = receive(&mut rx).await?;
        assert_eq!(
            (line.harness.as_str(), line.line.as_str()),
            ("claude", "appended")
        );
        fs::write(&codex, "created\n")?;
        let line = receive(&mut rx).await?;
        assert_eq!(
            (line.harness.as_str(), line.line.as_str()),
            ("codex", "created")
        );
        rx.close();
        worker.await??;
        assert!(rx.is_empty());
        Ok(())
    }
}
