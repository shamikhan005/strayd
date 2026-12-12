# strayd

A local-only, single-binary coding-agent supervisor for Claude Code and OpenAI Codex on Windows, Linux, and macOS.

- **Watch the fleet.** See which sessions are working, idle, waiting on approval, or repeating tool failures. Get desktop alerts when a session gets stuck.
- **Free a port.** Inspect orphaned agents, MCP servers, and dev servers with their listening TCP ports, working directories, and RAM usage. Review and reap individual native processes.
- **Track usage.** See input, output, and cache tokens deduplicated by `message_id`. API-equivalent cost estimates use pay-as-you-go rates. Subscription charges are separate.
- **Resume work.** Search transcripts offline with SQLite FTS5. Copy a Markdown handoff with session context, recent commits, working tree changes, and diff stats.

## Quickstart

Download the [release archive](https://github.com/shamikhan005/strayd/releases/latest) for Windows x64, Linux x64 (glibc), or macOS (Apple silicon or Intel). Verify the archive against `SHA256SUMS.txt`, extract it, and put `strayd` or `strayd.exe` on your `PATH`.

```sh
strayd
```

Open [127.0.0.1:4747](http://127.0.0.1:4747). Leave the terminal running. Press Ctrl+C to stop. The dashboard and SQLite are embedded. Git is optional for handoffs.

macOS v0.1 binaries are unsigned. If macOS blocks a download you have verified and trust, run `xattr -d com.apple.quarantine ./strayd` in the extracted directory.

## CLI

| Command | Behavior |
| --- | --- |
| `strayd` | Follow session logs, scan processes every 5 seconds, and serve the dashboard. |
| `strayd --summary` | Refresh session data, print status and usage, then exit. |
| `strayd --orphans` | Scan once and print PID, start time, memory, ports, reason, and location. |
| `strayd --reap <pid> --start-time <sec>` | Recheck and terminate one native process. Copy both numbers from the same `--orphans` row. |
| `strayd --wsl` | Include WSL processes on Windows. Also works with `--orphans`. |
| `strayd --port 5757` | Set the dashboard port. Overrides `STRAYD_PORT`. |
| `strayd --no-web` | Run without the HTTP listener. |
| `strayd --no-notify` | Disable desktop alerts. |

**WSL2 is opt-in.** On Windows, `--wsl` queries the first running distro with a two-second timeout. Matching children of PID 1 appear as `wsl_ppid_1` with read-only port information from `ss` or `/proc/net/tcp`. A dash in StartTime means the process cannot be reaped from Windows. Native scans continue if WSL is unavailable.

## Privacy and footprint

- **100% local.** SQLite uses WAL mode in the platform data directory under `strayd/strayd.db`. Set `STRAYD_DB_PATH` to change it. Zero telemetry uploads or cloud calls.
- **Inputs.** strayd reads `~/.claude/projects` and `~/.codex/sessions`. Set `CODEX_HOME` to change the Codex home directory.
- **Loopback only.** The dashboard binds to `127.0.0.1`. Its API exposes transcripts, command lines, and process controls. Keep it off public proxies and tunnels.
- **Kill guard.** strayd verifies `(pid, start_time_sec)` before signaling a process. A mismatch or missing value skips termination. Reaping is always manual.
- **Idle RAM.** Typically ~12–17 MB for the release binary. Usage varies with the host and workload.

## Build from source

Use stable Rust, a native C toolchain, and Node.js 22 with npm. Run from the repository root.

```sh
npm --prefix web ci
npm --prefix web run build
cargo build --release
```

Copy just `target/release/strayd` (Windows `target\release\strayd.exe`). Rebuild the dashboard before compiling after any frontend changes.
