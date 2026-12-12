# strayd

`strayd` monitors local Claude and Codex sessions and orphan processes. Run the binary and open [the dashboard](http://127.0.0.1:4747). It binds only to IPv4 loopback. The dashboard and SQLite engine are embedded. Git is optional for session handoffs.

## Build

From the repository root with Rust and Node.js installed, run these commands in order.

```sh
npm --prefix web ci
npm --prefix web run build
cargo build --release
```

Distribute just `target/release/strayd` (on Windows, `target\release\strayd.exe`). Rebuild the frontend before recompiling a release after any dashboard edits. Rust tests can run without the frontend build.

## Run

- `strayd --port 5757` changes the port. The flag takes precedence over `STRAYD_PORT`.
- `strayd --no-web` runs the daemon without an HTTP listener.
- `strayd --no-notify` disables desktop alerts.
- `strayd --summary` and `strayd --orphans` print one snapshot and exit.
- `STRAYD_DB_PATH` overrides the SQLite file location. `CODEX_HOME` overrides the Codex home directory.

The local API includes transcript search, command lines, and process termination. Keep it on a trusted machine and avoid exposing it through tunnels or public proxies. A reap request requires the process start time in seconds. A mismatch returns HTTP 409.

## Develop

Run `cargo run` and `npm --prefix web run dev` in separate terminals. Vite forwards `/api` and `/ws` to port 4747. The dashboard receives snapshots immediately on connection and every two seconds. Active counts working sessions. API equiv. sums known pay-as-you-go values (`est_cost_usd`). An unpriced session shows a dash.

In `/api/sessions` and WebSocket snapshots, `input_tokens` excludes cache reads and writes for both harnesses. Add `cache_read_tokens` and `cache_creation_tokens` to get total input. Cache hit percentage is reads divided by total input across the selected session or the whole fleet. Output is counted separately.

```sh
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
npm --prefix web run build
```
