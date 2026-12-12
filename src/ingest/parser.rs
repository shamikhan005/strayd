use std::{collections::HashMap, path::Path};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{RawLogLine, claude, codex};

/// All categories are disjoint, including on providers that report nested totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_creation: i64,
}

pub struct Usage {
    pub message_id: String,
    pub tokens: Tokens,
}

#[derive(Default)]
pub struct ParsedEvent {
    pub session_id: String,
    pub harness: &'static str,
    pub timestamp: String,
    pub parent_session_id: Option<String>,
    pub parent_uuid: Option<String>,
    pub cwd: Option<String>,
    pub repo_root: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub tool: Option<String>,
    pub errors: u32,
    pub had_tool_error: bool,
    pub reset_errors: bool,
    pub usage: Option<Usage>,
    pub entries: Vec<(&'static str, String)>,
}

impl ParsedEvent {
    pub fn tool_result(&mut self, failed: bool, output: &Value) {
        if failed {
            self.had_tool_error = true;
            self.errors += 1;
            self.text("error", output);
        } else {
            self.reset_errors = true;
            self.errors = 0;
        }
    }

    pub fn text(&mut self, role: &'static str, value: &Value) {
        if let Some(text) = string(value) {
            self.entries.push((role, text));
        } else if let Some(blocks) = value.as_array() {
            for block in blocks {
                if let Some(text) = string(&block["text"]) {
                    self.entries.push((role, text));
                }
            }
        }
    }
}

pub fn string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

pub fn count(value: &Value) -> i64 {
    // Reject negative and implausibly large counters from corrupt input.
    value
        .as_i64()
        .filter(|n| (0..=1_000_000_000_000).contains(n))
        .unwrap_or_default()
}

#[derive(Default)]
pub struct RepoCache(HashMap<String, Option<String>>);

impl RepoCache {
    fn find(&mut self, cwd: &str) -> Option<String> {
        // Never resolve logged paths relative to the daemon's own worktree.
        if !Path::new(cwd).is_absolute() {
            return None;
        }
        if let Some(cached) = self.0.get(cwd) {
            return cached.clone();
        }
        if self.0.len() >= 256 {
            self.0.clear();
        }
        let root = Path::new(cwd)
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .map(|dir| dir.to_string_lossy().into_owned());
        self.0.insert(cwd.to_owned(), root.clone());
        root
    }
}

pub fn parse(
    raw: RawLogLine<'_>,
    state: &mut codex::State,
    repos: &mut RepoCache,
) -> Option<ParsedEvent> {
    tracing::debug!(
        harness = raw.harness,
        bytes = raw.line.len(),
        "Received log line"
    );
    let Ok(row) = serde_json::from_str::<Value>(raw.line) else {
        tracing::debug!(harness = raw.harness, "Skipping malformed JSONL");
        return None;
    };
    let parsed = match raw.harness {
        "claude" => claude::parse(&row),
        "codex" => codex::parse(&row, state),
        _ => None,
    };
    let Some(mut event) = parsed else {
        tracing::debug!(
            harness = raw.harness,
            "Skipping unknown or incomplete log event"
        );
        return None;
    };
    let time = if row["type"] == "session_meta" {
        row["payload"]["timestamp"]
            .as_str()
            .or_else(|| row["timestamp"].as_str())
    } else {
        row["timestamp"].as_str()
    };
    event.timestamp = time
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| {
            dt.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Nanos, true)
        })
        .unwrap_or_default();
    event.repo_root = event.cwd.as_deref().and_then(|cwd| repos.find(cwd));
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_nearest_worktree_including_git_files() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let nested = temp.path().join("child");
        std::fs::create_dir(&nested)?;
        std::fs::create_dir(temp.path().join(".git"))?;
        let mut repos = RepoCache::default();
        let cwd = nested.to_string_lossy();
        assert_eq!(repos.find(&cwd).as_deref(), temp.path().to_str());
        std::fs::write(nested.join(".git"), "gitdir: example")?;
        assert_eq!(repos.find(&cwd).as_deref(), temp.path().to_str());
        assert_eq!(RepoCache::default().find(&cwd).as_deref(), nested.to_str());
        Ok(())
    }
}
