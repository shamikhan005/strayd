use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Tailer,
    parser::{ParsedEvent, Tokens, count, failed, string, timestamp, tool_id, usage_tokens},
    state::Signal,
};

const LOGS: &str = ".system_generated/logs";
const TRANSCRIPTS: [&str; 2] = ["transcript_full.jsonl", "transcript.jsonl"];

type Roots<'a> = &'a [(PathBuf, &'a str)];

pub(super) fn scan(tailer: &mut Tailer, roots: Roots<'_>, root: &Path) {
    // Only conversation directories matter. Don't walk artifacts or other brain data.
    let entries = match root.read_dir() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, "Could not read Antigravity brain");
            return;
        }
    };
    for entry in entries {
        if tailer.stop.load(Ordering::Acquire) {
            break;
        }
        match entry {
            Ok(dir) if dir.file_type().is_ok_and(|t| t.is_dir()) => {
                follow(tailer, roots, &dir.path());
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "Skipping Antigravity directory"),
        }
    }
}

pub(super) fn changed(tailer: &mut Tailer, roots: Roots<'_>, root: &Path, path: &Path) {
    let Ok(relative) = path.strip_prefix(root) else {
        return;
    };
    let mut parts = relative.components();
    let Some(std::path::Component::Normal(id)) = parts.next() else {
        return;
    };
    let rest = parts.as_path();
    // A complete conversation or logs directory may have been moved into place.
    if Path::new(LOGS).starts_with(rest)
        || (rest.parent() == Some(Path::new(LOGS))
            && TRANSCRIPTS.iter().any(|name| rest.ends_with(name)))
    {
        follow(tailer, roots, &root.join(id));
    }
}

fn follow(tailer: &mut Tailer, roots: Roots<'_>, dir: &Path) {
    let Some(id) = dir.file_name() else { return };
    // Always check all full transcripts before considering any fallback. Root order
    // breaks ties when the desktop and CLI share a conversation.
    for name in TRANSCRIPTS {
        for (root, harness) in roots {
            if *harness != "antigravity" {
                continue;
            }
            let path = root.join(id).join(LOGS).join(name);
            match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => {
                    if let Err(error) = tailer.tail_file(&path, "antigravity") {
                        tracing::warn!(%error, path = %path.display(), "Could not tail Antigravity transcript");
                    }
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {
                    tracing::debug!(path = %path.display(), "Unavailable Antigravity transcript");
                    return;
                }
            }
        }
    }
}

fn conversation(path: &Path) -> Option<&Path> {
    path.parent()?.parent()?.parent()
}

pub(super) fn session_id(path: &Path) -> Result<String> {
    let id = conversation(path)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .context("invalid Antigravity conversation path")?;
    Ok(format!("antigravity:{id}"))
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    initialized: bool,
    model: Option<String>,
}

fn workspace(row: &Value) -> Option<String> {
    let paths = &row["workspacePaths"];
    string(&row["cwd"])
        .or_else(|| string(&row["workspacePath"]))
        .or_else(|| string(&row["workspace_path"]))
        .or_else(|| string(&row["workspaceUri"]))
        .or_else(|| string(paths))
        .or_else(|| {
            paths
                .as_array()?
                .iter()
                .find_map(|p| string(p).or_else(|| string(&p["path"])))
        })
}

fn metadata(path: &Path) -> Option<Value> {
    let file = File::open(path).ok()?;
    // Metadata is optional. Keep the amount read bounded even on malformed files.
    serde_json::from_reader(BufReader::new(file.take(1024 * 1024)))
        .map_err(|error| {
            tracing::debug!(%error, "Skipping invalid Antigravity metadata");
        })
        .ok()
}

fn lookup(data: &Value, id: &str) -> Option<String> {
    // Never guess a workspace from an unrelated recent conversation.
    if let Some(item) = data.get(id) {
        return workspace(item)
            .or_else(|| string(&item["path"]))
            .or_else(|| string(item));
    }
    if ["conversationId", "conversation_id", "cascadeId", "id"]
        .iter()
        .any(|key| data[key] == id)
    {
        return workspace(data).or_else(|| string(&data["path"]));
    }
    if let Some(items) = data.as_array() {
        return items.iter().find_map(|v| lookup(v, id));
    }
    [
        "conversations",
        "lastConversations",
        "recentConversations",
        "projects",
    ]
    .iter()
    .find_map(|key| lookup(data.get(key)?, id))
}

fn project(dir: &Path, id: &str) -> Option<String> {
    let home = dir.parent()?.parent()?;
    if let Some(data) = metadata(&home.join("cache/last_conversations.json"))
        && let Some(cwd) = lookup(&data, id)
    {
        return Some(cwd);
    }
    let gemini = home
        .parent()
        .filter(|p| p.ends_with(".gemini"))
        .map(Path::to_owned)
        .or_else(|| dirs::home_dir().map(|home| home.join(".gemini")))?;
    for file in fs::read_dir(gemini.join("config/projects")).ok()?.flatten() {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(data) = metadata(&path) else {
            continue;
        };
        if let Some(cwd) = lookup(&data, id) {
            return Some(cwd);
        }
        if (path.file_stem().is_some_and(|stem| stem == id)
            || data["conversationIds"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|v| v == id)))
            && let Some(cwd) = workspace(&data).or_else(|| string(&data["path"]))
        {
            return Some(cwd);
        }
    }
    None
}

fn tokens(row: &Value, model: Option<&str>) -> Tokens {
    let usage = [
        "usage",
        "tokens",
        "usageMetadata",
        "usage_metadata",
        "token_usage",
        "tokenUsage",
    ]
    .iter()
    .find_map(|key| row.get(key).filter(|u| u.is_object()))
    .unwrap_or(row);
    let mut tokens = usage_tokens(usage, model);
    tokens.output += count(&usage["thoughtsTokenCount"])
        .max(count(&usage["thoughts_token_count"]))
        .max(count(&usage["thoughts"]));
    if tokens == Tokens::default() {
        // Match the Codex convention for totals with no input/output breakdown.
        tokens.input = [
            "total_tokens",
            "totalTokens",
            "totalTokenCount",
            "total_token_count",
            "total",
            "token_count",
            "tokens",
        ]
        .iter()
        .map(|key| count(&usage[key]))
        .max()
        .unwrap_or_default();
    }
    tokens
}

pub fn parse(row: &Value, state: &mut State, path: &Path) -> Option<ParsedEvent> {
    let source = row["source"].as_str().unwrap_or_default();
    let kind = row["type"].as_str().unwrap_or_default();
    let user = source == "USER_EXPLICIT" || kind == "USER_INPUT";
    let planner = source == "MODEL" || kind == "PLANNER_RESPONSE";
    let call_id = tool_id(row);
    let result = matches!(
        kind,
        "TOOL_RESULT" | "TOOL_ERROR" | "TOOL_RESPONSE" | "TOOL_OUTPUT"
    ) || call_id.is_some();
    if !user && !planner && !result && source != "SYSTEM" {
        return None;
    }

    let dir = conversation(path)?;
    let id = dir.file_name()?.to_str()?;
    let cwd = workspace(row).or_else(|| {
        if state.initialized {
            return None;
        }
        project(dir, id).or_else(|| {
            Some(format!(
                "antigravity:{}",
                id.chars().take(8).collect::<String>()
            ))
        })
    });
    state.initialized = true;
    if let Some(model) = string(&row["model"]).or_else(|| string(&row["modelName"])) {
        state.model = Some(model);
    }
    let mut event = ParsedEvent {
        session_id: session_id(path).ok()?,
        harness: "antigravity",
        cwd,
        model: state.model.clone(),
        timestamp: timestamp(&row["created_at"]),
        ..Default::default()
    };
    let status = row["status"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let failed = failed(row) || kind == "TOOL_ERROR";
    let calls = row["tool_calls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if user {
        event.turn(false);
        event.text("user", &row["content"]);
    } else if result || (failed && source == "SYSTEM") {
        event.tool_result(call_id, failed, row.get("error").unwrap_or(&row["content"]));
    } else if planner {
        // Only the response is searchable. Thinking and arguments remain private.
        event.signals.push(Signal::PlannerResponse);
        event.text("assistant", &row["content"]);
        for call in calls {
            event.call_record(call);
        }
        if failed && !event.had_tool_error {
            event.tool_result(None, true, &row["error"]);
        } else if calls.is_empty()
            && matches!(status.as_str(), "DONE" | "COMPLETED" | "FINISHED" | "IDLE")
        {
            event.turn(true);
        }
    }
    if status.starts_with("WAITING")
        || matches!(status.as_str(), "PENDING_APPROVAL" | "AWAITING_USER_INPUT")
    {
        event.signals.push(Signal::Waiting);
    }
    if let Some(step) = row["step_index"]
        .as_u64()
        .or_else(|| row["step_index"].as_str()?.parse().ok())
    {
        event.identify(
            format!("{}:{step}", event.session_id),
            tokens(row, state.model.as_deref()),
        );
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db::Database};
    use chrono::Utc;
    use notify::{Event, EventKind, event::ModifyKind};
    use serde_json::json;
    use std::io::Write;

    fn logs(root: &Path, id: &str) -> Result<PathBuf> {
        let dir = root.join(id).join(LOGS);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn open(cfg: &Config) -> Result<Tailer> {
        Ok(Tailer::new(
            Database::open(&cfg.db_path)?,
            Default::default(),
        ))
    }

    fn notify(t: &mut Tailer, roots: Roots<'_>, path: &Path) {
        t.handle_event(
            roots,
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.to_owned()),
        );
    }

    #[test]
    fn full_transcript_resumes_and_indexes_only_public_text_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = Config::fixture(temp.path());
        let id = "abcdef12-3456";
        let session = "antigravity:abcdef12-3456";
        let dir = logs(&cfg.antigravity_roots[0], id)?;
        let full = dir.join("transcript_full.jsonl");
        let now = Utc::now();
        let user = json!({"source":"USER_EXPLICIT","type":"USER_INPUT","step_index":0,
            "content":"orchid","created_at":now, "extra":{}});
        let answer = json!({"source":"MODEL","type":"PLANNER_RESPONSE","step_index":1,
            "created_at":now,"modelName":"gemini-3-pro","content":"magnolia","thinking":"hidden",
            "tool_calls":[{"id":"t","function":{"name":"inspect","arguments":"private"}}],
            "usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":40,
                "candidatesTokenCount":5,"thoughtsTokenCount":2}});
        let system = json!({"source":"SYSTEM","type":"NOTICE","step_index":2,
            "created_at":now,"content":"internal"});
        fs::write(
            &full,
            format!(
                "{user}\n{{bad\nnull\n{{\"source\":\"future\",\"type\":\"unknown\"}}\n{answer}\n{answer}\n{system}\n"
            ),
        )?;
        let ignored = "{\"source\":\"USER_EXPLICIT\",\"content\":\"forbidden\"}\n";
        let fallback = dir.join("transcript.jsonl");
        fs::write(&fallback, ignored)?;
        fs::write(dir.join("other.jsonl"), ignored)?;
        fs::write(
            logs(&cfg.antigravity_roots[1], id)?.join("transcript.jsonl"),
            ignored,
        )?;
        let blobs = cfg.antigravity_roots[0]
            .parent()
            .unwrap()
            .join("conversations");
        fs::create_dir_all(&blobs)?;
        fs::write(blobs.join("ignored.db"), [0xff, 0x01])?;
        let roots = Tailer::roots(&cfg)?;
        let mut t = open(&cfg)?;
        t.scan_roots(&roots);
        t.evaluate(now.timestamp_millis())?;
        let row = t.db.session_summary(session)?.unwrap();
        assert_eq!(row.harness, "antigravity");
        assert_eq!(row.cwd, "antigravity:abcdef12");
        assert_eq!(row.status, "working");
        assert_eq!(row.model, "gemini-3-pro");
        assert_eq!(row.last_tool_name.as_deref(), Some("inspect"));
        assert_eq!(
            (
                row.input_tokens,
                row.cache_read_tokens,
                row.output_tokens,
                row.total_tokens
            ),
            (60, 40, 7, 107)
        );
        let key: String = rusqlite::Connection::open(&cfg.db_path)?.query_row(
            "SELECT message_id FROM message_usage",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(key, "antigravity:abcdef12-3456:1");
        assert!(t.db.get_file_offset(fallback.to_str().unwrap())?.is_none());
        drop(t);
        let mut t = open(&cfg)?;
        t.scan_roots(&roots);
        notify(&mut t, &roots, &fallback);
        t.evaluate(now.timestamp_millis() + 11_000)?;
        assert_eq!(t.db.session_summary(session)?.unwrap().status, "waiting");
        let done = json!({"step_index":3,"source":"SYSTEM","type":"TOOL_RESULT",
            "tool_call_id":"t","status":"SUCCESS","created_at":now});
        writeln!(fs::OpenOptions::new().append(true).open(&full)?, "{done}")?;
        notify(&mut t, &roots, &full);
        t.evaluate(now.timestamp_millis() + 12_000)?;
        assert_eq!(t.db.session_summary(session)?.unwrap().status, "working");
        assert_eq!(t.db.search_transcripts("orchid", 10)?[0].role, "user");
        assert_eq!(
            t.db.search_transcripts("magnolia", 10)?[0].role,
            "assistant"
        );
        assert_eq!(
            t.db.search_transcripts(
                "orchid OR magnolia OR hidden OR internal OR forbidden OR private",
                10
            )?
            .len(),
            2
        );
        assert_eq!(t.db.list_sessions_summary()?.len(), 1);
        Ok(())
    }

    #[test]
    fn fallback_switches_to_full_across_roots_without_stale_state_or_fts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = Config::fixture(temp.path());
        let id = "shared";
        let session = "antigravity:shared";
        let fallback = logs(&cfg.antigravity_roots[0], id)?.join("transcript.jsonl");
        let full = logs(&cfg.antigravity_roots[2], id)?.join("transcript_full.jsonl");
        let roots = Tailer::roots(&cfg)?;
        let now = Utc::now();
        let old = json!({"source":"MODEL","type":"PLANNER_RESPONSE","content":"stale",
            "step_index":7,"tokens":{"input":100},"status":"WAITING_FOR_USER","created_at":now});
        fs::write(&fallback, format!("{old}\n"))?;
        let mut t = open(&cfg)?;
        t.scan_roots(&roots);
        t.evaluate(now.timestamp_millis())?;
        assert_eq!(t.db.search_transcripts("stale", 10)?.len(), 1);
        assert_eq!(t.db.session_summary(session)?.unwrap().status, "waiting");
        drop(t);

        let mut t = open(&cfg)?;
        let new = json!({"source":"MODEL","type":"PLANNER_RESPONSE","step_index":1,
            "model":"gemini-3-pro","status":"DONE","content":"fresh","created_at":now});
        fs::write(&full, format!("{new}\n"))?;
        notify(&mut t, &roots, &full);
        notify(&mut t, &roots, &fallback);
        t.scan_roots(&roots);
        t.evaluate(now.timestamp_millis())?;
        let row = t.db.session_summary(session)?.unwrap();
        assert_eq!(row.total_tokens, 0);
        assert!(!row.priced);
        assert_eq!(row.status, "idle");
        assert_eq!(t.db.search_transcripts("fresh", 10)?.len(), 1);
        assert!(t.db.search_transcripts("stale", 10)?.is_empty());
        assert!(t.db.get_file_offset(fallback.to_str().unwrap())?.is_none());
        Ok(())
    }

    #[test]
    fn cli_fallback_reads_workspace_and_classifies_repeated_tool_failures() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = Config::fixture(temp.path());
        let root = &cfg.antigravity_roots[1];
        let path = logs(root, "cli")?.join("transcript.jsonl");
        let cache = root.parent().unwrap().join("cache");
        fs::create_dir_all(&cache)?;
        let repo = temp.path().join("example repo");
        fs::create_dir_all(repo.join(".git"))?;
        let cwd = repo.join("src");
        let cache_data = json!({"conversations":[
            {"id":"other","cwd":"wrong"},
            {"conversationId":"cli","workspacePaths":[cwd]}
        ]});
        fs::write(
            cache.join("last_conversations.json"),
            cache_data.to_string(),
        )?;
        let now = Utc::now();
        let mut file = File::create(&path)?;
        for step in 1..=3 {
            let failure = json!({"source":"SYSTEM","type":"TOOL_RESULT","created_at":now,
                "status":"ERROR","step_index":step,"content":"unavailable"});
            writeln!(file, "{failure}\n{failure}")?;
        }
        let mut t = open(&cfg)?;
        let roots = Tailer::roots(&cfg)?;
        t.scan_roots(&roots);
        t.evaluate(now.timestamp_millis())?;
        let row = t.db.session_summary("antigravity:cli")?.unwrap();
        assert_eq!(row.status, "looping");
        assert_eq!(row.consecutive_errors, 3);
        assert_eq!(row.cwd, cwd.to_string_lossy());
        assert_eq!(row.repo_root.as_deref(), repo.to_str());
        t.evaluate(now.timestamp_millis() + 61_000)?;
        assert_eq!(
            t.db.session_summary("antigravity:cli")?.unwrap().status,
            "idle"
        );
        Ok(())
    }

    #[test]
    fn project_metadata_is_scoped_to_the_conversation_and_inline_cwd_wins() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = Config::fixture(temp.path());
        let projects = temp.path().join(".gemini/config/projects");
        fs::create_dir_all(&projects)?;
        fs::write(
            projects.join("test.json"),
            r#"{"conversationIds":["demo"],"workspacePaths":["workspace"]}"#,
        )?;
        let path = logs(&cfg.antigravity_roots[0], "demo")?.join("transcript_full.jsonl");
        let mut row = json!({"source":"USER_EXPLICIT","type":"USER_INPUT","content":"hello"});
        let event = parse(&row, &mut State::default(), &path).unwrap();
        assert_eq!(event.cwd.as_deref(), Some("workspace"));
        row["workspacePaths"] = json!(["inline"]);
        let event = parse(&row, &mut State::default(), &path).unwrap();
        assert_eq!(event.cwd.as_deref(), Some("inline"));
        Ok(())
    }
}
