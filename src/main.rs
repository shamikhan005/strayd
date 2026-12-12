mod config;
pub mod db;

use anyhow::Result;
use tracing_subscriber::EnvFilter;

use config::Config;
use db::Database;

// Reserved scaffold dependencies. Startup needs no async runtime or log parsing.
use {chrono as _, serde as _, serde_json as _, tokio as _};

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .try_init()
        .map_err(anyhow::Error::from_boxed)?;

    run(Config::load()?)
}

fn run(config: Config) -> Result<()> {
    let _db = Database::open(&config.db_path)?;
    for dir in [&config.claude_projects_dir, &config.codex_sessions_dir] {
        if !dir.is_dir() {
            tracing::warn!(path = %dir.display(), "Log directory unavailable, continuing");
        }
    }
    println!("Claude projects: {}", config.claude_projects_dir.display());
    println!("Codex sessions: {}", config.codex_sessions_dir.display());
    println!("SQLite database: {}", config.db_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_creates_only_the_database_when_logs_are_missing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        run(Config {
            claude_projects_dir: root.join("projects"),
            codex_sessions_dir: root.join("sessions"),
            db_path: root.join("data/strayd.db"),
        })?;
        assert!(root.join("data/strayd.db").is_file());
        assert!(!root.join("projects").exists());
        assert!(!root.join("sessions").exists());
        Ok(())
    }
}
