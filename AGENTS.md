# strayd

These rules are non-negotiable.

- Ship a single binary named `strayd`. Keep idle RAM usage under 25 MB. Use embedded SQLite only. Never require Docker, Postgres, or any external database.
- Keep all data local. Never upload logs, transcripts, or metadata to the cloud.
- Never panic on unknown JSONL fields or missing log directories. Log the issue with `tracing` and continue.
- Always deduplicate token usage by `message_id`.
- Before killing a process, verify that both values in `(pid, start_time_sec)` still match. Skip the kill if either value differs or cannot be verified.
- Isolate OS-specific logic in modules guarded by `#[cfg(windows)]` or `#[cfg(unix)]`.
- Include unit tests in every new module and make them runnable with `cargo test`.
