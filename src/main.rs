mod config;
mod db;
mod ingest;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use tracing_subscriber::EnvFilter;

use config::Config;
use db::{Database, SessionSummary};
use ingest::Tailer;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .try_init()
        .map_err(anyhow::Error::from_boxed)?;

    let config = Config::load()?;
    if std::env::args().skip(1).any(|arg| arg == "--summary") {
        let tailer = Tailer::new(Database::open(&config.db_path)?, Arc::default());
        return print_summary(&mut io::stdout().lock(), &tailer.summary(&config)?);
    }
    run(config, tokio::signal::ctrl_c()).await
}

fn print_summary(out: &mut impl io::Write, rows: &[SessionSummary]) -> Result<()> {
    writeln!(
        out,
        "{:<8} {:<10} {:<34} {:<24} {:>12} {:>12}",
        "Harness", "Session", "Repo/cwd", "Model", "Tokens", "Est USD"
    )?;
    for row in rows {
        let mut location = row.location.replace(char::is_control, " ");
        if let Some((start, _)) = location.char_indices().rev().nth(32)
            && location[..start].chars().count() > 1
        {
            location.replace_range(..start, "…");
        }
        writeln!(
            out,
            "{:<8} {:<10.10} {:<34.34} {:<24.24} {:>12} {:>12.6}",
            row.harness,
            row.session_id.replace(char::is_control, " "),
            location,
            row.model.replace(char::is_control, " "),
            row.total_tokens,
            row.est_cost_usd
        )?;
    }
    Ok(())
}

async fn run(config: Config, shutdown: impl Future<Output = io::Result<()>>) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let tailer = Tailer::new(Database::open(&config.db_path)?, Arc::clone(&stop));
    let mut worker = tokio::task::spawn_blocking(move || tailer.run(&config));
    tokio::select! {
        result = &mut worker => result?,
        signal = shutdown => {
            stop.store(true, Ordering::Release);
            worker.await??;
            signal?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_scans_then_prints_one_compact_row_per_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = Config {
            claude_projects_dir: temp.path().join("claude"),
            codex_sessions_dir: temp.path().join("codex"),
            db_path: temp.path().join("test.db"),
        };
        std::fs::create_dir(&config.claude_projects_dir)?;
        std::fs::write(
            config.claude_projects_dir.join("example.jsonl"),
            concat!(
                r#"{"type":"assistant","sessionId":"demo","cwd":"a/very/long/directory/with/a/recognizable/project","message":{"id":"m","model":"unknown","usage":{"input_tokens":981}}}"#,
                "\n"
            ),
        )?;
        let tailer = Tailer::new(Database::open(&config.db_path)?, Arc::default());
        let mut buf = Vec::new();
        print_summary(&mut buf, &tailer.summary(&config)?)?;
        let table = String::from_utf8(buf)?;
        assert_eq!(table.lines().count(), 2);
        for value in ["claude", "project", "unknown", "981", "0.000000"] {
            assert!(table.contains(value));
        }
        Ok(())
    }

    #[tokio::test]
    async fn startup_creates_only_the_database_when_logs_are_missing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        run(
            Config {
                claude_projects_dir: root.join("projects"),
                codex_sessions_dir: root.join("sessions"),
                db_path: root.join("data/strayd.db"),
            },
            async { Ok(()) },
        )
        .await?;
        assert!(root.join("data/strayd.db").is_file());
        assert!(!root.join("projects").exists());
        assert!(!root.join("sessions").exists());
        Ok(())
    }
}
