mod config;
mod db;
mod ingest;

use anyhow::Result;
use std::io;
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use config::Config;
use db::Database;
use ingest::{RawLogLine, Tailer};

// Reserved for the JSON parsing stage.
use {serde as _, serde_json as _};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .try_init()
        .map_err(anyhow::Error::from_boxed)?;

    run(Config::load()?, tokio::signal::ctrl_c()).await
}

async fn run(
    config: Config,
    shutdown: impl Future<Output = io::Result<()>> + Send + 'static,
) -> Result<()> {
    let db = Database::open(&config.db_path)?;
    let (tx, mut rx) = mpsc::channel::<RawLogLine>(32);
    let consumer = tokio::spawn(async move {
        tokio::pin!(shutdown);
        let result = loop {
            tokio::select! {
                signal = &mut shutdown => break signal,
                line = rx.recv() => match line {
                    Some(line) => log_line(line),
                    None => return Ok(()),
                },
            }
        };
        // Reject new sends and drain everything the tailer has already accepted.
        rx.close();
        while let Some(line) = rx.recv().await {
            log_line(line);
        }
        result
    });
    println!("Claude projects: {}", config.claude_projects_dir.display());
    println!("Codex sessions: {}", config.codex_sessions_dir.display());
    println!("SQLite database: {}", config.db_path.display());
    let worker = tokio::task::spawn_blocking(move || Tailer::new(db, tx).run(&config));
    let (ingest, stop) = tokio::join!(worker, consumer);
    stop??;
    ingest?
}

fn log_line(line: RawLogLine) {
    tracing::info!(
        harness = %line.harness,
        file = %line.path.file_name().unwrap_or_default().to_string_lossy(),
        bytes = line.line.len(),
        "Received log line"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
