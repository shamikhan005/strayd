mod assets;

use std::{io, net::Ipv4Addr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Mutex, task::spawn_blocking, time};

use crate::{
    db::{Database, OrphanRecord, SearchHit, SessionSummary},
    git,
    proc::reaper::{ReapOutcome, reap_process},
};

type Db = Arc<Mutex<Database>>;
type ApiResult<T> = Result<T, StatusCode>;

pub async fn bind(port: u16, db: Database) -> io::Result<impl IntoFuture<Output = io::Result<()>>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    tracing::info!("Dashboard http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, router(db)))
}

fn router(db: Database) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/{id}/handoff", get(handoff))
        .route("/api/orphans", get(orphans))
        .route("/api/reap/{pid}", post(reap))
        .route("/api/search", get(search))
        .route("/ws", get(websocket))
        .fallback(get(assets::serve))
        .layer(DefaultBodyLimit::max(1024))
        .layer(middleware::from_fn(local_only))
        .with_state(Arc::new(Mutex::new(db)))
}

// Loopback binding alone doesn't prevent a foreign website opening a WebSocket
// or using DNS rebinding. Vite forwards the original Host and Origin together.
async fn local_only(request: Request, next: Next) -> ApiResult<Response> {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    if !host
        .parse::<Authority>()
        .is_ok_and(|h| matches!(h.host(), "127.0.0.1" | "localhost"))
        || headers
            .get(header::ORIGIN)
            .is_some_and(|o| *o != format!("http://{host}"))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(
        "default-src 'self'; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; frame-ancestors 'none'; base-uri 'none'"));
    Ok(response)
}

fn internal(error: impl std::fmt::Display) -> StatusCode {
    tracing::warn!(%error, "Dashboard request failed");
    StatusCode::INTERNAL_SERVER_ERROR
}

// Keep SQLite work off the current-thread executor. Queue reads before taking
// a worker thread and release the database before Git or socket I/O.
async fn read<T: Send + 'static>(
    db: Db,
    query: impl FnOnce(&Database) -> anyhow::Result<T> + Send + 'static,
) -> ApiResult<T> {
    let db = db.lock_owned().await;
    spawn_blocking(move || query(&db))
        .await
        .map_err(internal)?
        .map_err(internal)
}

async fn health() -> Json<Value> {
    Json(json!({"status":"ok", "version":env!("CARGO_PKG_VERSION"), "pid":std::process::id()}))
}

async fn sessions(State(db): State<Db>) -> ApiResult<Json<Vec<SessionSummary>>> {
    read(db, Database::list_sessions_summary).await.map(Json)
}

async fn orphans(State(db): State<Db>) -> ApiResult<Json<Vec<OrphanRecord>>> {
    read(db, Database::list_orphan_processes).await.map(Json)
}

async fn handoff(State(db): State<Db>, Path(id): Path<String>) -> ApiResult<Json<git::Handoff>> {
    let session = read(db, move |db| db.session_summary(&id))
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(git::handoff(session).await))
}

#[derive(Deserialize)]
struct Identity {
    start_time_sec: u64,
}

async fn reap(Path(pid): Path<u32>, Json(body): Json<Identity>) -> ApiResult<Response> {
    let outcome = spawn_blocking(move || {
        reap_process(&mut sysinfo::System::new()?, pid, body.start_time_sec)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    let code = match outcome {
        ReapOutcome::Terminated => StatusCode::OK,
        ReapOutcome::NotFound => StatusCode::NOT_FOUND,
        ReapOutcome::SkippedMismatch => StatusCode::CONFLICT,
    };
    Ok((
        code,
        Json(json!({"pid":pid, "outcome":format!("{outcome:?}")})),
    )
        .into_response())
}

#[derive(Deserialize)]
struct Search {
    q: String,
    limit: Option<u32>,
}

async fn search(
    State(db): State<Db>,
    Query(params): Query<Search>,
) -> ApiResult<Json<Vec<SearchHit>>> {
    let q = params.q.trim();
    if q.is_empty() {
        return Ok(Json(vec![]));
    }
    if q.len() > 512 || q.contains('\0') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let limit = params.limit.unwrap_or(30).min(100);
    // Search literal words, including punctuation typed mid-query, without
    // interpreting user text as FTS operators or column selectors.
    let query = q
        .split_whitespace()
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    read(db, move |db| db.search_transcripts(&query, limit))
        .await
        .map(Json)
}

#[derive(Serialize)]
struct Snapshot {
    sessions: Vec<SessionSummary>,
    orphans: Vec<OrphanRecord>,
    totals: Totals,
}

#[derive(Serialize, Default)]
struct Totals {
    total_tokens: i64,
    est_cost_usd: f64,
    active: usize,
    waiting: usize,
    looping: usize,
    orphans: usize,
}

fn snapshot(db: &Database) -> anyhow::Result<String> {
    let sessions = db.list_sessions_summary()?;
    let orphans = db.list_orphan_processes()?;
    let mut totals = Totals {
        orphans: orphans.len(),
        ..Default::default()
    };
    for session in &sessions {
        totals.total_tokens += session.total_tokens;
        totals.est_cost_usd += session.est_cost_usd;
        match session.status.as_str() {
            "working" => totals.active += 1,
            "waiting" => totals.waiting += 1,
            "looping" => totals.looping += 1,
            _ => {}
        }
    }
    Ok(serde_json::to_string(&Snapshot {
        sessions,
        orphans,
        totals,
    })?)
}

async fn websocket(State(db): State<Db>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| stream(socket, db))
}

async fn stream(mut socket: WebSocket, db: Db) {
    let mut tick = time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) => {
                    // Tungstenite queues the close acknowledgement during recv.
                    // Flush it before dropping the connection.
                    let _ = time::timeout(Duration::from_secs(1), socket.flush()).await;
                    break;
                }
                None | Some(Err(_)) => break,
                _ => continue,
            },
            _ = tick.tick() => {
                let Ok(data) = read(db.clone(), snapshot).await else { break };
                let send = socket.send(Message::Text(data.into()));
                if !matches!(time::timeout(Duration::from_secs(5), send).await, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
