use std::{collections::HashSet, path::Path, sync::atomic::Ordering, time::Duration};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, Row, Statement};
use serde_json::Value;

use super::{
    Tailer,
    parser::{ParsedEvent, Tokens, count, string, timestamp},
};
use crate::db::FileOffset;

const V1: [&str; 3] = ["session", "message", "part"];
const V2: [&str; 3] = ["session_v2", "session_message", "session_part"];

pub(super) struct Source {
    db: Connection,
    version: Option<i64>,
}

impl Source {
    fn open(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_millis(500))?;
        db.execute_batch(
            "PRAGMA query_only=ON; PRAGMA cache_size=-512; PRAGMA trusted_schema=OFF;",
        )?;
        Ok(Self { db, version: None })
    }
}

pub(super) fn poll(tailer: &mut Tailer, path: &Path) -> Result<()> {
    if !path.is_file() {
        tailer.opencode = None;
        return Ok(());
    }
    // data_version observes commits in the WAL even when its mtime is unchanged.
    // Keep no read transaction open between polls.
    let mut source = match tailer.opencode.take() {
        Some(db) => db,
        None => Source::open(path)?,
    };
    let version = source
        .db
        .pragma_query_value(None, "data_version", |r| r.get(0))?;
    if source.version != Some(version) {
        let db = &source.db;
        let tables = db
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let available = |schema: [&str; 3]| schema.iter().all(|name| tables.contains(*name));
        let key = format!("sqlite://{}", std::path::absolute(path)?.display());
        let mut v2 = false;
        let mut retry = false;
        if available(V2) {
            match scan(tailer, db, V2, &format!("{key}#v2"), false) {
                Ok(()) => v2 = true,
                Err(error) => {
                    retry = true;
                    tracing::warn!(%error,"Could not read OpenCode v2 tables");
                }
            }
        }
        if available(V1) {
            scan(tailer, db, V1, &key, v2)?;
        } else if !v2 {
            tracing::debug!("No supported OpenCode schema");
        }
        source.version = (!retry).then_some(version);
    }
    tailer.opencode = Some(source);
    Ok(())
}

// Table and column identifiers are fixed in the adapter, never read from a log.
fn columns(db: &Connection, table: &str) -> Result<HashSet<String>> {
    Ok(db
        .prepare("SELECT name FROM pragma_table_info(?1)")?
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn scan(
    tailer: &mut Tailer,
    db: &Connection,
    [session, message, part]: [&str; 3],
    key: &str,
    prefer_v2: bool,
) -> Result<()> {
    let s = columns(db, session)?;
    let m = columns(db, message)?;
    let p = columns(db, part)?;
    let directory = if s.contains("directory") {
        "s.directory"
    } else {
        "NULL"
    };
    let role = if m.contains("type") { "m.type" } else { "NULL" };
    let created = if m.contains("time_created") {
        "m.time_created"
    } else {
        "NULL"
    };
    let updated = if m.contains("time_updated") {
        "m.time_updated"
    } else {
        "0"
    };
    let part_updated = if p.contains("time_updated") {
        "time_updated"
    } else {
        "0"
    };
    let kind = if p.contains("type") { "type" } else { "NULL" };
    let call = if p.contains("call_id") {
        "call_id"
    } else {
        "NULL"
    };
    let order = if p.contains("ordinal") {
        "ordinal"
    } else {
        "rowid"
    };
    let exclude = if prefer_v2 {
        "AND NOT EXISTS (SELECT 1 FROM session_v2 v WHERE v.id=m.session_id)"
    } else {
        ""
    };
    let mut parts = db.prepare(&format!(
        "SELECT data,{kind},{call} FROM {part} WHERE message_id=?1 ORDER BY {order}"
    ))?;
    // Only fetch payloads for new rows and in-place updates, including late parts.
    // Separate cursors per schema prevent one generation from hiding the other.
    let mut tx = tailer.db.begin_batch()?;
    let mut offset = tailer
        .db
        .get_file_offset(key)?
        .unwrap_or_else(|| FileOffset {
            harness: "opencode".into(),
            byte_offset: 0,
            file_size: 0,
            modified_ms: 0,
            parser_state: "0".into(),
        });
    let last_part = offset.parser_state.parse::<i64>().unwrap_or_default();
    let previous_row = offset.byte_offset;
    let snapshot = db.unchecked_transaction()?;
    let (part_id, part_time): (i64, i64) = snapshot.query_row(
        &format!("SELECT coalesce(max(rowid),0),coalesce(max({part_updated}),0) FROM {part}"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let changes = if offset.byte_offset > 0 && (part_id > offset.file_size || part_time > last_part)
    {
        format!("OR m.id IN (SELECT message_id FROM {part} WHERE rowid>?3 OR {part_updated}>?4)")
    } else {
        String::new()
    };
    let mut stmt = snapshot.prepare(&format!(
        "SELECT m.rowid,coalesce({updated},0),m.id,m.session_id,m.data,{directory},{role},{created}
         FROM {message} m JOIN {session} s ON s.id=m.session_id
         WHERE (m.rowid>?1 OR {updated}>?2 {changes}) {exclude} ORDER BY m.rowid"
    ))?;
    let mut rows = if changes.is_empty() {
        stmt.query((offset.byte_offset, offset.modified_ms))?
    } else {
        stmt.query((
            offset.byte_offset,
            offset.modified_ms,
            offset.file_size,
            last_part,
        ))?
    };
    let mut n = 0;
    while let Some(row) = rows.next()? {
        if tailer.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        offset.byte_offset = offset.byte_offset.max(row.get(0)?);
        offset.modified_ms = offset.modified_ms.max(row.get(1).unwrap_or_default());
        if let Some(mut event) = parse(row, &mut parts)? {
            event.resolve_path(&mut tailer.repos);
            Tailer::persist(&tailer.db, event, tailer.live)?;
        }
        n += 1;
        if n >= 128 && offset.byte_offset > previous_row {
            // Rows arrive in rowid order. Once past the previous watermark,
            // all older in-place changes have also been consumed.
            offset.file_size = part_id;
            offset.parser_state = part_time.to_string();
            tailer.db.upsert_file_offset(key, &offset)?;
            tx.commit()?;
            tx = tailer.db.begin_batch()?;
            if tailer.db.get_file_offset(key)?.as_ref() != Some(&offset) {
                // A concurrent --summary advanced the checkpoint.
                return Ok(());
            }
            n = 0;
        }
    }
    offset.file_size = part_id;
    offset.parser_state = part_time.to_string();
    tailer.db.upsert_file_offset(key, &offset)?;
    tx.commit()?;
    Ok(())
}

fn json(row: &Row<'_>, col: usize) -> Option<Value> {
    let value = row.get_ref(col).ok()?.as_bytes().ok()?;
    serde_json::from_slice(value).ok()
}

fn parse(row: &Row<'_>, parts: &mut Statement<'_>) -> Result<Option<ParsedEvent>> {
    let (Ok(id), Ok(session_id), Some(data)) = (
        row.get::<_, String>(2),
        row.get::<_, String>(3),
        json(row, 4),
    ) else {
        tracing::debug!("Skipping malformed OpenCode message");
        return Ok(None);
    };
    let kind = row.get::<_, String>(6).ok();
    let role = match data["role"]
        .as_str()
        .or(kind.as_deref())
        .or_else(|| data["type"].as_str())
    {
        Some("assistant") => "assistant",
        Some("user") => "user",
        _ => {
            tracing::debug!("Skipping unknown OpenCode role");
            return Ok(None);
        }
    };
    if role == "user" && (data["synthetic"] == true || data["compaction"] == true) {
        return Ok(None);
    }
    let mut event = ParsedEvent {
        harness: "opencode",
        session_id,
        cwd: row.get(5).ok().or_else(|| string(&data["path"]["cwd"])),
        model: string(&data["modelID"])
            .or_else(|| string(&data["model"]["modelID"]))
            .or_else(|| string(&data["model"]["id"]))
            .or_else(|| string(&data["model"])),
        reported_cost: data["cost"].as_f64().filter(|c| *c > 0.0 && c.is_finite()),
        ..Default::default()
    };
    event.timestamp = timestamp(&data["time"]["completed"]);
    if event.timestamp.is_empty() {
        event.timestamp = timestamp(&data["time"]["created"]);
    }
    if event.timestamp.is_empty()
        && let Ok(ms) = row.get::<_, i64>(7).or_else(|_| row.get(1))
        && ms > 0
    {
        event.timestamp = timestamp(&Value::from(ms));
    }
    if role == "user" {
        event.turn(false);
    }
    let mut rows = parts.query([&id])?;
    let mut marker = false;
    while let Some(part) = rows.next()? {
        let Some(body) = json(part, 0) else {
            tracing::debug!("Skipping malformed OpenCode part");
            continue;
        };
        let kind = part.get::<_, String>(1).ok();
        match body["type"].as_str().or(kind.as_deref()) {
            Some("compaction") if role == "user" => return Ok(None),
            Some("text") if body["synthetic"] != true => event.text(role, &body["text"]),
            Some("tool") => {
                let call = string(&body["callID"])
                    .or_else(|| string(&body["callId"]))
                    .or_else(|| part.get(2).ok())
                    .or_else(|| string(&body["id"]));
                let name = string(&body["tool"])
                    .or_else(|| string(&body["name"]))
                    .unwrap_or_else(|| "tool".into());
                let state = body.get("state").unwrap_or(&body);
                event.tool_call(call.clone(), name, &state["input"]);
                match state["status"].as_str() {
                    Some("error" | "failed") => event.tool_result(call, true, &state["error"]),
                    Some("completed" | "success") => event.tool_result(call, false, &Value::Null),
                    _ => {}
                }
            }
            Some("step-start" | "step-finish") => marker = true,
            Some("reasoning" | "compaction" | "text") => {}
            _ => tracing::debug!("Skipping unknown OpenCode part"),
        }
    }
    // V2 stores the user's prompt directly on session_message.
    if role == "user" && event.entries.is_empty() {
        event.text(role, &data["text"]);
    }
    // OpenCode has already split out the provider's cache and reasoning buckets.
    let t = &data["tokens"];
    let tokens = Tokens {
        input: count(&t["input"]),
        output: count(&t["output"]) + count(&t["reasoning"]),
        cache_read: count(&t["cache"]["read"]),
        cache_creation: count(&t["cache"]["write"]),
    };
    if marker && event.entries.is_empty() && tokens == Tokens::default() {
        return Ok(None);
    }
    event.identify(format!("opencode:{id}"), tokens);
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn readonly_mixed_schema_poll_resume_and_late_parts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("opencode.db");
        let new = || -> Result<Tailer> {
            Ok(Tailer::new(
                Database::open(&temp.path().join("strayd.db"))?,
                Default::default(),
            ))
        };
        let mut t = new()?;
        poll(&mut t, &path)?;
        assert!(!path.exists());
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
        PRAGMA journal_mode=WAL;
        CREATE TABLE session(id TEXT PRIMARY KEY,directory TEXT);
        CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_updated INTEGER,data TEXT);
        CREATE TABLE part(message_id TEXT,time_updated INTEGER,data TEXT);
        CREATE TABLE session_v2(id TEXT PRIMARY KEY,directory TEXT);
        CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,data TEXT);
        CREATE TABLE session_part(message_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,data TEXT);
        INSERT INTO session VALUES ('legacy','work'),('same','wrong'),('noise','invalid');
        INSERT INTO session_v2 VALUES ('same','right');
        INSERT INTO message VALUES
          ('old','same',1,'{"role":"assistant","tokens":{"input":300}}'),
          ('bad','legacy',1,'{bad'),
          ('comp','noise',2,'{"role":"user"}'),
          ('only','noise',2,'{"role":"assistant"}'),
          ('one','legacy',3,'{"role":"assistant","providerID":"anthropic","modelID":"claude-sonnet-4-6","tokens":{"input":10,"output":4,"reasoning":3,"cache":{"read":5,"write":2}},"cost":0.012,"time":{"created":1700000000000}}');
        INSERT INTO part VALUES
          ('old',1,'{"type":"text","text":"obsolete"}'),
          ('comp',2,'{"type":"text","text":"synthetic"}'),
          ('comp',2,'{"type":"compaction"}'),
          ('only',2,'{"type":"step-start"}'),
          ('one',3,'{"type":"text","text":"violet"}'),
          ('one',3,'{"type":"reasoning","text":"private"}'),
          ('one',3,'{"type":"step-finish","tokens":{"input":300}}');
        INSERT INTO session_message VALUES ('prompt','same','user','{"text":"sandalwood"}'),
            ('two','same','assistant','{"model":{"id":"gemini-2.5-flash"},"tokens":{"input":15,"output":5}}');
        INSERT INTO session_part VALUES ('two',0,'text',null,'{"text":"jasmine"}'),
            ('two',1,'tool','call','{"tool":"read","state":{"status":"error","error":"missing"}}');
        "#)?;
        poll(&mut t, &path)?;
        let source = &t.opencode.as_ref().unwrap().db;
        assert!(source.is_readonly("main")?);
        assert!(source.execute("DELETE FROM message", []).is_err());
        assert_eq!(
            source.pragma_query_value(None, "busy_timeout", |r| r.get::<_, i64>(0))?,
            500
        );
        poll(&mut t, &path)?;
        drop(t);
        let mut t = new()?;
        poll(&mut t, &path)?;
        assert_eq!(t.db.list_sessions_summary()?.len(), 2);
        let legacy = t.db.session_summary("legacy")?.unwrap();
        assert_eq!(legacy.harness, "opencode");
        assert_eq!((legacy.total_tokens, legacy.output_tokens), (24, 7));
        assert_eq!(legacy.est_cost_usd, 0.012);
        let same = t.db.session_summary("same")?.unwrap();
        assert_eq!(same.total_tokens, 20);
        assert_eq!(same.cwd, "right");
        assert_eq!(same.consecutive_errors, 1);
        assert_eq!(same.last_tool_name.as_deref(), Some("read"));
        assert_eq!(
            t.db.search_transcripts("violet OR jasmine OR sandalwood", 10)?
                .len(),
            3
        );
        assert!(
            t.db.search_transcripts("synthetic OR obsolete OR private", 10)?
                .is_empty()
        );
        db.execute_batch(r#"
          UPDATE message SET time_updated=4,data='{"role":"assistant","tokens":{"input":20,"output":5}}' WHERE id='one';
          INSERT INTO message VALUES ('three','legacy',4,'{"role":"user"}');
          INSERT INTO part VALUES ('three',4,'{"type":"text","text":"pepper"}');
        "#)?;
        poll(&mut t, &path)?;
        assert_eq!(t.db.session_summary("legacy")?.unwrap().total_tokens, 25);
        db.execute_batch(r#"UPDATE part SET time_updated=5,data='{"type":"text","text":"lemon"}' WHERE message_id='three';"#)?;
        poll(&mut t, &path)?;
        assert!(t.db.search_transcripts("pepper", 10)?.is_empty());
        assert_eq!(t.db.search_transcripts("lemon OR violet", 10)?.len(), 2);
        Ok(())
    }
}
