use std::{fs::File, io::BufReader, path::Path};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Tailer,
    parser::{ParsedEvent, Tokens, count, string, timestamp},
};
use crate::db::FileOffset;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    session_id: String,
    project_hash: Option<String>,
    last_updated: String,
}

fn project(path: &Path, hash: Option<&str>) -> Option<String> {
    let dir = path.parent()?.parent()?;
    let slug = dir.file_name()?.to_string_lossy();
    let registry = dir.parent()?.parent()?.join("projects.json");
    if let Ok(file) = File::open(registry) {
        if let Ok(data) = serde_json::from_reader::<_, Value>(BufReader::new(file)) {
            let projects = data.get("projects").unwrap_or(&data);
            let matches = |s: &str| s == slug || Some(s) == hash;
            for (key, value) in projects.as_object().into_iter().flatten() {
                if value.as_str().is_some_and(matches) || value["id"].as_str().is_some_and(matches)
                {
                    return Some(key.clone());
                }
                if matches(key)
                    && let Some(path) = string(&value["path"]).or_else(|| string(value))
                {
                    return Some(path);
                }
            }
        } else {
            tracing::debug!("Ignoring malformed Gemini project registry");
        }
    }
    Some(format!("gemini:{slug}"))
}

pub(super) fn tokens(t: &Value) -> Tokens {
    let input = count(&t["input"]);
    let cache_read = count(&t["cached"]).min(input);
    Tokens {
        input: input - cache_read,
        cache_read,
        output: count(&t["output"]) + count(&t["thoughts"]),
        cache_creation: 0,
    }
}

fn message(row: &Value, session_id: &str) -> Option<ParsedEvent> {
    let kind = row["type"].as_str()?;
    let mut event = ParsedEvent {
        harness: "gemini",
        session_id: session_id.into(),
        timestamp: timestamp(&row["timestamp"]),
        model: string(&row["model"]),
        cwd: string(&row["cwd"]),
        ..Default::default()
    };
    match kind {
        "user" => {
            event.turn(false);
            event.text("user", &row["content"]);
        }
        "gemini" | "assistant" => event.text("assistant", &row["content"]),
        "info" => {}
        "error" => event.text("error", &row["content"]),
        _ => return None,
    }
    for call in row["toolCalls"].as_array().into_iter().flatten() {
        event.call_record(call);
    }
    if let Some(id) = string(&row["id"]) {
        event.identify(format!("gemini:{session_id}:{id}"), tokens(&row["tokens"]));
    }
    Some(event)
}

pub fn parse(row: &Value, state: &mut State, path: &Path) -> Vec<ParsedEvent> {
    let data = row.get("$set").unwrap_or(row);
    let mut events = Vec::new();
    let session = string(&data["sessionId"]);
    let initial =
        state.session_id.is_empty() || session.as_ref().is_some_and(|id| id != &state.session_id);
    if let Some(id) = session {
        if initial {
            *state = State::default();
        }
        state.session_id = id;
    }
    if state.session_id.is_empty() {
        return events;
    }
    if let Some(hash) = string(&data["projectHash"]) {
        state.project_hash = Some(hash);
    }
    let updated = timestamp(&data["lastUpdated"]);
    if !updated.is_empty() {
        state.last_updated.clone_from(&updated);
    }
    let cwd = string(&data["cwd"])
        .or_else(|| string(&data["projectRoot"]))
        .or_else(|| string(&data["projectPath"]))
        .or_else(|| string(&data["workingDirectory"]));
    if initial || cwd.is_some() || data["startTime"].is_string() || data["projectHash"].is_string()
    {
        events.push(ParsedEvent {
            harness: "gemini",
            session_id: state.session_id.clone(),
            cwd: cwd.or_else(|| project(path, state.project_hash.as_deref())),
            timestamp: timestamp(&data["startTime"]),
            model: string(&data["model"]),
            ..Default::default()
        });
    }
    for item in data["messages"].as_array().into_iter().flatten() {
        if let Some(e) = message(item, &state.session_id) {
            events.push(e);
        } else {
            tracing::debug!("Skipping unknown Gemini message");
        }
    }
    if let Some(mut e) = message(data, &state.session_id) {
        if e.timestamp.is_empty() {
            e.timestamp.clone_from(&state.last_updated);
        }
        events.push(e);
    } else if row.get("$set").is_some()
        && data["tokens"].is_object()
        && let Some(id) = string(&data["id"]).or_else(|| string(&row["id"]))
    {
        let mut e = ParsedEvent {
            harness: "gemini",
            session_id: state.session_id.clone(),
            model: string(&data["model"]),
            timestamp: timestamp(&data["timestamp"]),
            ..Default::default()
        };
        e.identify(
            format!("gemini:{}:{id}", state.session_id),
            tokens(&data["tokens"]),
        );
        events.push(e);
    }
    // The header can describe the end of a legacy conversation. Apply it last
    // so its timestamp doesn't suppress the tool events that precede it.
    if (!initial
        || data["messages"].is_array()
        || events.first().is_some_and(|e| e.timestamp.is_empty()))
        && !updated.is_empty()
    {
        events.push(ParsedEvent {
            harness: "gemini",
            session_id: state.session_id.clone(),
            timestamp: updated,
            model: string(&data["model"]),
            ..Default::default()
        });
    }
    events
}

pub(super) fn legacy(tailer: &mut Tailer, path: &Path) -> Result<()> {
    let absolute = std::path::absolute(path)?;
    let path = absolute.as_path();
    let key = path.to_str().context("invalid Gemini session path")?;
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let size = i64::try_from(meta.len())?;
    let modified_ms = DateTime::<Utc>::from(meta.modified()?).timestamp_millis();
    let saved = tailer.db.get_file_offset(key)?;
    if saved.as_ref().is_some_and(|o| {
        o.harness == "gemini" && o.file_size == size && o.modified_ms == modified_ms
    }) {
        return Ok(());
    }
    let data: Value = serde_json::from_reader(BufReader::new(file))?;
    let mut state = State::default();
    let events = parse(&data, &mut state, path);
    anyhow::ensure!(!events.is_empty(), "unknown Gemini session format");
    let tx = tailer.db.begin_batch()?;
    if tailer.db.get_file_offset(key)? != saved {
        return Ok(());
    }
    for mut event in events {
        if tailer.stop.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        event.resolve_path(&mut tailer.repos);
        Tailer::persist(&tailer.db, event, tailer.live)?;
    }
    tailer.db.upsert_file_offset(
        key,
        &FileOffset {
            harness: "gemini".into(),
            byte_offset: size,
            file_size: size,
            modified_ms,
            parser_state: "{}".into(),
        },
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db::Database};
    use serde_json::json;
    use std::{fs, io::Write};

    #[test]
    fn invalid_registry_undated_messages_and_tool_patches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = Config::fixture(temp.path());
        let dir = cfg.gemini_tmp.join("garden/chats");
        fs::create_dir_all(&dir)?;
        fs::write(
            cfg.gemini_tmp.parent().unwrap().join("projects.json"),
            "invalid",
        )?;
        let path = dir.join("session-tools.jsonl");
        let mut tailer = Tailer::new(Database::open(&cfg.db_path)?, Default::default());
        let now = Utc::now();
        let header = json!({"sessionId":"s","projectHash":"h","lastUpdated":now});
        let mut answer = json!({"id":"m","model":"gemini-3-flash","type":"gemini","content":"fern",
            "toolCalls":[{"id":"t","name":"lookup","status":"pending"}]});
        fs::write(&path, format!("{header}\n{answer}\n"))?;
        tailer.tail_file(&path, "gemini")?;
        tailer.evaluate(now.timestamp_millis() + 11_000)?;
        let session = tailer.db.session_summary("s")?.unwrap();
        assert_eq!(session.cwd, "gemini:garden");
        assert_eq!(session.status, "waiting");
        answer["toolCalls"][0]["status"] = json!("error");
        let patch = json!({"id":"m","$set":{"tokens":{"input":14,"cached":7,"output":2}}});
        let info = json!({"id":"i","type":"info","content":"internal"});
        writeln!(
            fs::OpenOptions::new().append(true).open(&path)?,
            "{answer}\n{answer}\n{patch}\n{info}"
        )?;
        tailer.tail_file(&path, "gemini")?;
        tailer.evaluate(now.timestamp_millis() + 12_000)?;
        let session = tailer.db.session_summary("s")?.unwrap();
        assert_eq!(session.status, "working");
        assert_eq!(session.consecutive_errors, 1);
        assert_eq!(session.total_tokens, 16);
        assert_eq!(
            tailer.db.search_transcripts("fern OR internal", 10)?.len(),
            1
        );
        Ok(())
    }

    #[test]
    fn jsonl_resume_patches_and_legacy_rewrites() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = Config::fixture(temp.path());
        let chats = config.gemini_tmp.join("slug/chats");
        fs::create_dir_all(&chats)?;
        fs::write(
            config.gemini_tmp.parent().unwrap().join("projects.json"),
            r#"{"projects":{"workspace":"slug"}}"#,
        )?;
        let path = chats.join("session-demo.jsonl");
        let now = Utc::now();
        let user = json!({"type":"user","id":"u","content":[{"text":"orchid"}],"timestamp":now});
        let answer = json!({"type":"gemini","id":"a","content":"magnolia","model":"gemini-2.5-pro",
            "thoughts":[{"description":"private"}],"tokens":{"input":100,"cached":40,"output":7,"thoughts":2},
            "timestamp":now,"toolCalls":[{"id":"call","name":"shell","status":"pending"}]});
        let header =
            json!({"sessionId":"modern","projectHash":"hash","startTime":now,"lastUpdated":now});
        fs::write(&path, format!("{header}\n{user}\n{answer}\n"))?;
        let create = || -> Result<Tailer> {
            Ok(Tailer::new(
                Database::open(&config.db_path)?,
                Default::default(),
            ))
        };
        let mut tailer = create()?;
        tailer.tail_file(&path, "gemini")?;
        tailer.evaluate(now.timestamp_millis() + 11_000)?;
        assert_eq!(
            tailer.db.session_summary("modern")?.unwrap().status,
            "waiting"
        );
        drop(tailer);
        let patch = json!({"$set":{"lastUpdated":now,"future":{},"messages":[user,answer]}});
        writeln!(
            fs::OpenOptions::new().append(true).open(&path)?,
            "{patch}\n{answer}\nnull"
        )?;
        let legacy = chats.join("session-old.json");
        let mut old = json!({"sessionId":"old","cwd":"explicit","messages":[answer]});
        fs::write(&legacy, old.to_string())?;
        fs::write(
            chats.join("ignored.jsonl"),
            r#"{"sessionId":"wrong"}"#.to_owned() + "\n",
        )?;
        let mut tailer = create()?;
        tailer.scan_roots(&Tailer::roots(&config)?);
        old["messages"][0]["content"] = json!("chrysanthemum");
        old["messages"][0]["tokens"]["output"] = json!(17);
        fs::write(&legacy, old.to_string())?;
        tailer.scan_roots(&Tailer::roots(&config)?);
        tailer.scan_roots(&Tailer::roots(&config)?);
        let db = &tailer.db;
        assert_eq!(db.list_sessions_summary()?.len(), 2);
        let modern = db.session_summary("modern")?.unwrap();
        assert_eq!(modern.cwd, "workspace");
        assert_eq!(
            (
                modern.input_tokens,
                modern.cache_read_tokens,
                modern.output_tokens,
                modern.total_tokens
            ),
            (60, 40, 9, 109)
        );
        let old = db.session_summary("old")?.unwrap();
        assert_eq!(old.cwd, "explicit");
        assert_eq!(old.total_tokens, 119);
        for word in ["orchid", "magnolia", "chrysanthemum"] {
            assert_eq!(db.search_transcripts(word, 10)?.len(), 1);
        }
        assert!(db.search_transcripts("private", 10)?.is_empty());
        Ok(())
    }
}
