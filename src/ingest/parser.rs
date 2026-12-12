use std::{collections::HashMap, path::Path};

use chrono::{DateTime, SecondsFormat, Utc};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{RawLogLine, claude, codex, cursor, gemini, state::Signal};

// Keep old Codex checkpoints wire-compatible. Each adapter only decodes its own state.
#[derive(Serialize)]
#[serde(untagged)]
pub enum State {
    Claude {},
    Codex(codex::State),
    Gemini(gemini::State),
    Cursor(cursor::State),
}

impl State {
    pub fn restore(harness: &str, saved: &str) -> anyhow::Result<Self> {
        Ok(match harness {
            "claude" => Self::Claude {},
            "codex" => Self::Codex(serde_json::from_str(saved)?),
            "gemini" => Self::Gemini(serde_json::from_str(saved)?),
            "cursor" => Self::Cursor(serde_json::from_str(saved)?),
            _ => anyhow::bail!("unsupported harness"),
        })
    }
}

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
    // Mutable snapshots can replace an earlier transcript for the same message.
    pub message_key: Option<String>,
    pub reported_cost: Option<f64>,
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
    pub signals: Vec<Signal>,
    pub errors: u32,
    pub had_tool_error: bool,
    pub reset_errors: bool,
    pub usage: Option<Usage>,
    pub entries: Vec<(&'static str, String)>,
}

impl ParsedEvent {
    pub fn identify(&mut self, key: String, tokens: Tokens) {
        if tokens != Tokens::default() {
            self.usage = Some(Usage {
                message_id: key.clone(),
                tokens,
            });
        }
        self.message_key = Some(key);
    }

    pub fn resolve_path(&mut self, repos: &mut RepoCache) {
        if let Some(cwd) = &self.cwd {
            let (path, root) = repos.resolve(cwd);
            self.cwd = Some(path);
            self.repo_root = root;
        }
    }

    pub fn call_record(&mut self, call: &Value) {
        let id = string(&call["id"]).or_else(|| string(&call["callId"]));
        let name = string(&call["name"]).or_else(|| string(&call["function"]["name"]));
        let input = call
            .get("args")
            .or_else(|| call.get("input"))
            .unwrap_or(&call["function"]["arguments"]);
        if let Some(name) = name {
            self.tool_call(id.clone(), name, input);
        }
        let failed = failed(call);
        if failed
            || matches!(
                call["status"].as_str(),
                Some("success" | "completed" | "cancelled")
            )
            || !call["result"].is_null()
        {
            self.tool_result(id, failed, call.get("error").unwrap_or(&call["result"]));
        }
    }
    pub fn turn(&mut self, complete: bool) {
        self.reset_errors = true;
        self.errors = 0;
        self.signals.push(if complete {
            Signal::Complete
        } else {
            Signal::Start
        });
    }

    pub fn tool_call(&mut self, id: Option<String>, name: String, input: &Value) {
        self.signals.push(Signal::call(id, &name, input));
        // Make tools searchable without indexing raw arguments or command output.
        self.entries.push(("tool", name.clone()));
        self.tool = Some(name);
    }

    pub fn tool_result(&mut self, id: Option<String>, failed: bool, output: &Value) {
        self.signals.push(Signal::Result { id, failed });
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

pub fn failed(value: &Value) -> bool {
    matches!(value["status"].as_str(), Some("failed" | "error"))
        || value["is_error"] == true
        || value["isError"] == true
        || (!value["error"].is_null() && value["error"] != false)
        || value["exit_code"].as_i64().is_some_and(|code| code != 0)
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

fn normalize_cwd(cwd: &str) -> String {
    let Some(uri) = cwd.strip_prefix("file://") else {
        return native::path(cwd);
    };
    let path = uri.strip_prefix("localhost").unwrap_or(uri);
    // Do not turn a remote file authority into a local repository lookup.
    if !path.starts_with('/') || path.starts_with("//") {
        return cwd.to_owned();
    }
    let decoded = percent_decode_str(&path[..path.find(['?', '#']).unwrap_or(path.len())])
        .decode_utf8_lossy();
    let path = match decoded.as_bytes() {
        [b'/', b'a'..=b'z' | b'A'..=b'Z', b':', b'/', ..] => native::drive_uri(&decoded),
        _ => &decoded,
    };
    native::path(path)
}

#[cfg(windows)]
mod native {
    pub fn local_absolute(path: &str) -> bool {
        !path.starts_with(r"\\") && std::path::Path::new(path).is_absolute()
    }

    pub fn drive_uri(path: &str) -> &str {
        &path[1..]
    }

    pub fn path(path: &str) -> String {
        let path = path.replace('/', "\\");
        if path.starts_with(r"\\") {
            return path;
        }
        std::path::Path::new(&path)
            .components()
            .collect::<std::path::PathBuf>()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn drive_uri_matches_native_path() {
        use super::normalize_cwd;
        let native = r"E:\passive-try\strayd";
        assert_eq!(
            normalize_cwd("file:///E:/passive-try/strayd"),
            normalize_cwd(native)
        );
        assert_eq!(normalize_cwd("file:///E:/my%20repo"), r"E:\my repo");
        assert_eq!(normalize_cwd(r"E:\my%20repo"), r"E:\my%20repo");
    }
}

#[cfg(unix)]
mod native {
    pub fn local_absolute(path: &str) -> bool {
        std::path::Path::new(path).is_absolute()
    }

    pub fn drive_uri(path: &str) -> &str {
        &path[3..]
    }

    pub fn path(path: &str) -> String {
        path.to_owned()
    }

    #[test]
    fn local_uri_matches_native_path() {
        use super::normalize_cwd;
        assert_eq!(normalize_cwd("file:///home/user/repo"), "/home/user/repo");
        assert_eq!(normalize_cwd("file:///E:/my%20repo"), "/my repo");
        assert_eq!(normalize_cwd("/my%20repo"), "/my%20repo");
    }
}

pub(crate) use native::local_absolute;

impl RepoCache {
    pub fn resolve(&mut self, cwd: &str) -> (String, Option<String>) {
        let cwd = normalize_cwd(cwd);
        let root = self.find(&cwd);
        (cwd, root)
    }

    fn find(&mut self, cwd: &str) -> Option<String> {
        // Avoid network shares and paths relative to the daemon's own worktree.
        if !native::local_absolute(cwd) {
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

pub fn timestamp(value: &Value) -> String {
    let date = value
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| DateTime::from_timestamp_millis(value.as_i64()?));
    date.map(|dt| dt.to_rfc3339_opts(SecondsFormat::Nanos, true))
        .unwrap_or_default()
}

pub fn parse(
    raw: RawLogLine<'_>,
    state: &mut State,
    path: &Path,
    repos: &mut RepoCache,
) -> Vec<ParsedEvent> {
    tracing::debug!(
        harness = raw.harness,
        bytes = raw.line.len(),
        "Received log line"
    );
    let Ok(row) = serde_json::from_str::<Value>(raw.line) else {
        tracing::debug!(harness = raw.harness, "Skipping malformed JSONL");
        return Vec::new();
    };
    let mut events: Vec<_> = match state {
        State::Claude {} => claude::parse(&row).into_iter().collect(),
        State::Codex(s) => codex::parse(&row, s).into_iter().collect(),
        State::Cursor(s) => cursor::parse(&row, s, path).into_iter().collect(),
        State::Gemini(s) => gemini::parse(&row, s, path),
    };
    if events.is_empty() {
        tracing::debug!(
            harness = raw.harness,
            "Skipping unknown or incomplete log event"
        );
    }
    for event in &mut events {
        if event.timestamp.is_empty() {
            let time = if row["type"] == "session_meta" && !row["payload"]["timestamp"].is_null() {
                &row["payload"]["timestamp"]
            } else {
                &row["timestamp"]
            };
            event.timestamp = timestamp(time);
        }
        event.resolve_path(repos);
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsed_file_uri_uses_the_native_worktree_before_persistence() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::create_dir(temp.path().join(".git"))?;
        let cwd = temp.path().join("child #1");
        let path = cwd.to_string_lossy().replace('\\', "/");
        let encoded = percent_encoding::utf8_percent_encode(
            path.trim_start_matches('/'),
            percent_encoding::NON_ALPHANUMERIC,
        );
        let line = serde_json::json!({
            "type": "session_meta",
            "payload": {"id":"test", "cwd":format!("file:///{encoded}")}
        })
        .to_string();
        let event = parse(
            RawLogLine {
                harness: "codex",
                line: &line,
            },
            &mut State::Codex(codex::State::default()),
            Path::new("test.jsonl"),
            &mut RepoCache::default(),
        )
        .pop()
        .unwrap();
        assert_eq!(event.cwd.as_deref(), cwd.to_str());
        assert_eq!(event.repo_root.as_deref(), temp.path().to_str());
        Ok(())
    }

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
