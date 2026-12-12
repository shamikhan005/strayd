use super::*;
use crate::{
    ingest::parser::{ParsedEvent, Tokens, Usage},
    proc::OrphanCandidate,
};
use axum::body::{Body, to_bytes};
use futures_util::StreamExt;
use tower::ServiceExt;

const WHEN: &str = "2026-01-01T00:00:00Z";
const HOST: &str = "127.0.0.1:4747";

#[tokio::test]
async fn websocket_publishes_snapshots_and_acknowledges_close() -> anyhow::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    let server = tokio::spawn(axum::serve(listener, router(fixture()?)).into_future());
    let (mut client, _) = tokio_tungstenite::connect_async(url).await?;
    for _ in 0..2 {
        let frame = time::timeout(Duration::from_secs(4), client.next())
            .await?
            .unwrap()?;
        let data: Value = serde_json::from_str(frame.to_text()?)?;
        assert_eq!(data["totals"]["total_tokens"], 102);
        assert_eq!(data["orphans"][0]["pid"], 42);
    }
    client.close(None).await?;
    let response = time::timeout(Duration::from_secs(2), client.next())
        .await?
        .unwrap()?;
    assert!(response.is_close());
    server.abort();
    Ok(())
}

fn fixture() -> anyhow::Result<Database> {
    let db = Database::open(std::path::Path::new(":memory:"))?;
    let event = ParsedEvent {
        session_id: "a:1".into(),
        timestamp: WHEN.into(),
        cwd: Some("demo".into()),
        git_branch: Some("main".into()),
        tool: Some("shell".into()),
        harness: "codex",
        model: Some("gpt-5".into()),
        errors: 3,
        ..Default::default()
    };
    db.upsert_session(&event)?;
    let usage = Usage {
        message_id: "m".into(),
        tokens: Tokens {
            input: 80,
            output: 10,
            cache_read: 10,
            cache_creation: 2,
        },
    };
    for _ in 0..2 {
        db.record_message_usage(&event, &usage)?;
    }
    db.insert_transcript_entry("a:1", "assistant", "Running tests", WHEN)?;
    db.insert_transcript_entry("a:1", "user", "Run them again", WHEN)?;
    db.sync_orphan_processes(
        &[OrphanCandidate {
            pid: 42,
            start_time_sec: 123,
            name: "node".into(),
            cmdline: "node vite".into(),
            cwd: None,
            repo_root: None,
            bound_ports: vec![3000],
            memory_bytes: 10,
            cpu_pct: 1.,
            reason: "dead_parent".into(),
        }],
        WHEN,
    )?;
    Ok(db)
}

async fn json_response(app: &Router, req: Request, status: StatusCode) -> anyhow::Result<Value> {
    let response = app.clone().oneshot(req).await?;
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 65536).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn get_json(app: &Router, path: &str) -> anyhow::Result<Value> {
    let req = Request::get(path)
        .header(header::HOST, HOST)
        .body(Body::empty())?;
    json_response(app, req, StatusCode::OK).await
}

#[tokio::test]
async fn health_lists_search_handoff_and_snapshot() -> anyhow::Result<()> {
    let db = fixture()?;
    let state: Value = serde_json::from_str(&snapshot(&db)?)?;
    let app = router(db);
    let health = get_json(&app, "/api/health").await?;
    assert_eq!(
        health,
        json!({"status":"ok", "version":env!("CARGO_PKG_VERSION"), "pid":std::process::id()})
    );

    let rows = get_json(&app, "/api/sessions").await?;
    assert_eq!(state["sessions"], rows);
    assert_eq!(state["totals"]["total_tokens"], 102);
    assert_eq!(rows[0]["total_tokens"], 102);
    assert_eq!(rows[0]["est_cost_usd"], 0.00020375);
    assert_eq!(rows[0]["input_tokens"], 80);
    assert_eq!(rows[0]["output_tokens"], 10);
    assert_eq!(rows[0]["cache_read_tokens"], 10);
    assert_eq!(rows[0]["cache_creation_tokens"], 2);
    assert_eq!(rows[0]["session_id"], "a:1");
    assert_eq!(rows[0]["cwd"], "demo");
    assert_eq!(rows[0].get("repo_root"), Some(&Value::Null));
    assert_eq!(rows[0]["started_at"], WHEN);
    assert_eq!(rows[0]["last_tool_name"], "shell");
    assert_eq!(rows[0]["git_branch"], "main");
    assert_eq!(rows[0]["consecutive_errors"], 3);
    assert_eq!(rows[0]["last_event_at"], WHEN);
    let orphans = get_json(&app, "/api/orphans").await?;
    assert_eq!(state["orphans"], orphans);
    assert_eq!(orphans[0]["pid"], 42);
    assert_eq!(orphans[0]["start_time_sec"], 123);
    assert_eq!(orphans[0]["bound_ports"], json!([3000]));
    assert_eq!(orphans[0]["first_seen_at"], WHEN);

    let hits = get_json(&app, "/api/search?q=run&limit=1").await?;
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["recorded_at"], WHEN);
    assert!(hits[0]["snippet"].as_str().unwrap().contains('['));
    assert_eq!(get_json(&app, "/api/search?q=%22").await?, json!([]));
    let handoff = get_json(&app, "/api/sessions/a%3A1/handoff").await?;
    assert!(
        handoff["markdown"]
            .as_str()
            .unwrap()
            .contains("Tokens: 102")
    );
    for key in ["git_status", "commits", "diff_stat"] {
        assert_eq!(handoff[key], "");
        assert!(
            handoff["unavailable"]
                .as_array()
                .unwrap()
                .contains(&json!(key))
        );
    }
    assert!(handoff["markdown"].as_str().unwrap().contains("API equiv."));
    Ok(())
}

#[tokio::test]
async fn reap_rejects_wrong_start_time_and_foreign_origins() -> anyhow::Result<()> {
    let app = router(fixture()?);
    let pid = std::process::id();
    let request = |origin: &str| {
        Request::post(format!("/api/reap/{pid}"))
            .header(header::HOST, HOST)
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"start_time_sec":u64::MAX}).to_string()))
    };
    let res = json_response(
        &app,
        request("http://127.0.0.1:4747")?,
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(res, json!({"pid":pid,"outcome":"SkippedMismatch"}));
    assert_eq!(
        app.oneshot(request("https://example.org")?).await?.status(),
        StatusCode::FORBIDDEN
    );
    Ok(())
}
