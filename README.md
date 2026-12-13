# strayd

strayd monitors **six harnesses** in one local dashboard. It supports Claude Code, OpenAI Codex, Google Antigravity, OpenCode, Gemini CLI, and Cursor / Grok Build. It runs as a single binary on Windows, Linux, and macOS.

- **Watch the fleet.** See which sessions are working, idle, waiting on approval, or repeating tool failures. Get desktop alerts when a session gets stuck.
- **Free a port.** Inspect orphaned agents, MCP servers, and dev servers with their listening TCP ports, working directories, and RAM usage. Review and reap individual native processes.
- **Track usage.** Compare input, output, and cache tokens deduplicated by `message_id`. API estimates use pay-as-you-go rates and exclude subscriptions.
- **Resume work.** Search transcripts offline with SQLite FTS5. Copy a Markdown handoff with session context, recent commits, working tree changes, and diff stats.

## Quickstart

Download the [release archive](https://github.com/shamikhan005/strayd/releases/latest) for Windows x64, Linux x64 (glibc), or macOS (Apple silicon or Intel). Verify the archive against `SHA256SUMS.txt`, extract it, and put `strayd` or `strayd.exe` on your `PATH`.

```sh
strayd
```

Open [127.0.0.1:4747](http://127.0.0.1:4747). Leave the terminal running. Press Ctrl+C to stop. The dashboard and SQLite are embedded. Git is optional for handoffs.

macOS v0.1 binaries are unsigned. If macOS blocks a download you have verified and trust, run `xattr -d com.apple.quarantine ./strayd` in the extracted directory.

## Supported Harnesses

| Harness | Fleet Status | FTS5 Search | Git Handoffs | Token/API-equiv. | Orphan/Port Reaping |
| --- | --- | --- | --- | --- | --- |
| Claude Code | Yes | Yes | Yes | Yes | Yes |
| OpenAI Codex | Yes | Yes | Yes | Yes | Yes |
| Antigravity (Desktop / IDE and `agy` CLI) · [Brain paths and `ANTIGRAVITY_HOME`](#inputs) | Yes | Yes | With workspace | When logged | Orphaned child processes |
| OpenCode | Yes | Yes | Yes | Yes | Yes |
| Gemini CLI | Yes | Yes | Yes | Yes | Yes |
| Cursor / Grok Build | Yes | Yes | Yes | When logged | Yes |

The dashboard and `strayd --summary` show `-` for missing token counts. The dashboard excludes those sessions from the cache hit rate. API equivalents use OpenCode's reported cost when available or a known model rate. Git details require a local checkout. Reaping targets verified native processes.

## Inputs

| Harness | Default local input | With an override |
| --- | --- | --- |
| Claude Code | `~/.claude/projects/**/*.jsonl` | — |
| OpenAI Codex | `~/.codex/sessions/**/*.jsonl` | `$CODEX_HOME/sessions/**/*.jsonl` |
| Antigravity | Desktop / IDE `~/.gemini/antigravity/brain`, CLI `~/.gemini/antigravity-cli/brain`, legacy IDE `~/.gemini/antigravity-ide/brain` | `$ANTIGRAVITY_HOME/brain` or `$ANTIGRAVITY_HOME` if it contains conversation directories |
| OpenCode | Linux/macOS `~/.local/share/opencode/opencode.db` or Windows `%LOCALAPPDATA%\opencode\opencode.db` | `$OPENCODE_DATA/opencode.db` |
| Gemini CLI | `~/.gemini/tmp/<project>/chats/session-*.{jsonl,json}` | `$GEMINI_CLI_HOME/tmp/<project>/chats/session-*.{jsonl,json}` |
| Cursor / Grok Build | `~/.cursor/projects/<project>/agent-transcripts/**/*.jsonl` and `~/.grok/**/*.jsonl` | `$CURSOR_HOME/projects/<project>/agent-transcripts/**/*.jsonl` and `$GROK_HOME/**/*.jsonl` |

On Linux and macOS, `XDG_DATA_HOME` replaces `~/.local/share` unless `OPENCODE_DATA` is set. strayd opens OpenCode's database read-only. Gemini CLI's optional `projects.json` in its home directory maps project IDs to local paths.

**Antigravity** uses `<brain>/<conversation_id>/.system_generated/logs/transcript_full.jsonl`. On Windows the default Desktop root is `%USERPROFILE%\.gemini\antigravity\brain`. strayd reads `transcript.jsonl` only when no full transcript exists for that conversation. It skips `conversations/*.db` and keeps thinking text out of search.

Workspace paths come from the transcript, the sibling `cache/last_conversations.json`, or `~/.gemini/config/projects/*.json`. Sessions without a workspace display as `antigravity:<short-id>`. Usage is counted once per conversation and `step_index`. If a step reports only a token total, strayd counts it as input for the cost estimate.

**Grok Build** stores updates in `~/.grok/sessions/<url-encoded-cwd>/<session-id>/updates.jsonl`. When a row omits the working directory, strayd decodes the directory name and looks for the nearest local Git checkout.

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

- **Local storage.** SQLite uses WAL mode in the platform data directory under `strayd/strayd.db`. Set `STRAYD_DB_PATH` to change it. strayd makes no cloud calls.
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

## License

strayd is licensed under the [Apache License, Version 2.0](LICENSE).
