use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::parser::{ParsedEvent, Tokens, failed, string, timestamp, tool_id, usage_tokens};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    session_id: String,
    model: Option<String>,
}

// Grok uses the same filename for every session, even when rows omit sessionId.
fn grok_session(path: &Path) -> Option<(&str, &str)> {
    let session = path.parent()?;
    let slug = session.parent()?;
    if path.file_name()? != "updates.jsonl" || slug.parent()?.file_name()? != "sessions" {
        return None;
    }
    Some((session.file_name()?.to_str()?, slug.file_name()?.to_str()?))
}

fn project(path: &Path) -> Option<String> {
    if let Some((_, slug)) = grok_session(path) {
        return percent_decode_str(slug)
            .decode_utf8()
            .ok()
            .map(|s| s.into_owned());
    }
    let dir = path
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "agent-transcripts"))?
        .parent()?;
    Some(dir.file_name()?.to_string_lossy().into_owned())
}

pub fn parse(row: &Value, state: &mut State, path: &Path) -> Option<ParsedEvent> {
    let msg = row.get("message").filter(|v| v.is_object()).unwrap_or(row);
    let role = match row["role"]
        .as_str()
        .or_else(|| msg["role"].as_str())
        .or_else(|| row["type"].as_str())?
    {
        "user" => "user",
        "assistant" => "assistant",
        "tool" | "tool_result" => "tool",
        _ => return None,
    };
    let session = string(&row["sessionId"])
        .or_else(|| string(&row["session_id"]))
        .or_else(|| string(&msg["sessionId"]))
        .or_else(|| string(&msg["session_id"]));
    let initial =
        state.session_id.is_empty() || session.as_ref().is_some_and(|s| s != &state.session_id);
    if initial {
        state.session_id = session
            .or_else(|| grok_session(path).map(|(id, _)| id.to_owned()))
            .or_else(|| Some(path.file_stem()?.to_str()?.to_owned()))?;
        state.model = None;
    }
    if let Some(model) = string(&msg["model"]).or_else(|| string(&row["model"])) {
        state.model = Some(model);
    }
    let mut event = ParsedEvent {
        harness: "cursor",
        session_id: state.session_id.clone(),
        model: state.model.clone(),
        timestamp: timestamp(msg.get("timestamp").unwrap_or(&row["timestamp"])),
        cwd: string(&row["cwd"])
            .or_else(|| string(&msg["cwd"]))
            .or_else(|| if initial { project(path) } else { None }),
        ..Default::default()
    };
    let content = msg
        .get("content")
        .or_else(|| msg.get("text"))
        .unwrap_or(&row["message"]);
    if role == "tool" {
        event.tool_result(
            tool_id(msg)
                .or_else(|| tool_id(row))
                .or_else(|| string(&msg["id"])),
            failed(msg) || failed(row),
            content,
        );
    } else {
        if role == "user"
            && !content
                .as_array()
                .is_some_and(|a| a.iter().any(|b| b["type"] == "tool_result"))
        {
            event.turn(false);
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                match block["type"].as_str() {
                    Some("tool_use" | "tool_call" | "function_call") => event.call_record(block),
                    Some("tool_result") => {
                        event.tool_result(tool_id(block), failed(block), &block["content"])
                    }
                    Some("text" | "input_text" | "output_text") | None => {
                        event.text(role, &block["text"])
                    }
                    _ => tracing::debug!("Skipping unknown Cursor content block"),
                }
            }
        } else {
            event.text(role, content);
        }
        let calls = msg
            .get("tool_calls")
            .or_else(|| msg.get("toolCalls"))
            .or_else(|| row.get("tool_calls"))
            .unwrap_or(&row["toolCalls"]);
        for call in calls.as_array().into_iter().flatten() {
            event.call_record(call);
        }
    }
    if msg["finish_reason"] == "stop" || msg["stop_reason"] == "end_turn" {
        event.turn(true);
    }
    let usage = msg
        .get("usage")
        .or_else(|| msg.get("tokens"))
        .or_else(|| row.get("usage"))
        .or_else(|| row.get("tokens"))
        .unwrap_or(msg);
    let counts = usage_tokens(usage, state.model.as_deref());
    let id = string(&msg["message_id"])
        .or_else(|| string(&msg["messageId"]))
        .or_else(|| string(&row["message_id"]))
        .or_else(|| string(&row["messageId"]))
        .or_else(|| string(&msg["id"]))
        .or_else(|| string(&row["id"]));
    if id.is_some() || counts != Tokens::default() {
        let id = id.unwrap_or_else(|| {
            // Identical copies of an anonymous usage record must not be billed twice.
            let mut h = DefaultHasher::new();
            row.hash(&mut h);
            format!("anonymous-{:016x}", h.finish())
        });
        event.identify(format!("cursor:{}:{id}", state.session_id), counts);
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use crate::{config::Config, db::Database, ingest::Tailer};
    use chrono::Utc;
    use serde_json::json;
    use std::{fs, io::Write};

    #[test]
    fn grok_updates_decode_native_workspace_and_keep_session_ids_distinct() -> anyhow::Result<()> {
        use notify::{Event, EventKind, event::ModifyKind};
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

        let tmp = tempfile::tempdir()?;
        let cfg = Config::fixture(tmp.path());
        let repo = tmp.path().join("my repo");
        fs::create_dir_all(repo.join(".git"))?;
        let cwd = repo.join("project");
        let portable = cwd.to_string_lossy().replace('\\', "/");
        let slug = utf8_percent_encode(&portable, NON_ALPHANUMERIC).to_string();
        assert!(slug.contains("%2F") && slug.contains("%20"));
        let sessions = cfg.grok_home.join("sessions").join(slug);
        fs::create_dir_all(sessions.join("first"))?;
        fs::create_dir_all(sessions.join("second"))?;
        let path = sessions.join("first/updates.jsonl");
        fs::write(&path, "{\"role\":\"user\",\"content\":\"dahlia\"}\n")?;
        let roots = Tailer::roots(&cfg)?;
        let mut t = Tailer::new(Database::open(&cfg.db_path)?, Default::default());
        t.scan_roots(&roots);
        let row = t.db.session_summary("first")?.unwrap();
        assert_eq!(row.harness, "cursor");
        assert_eq!(row.cwd, cwd.to_string_lossy());
        assert_eq!(row.repo_root.as_deref(), repo.to_str());
        let second = sessions.join("second/updates.jsonl");
        fs::write(
            &second,
            "{\"role\":\"user\",\"cwd\":\"explicit\",\"content\":\"tulip\"}\n",
        )?;
        t.handle_event(
            &roots,
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(second),
        );
        assert_eq!(t.db.session_summary("second")?.unwrap().cwd, "explicit");
        assert_eq!(t.db.search_transcripts("dahlia OR tulip", 10)?.len(), 2);
        Ok(())
    }

    #[test]
    fn cache_buckets_follow_the_model_and_context_persists() {
        use super::{State, parse};
        let mut state = State::default();
        let path = std::path::Path::new("demo/agent-transcripts/a.jsonl");
        let parse_row = |state: &mut State, row| parse(&row, state, path).unwrap();
        let start = parse_row(
            &mut state,
            json!({"session_id":"session","role":"user","cwd":"repo","model":"claude-sonnet-4-6"}),
        );
        assert_eq!(start.cwd.as_deref(), Some("repo"));
        let mut state = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        let mut reply = json!({"message":{"role":"assistant","messageId":"a","usage":{"inputTokens":100,"cachedTokens":20}}});
        let claude = parse_row(&mut state, reply.clone()).usage.unwrap();
        assert_eq!(claude.message_id, "cursor:session:a");
        assert_eq!(claude.tokens.input, 100);
        reply["model"] = json!("gemini-3-pro");
        let google = parse_row(&mut state, reply).usage.unwrap();
        assert_eq!((google.tokens.input, google.tokens.cache_read), (80, 20));
    }

    #[test]
    fn nested_cursor_and_grok_sessions_resume_and_classify() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = Config::fixture(tmp.path());
        let dir = cfg
            .cursor_projects_dir
            .join("home-demo/agent-transcripts/nested");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(cfg.grok_home.join("history"))?;
        let path = dir.join("fallback.jsonl");
        let now = Utc::now();
        let user = json!({"role":"user","message":{"content":[{"type":"text","text":"saffron"}]},"timestamp":now});
        let call = json!({"role":"assistant","tool_calls":[{"id":"t","function":{"name":"shell","arguments":"test"}}],"timestamp":now});
        fs::write(&path, format!("null\n{user}\n{call}\n"))?;
        fs::write(
            cfg.cursor_projects_dir.join("home-demo/ignore.jsonl"),
            format!("{user}\n"),
        )?;
        let grok = cfg.grok_home.join("history/chat.jsonl");
        let answer = json!({"role":"assistant","sessionId":"explicit","content":"marigold","id":"one","model":"grok-build-0.1",
            "usage":{"prompt_tokens":100,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":40}}});
        fs::write(&grok, format!("{answer}\n{answer}\n"))?;
        let mut t = Tailer::new(Database::open(&cfg.db_path)?, Default::default());
        t.scan_roots(&Tailer::roots(&cfg)?);
        let status = |t: &mut Tailer, ms| -> anyhow::Result<String> {
            t.evaluate(now.timestamp_millis() + ms)?;
            Ok(t.db.session_summary("fallback")?.unwrap().status)
        };
        assert_eq!(status(&mut t, 0)?, "working");
        assert_eq!(status(&mut t, 11_000)?, "waiting");
        for i in 0..3 {
            let result = json!({"role":"tool","tool_call_id":"t","id":format!("err{i}"),"is_error":true,"content":"failure","timestamp":now});
            writeln!(fs::OpenOptions::new().append(true).open(&path)?, "{result}")?;
            t.tail_file(&path, "cursor")?;
        }
        assert_eq!(status(&mut t, 12_000)?, "looping");
        assert_eq!(status(&mut t, 61_000)?, "idle");
        assert_eq!(t.db.list_sessions_summary()?.len(), 2);
        let row = t.db.session_summary("fallback")?.unwrap();
        assert_eq!(row.cwd, "home-demo");
        assert!(!row.priced);
        assert_eq!(row.total_tokens, 0);
        let row = t.db.session_summary("explicit")?.unwrap();
        assert_eq!(row.harness, "cursor");
        assert_eq!(
            (row.total_tokens, row.input_tokens, row.cache_read_tokens),
            (110, 60, 40)
        );
        assert_eq!(t.db.search_transcripts("marigold OR saffron", 10)?.len(), 2);
        Ok(())
    }
}
