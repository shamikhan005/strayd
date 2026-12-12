use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug)]
pub struct Config {
    pub claude_projects_dir: PathBuf,
    pub codex_sessions_dir: PathBuf,
    pub db_path: PathBuf,
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = dirs::home_dir().context("could not locate the home directory")?;
        Self::resolve(
            &home,
            dirs::data_dir(),
            env::var_os("CODEX_HOME").map(PathBuf::from),
            env::var_os("STRAYD_DB_PATH").map(PathBuf::from),
        )
    }

    fn resolve(
        home: &Path,
        data_dir: Option<PathBuf>,
        codex_home: Option<PathBuf>,
        db_path: Option<PathBuf>,
    ) -> Result<Self> {
        let db_path = db_path
            .or_else(|| data_dir.map(|dir| dir.join("strayd").join("strayd.db")))
            .context("could not locate the platform data directory, set STRAYD_DB_PATH")?;

        Ok(Self {
            claude_projects_dir: home.join(".claude").join("projects"),
            codex_sessions_dir: codex_home
                .unwrap_or_else(|| home.join(".codex"))
                .join("sessions"),
            db_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_home_and_platform_data_dir() -> Result<()> {
        let home = Path::new("home");
        let config = Config::resolve(home, Some("data".into()), None, None)?;
        assert_eq!(config.claude_projects_dir, home.join(".claude/projects"));
        assert_eq!(config.codex_sessions_dir, home.join(".codex/sessions"));
        assert_eq!(config.db_path, Path::new("data/strayd/strayd.db"));
        Ok(())
    }

    #[test]
    fn overrides_work_without_a_platform_data_dir() -> Result<()> {
        let config = Config::resolve(
            Path::new("home"),
            None,
            Some("other codex".into()),
            Some("custom.db".into()),
        )?;
        assert_eq!(config.codex_sessions_dir, Path::new("other codex/sessions"));
        assert_eq!(config.db_path, Path::new("custom.db"));
        Ok(())
    }
}
