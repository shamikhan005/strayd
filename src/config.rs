use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug)]
pub struct Config {
    pub claude_projects_dir: PathBuf,
    pub codex_sessions_dir: PathBuf,
    pub antigravity_roots: Vec<PathBuf>,
    pub opencode_db: PathBuf,
    pub gemini_tmp: PathBuf,
    pub cursor_projects_dir: PathBuf,
    pub grok_home: PathBuf,
    pub db_path: PathBuf,
}

fn antigravity_roots(home: &Path, override_dir: Option<PathBuf>) -> Vec<PathBuf> {
    if let Some(dir) = override_dir {
        let brain = dir.join("brain");
        let direct = dir.file_name().is_some_and(|name| name == "brain")
            || dir.read_dir().is_ok_and(|mut entries| {
                entries
                    .any(|entry| entry.is_ok_and(|e| e.path().join(".system_generated").is_dir()))
            });
        return vec![if direct { dir } else { brain }];
    }
    ["antigravity", "antigravity-cli", "antigravity-ide"]
        .map(|name| home.join(".gemini").join(name).join("brain"))
        .into()
}

#[cfg(windows)]
fn opencode_base(home: &Path, get: &impl Fn(&str) -> Option<PathBuf>) -> PathBuf {
    get("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"))
}

#[cfg(unix)]
fn opencode_base(home: &Path, get: &impl Fn(&str) -> Option<PathBuf>) -> PathBuf {
    // OpenCode uses XDG even on macOS.
    get("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"))
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = dirs::home_dir().context("could not locate the home directory")?;
        Self::resolve(&home, dirs::data_dir(), |key| {
            env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
    }

    fn resolve(
        home: &Path,
        data_dir: Option<PathBuf>,
        get: impl Fn(&str) -> Option<PathBuf>,
    ) -> Result<Self> {
        let db_path = get("STRAYD_DB_PATH")
            .or_else(|| data_dir.map(|dir| dir.join("strayd/strayd.db")))
            .context("could not locate the platform data directory, set STRAYD_DB_PATH")?;
        Ok(Self {
            claude_projects_dir: home.join(".claude/projects"),
            codex_sessions_dir: get("CODEX_HOME")
                .unwrap_or_else(|| home.join(".codex"))
                .join("sessions"),
            antigravity_roots: antigravity_roots(home, get("ANTIGRAVITY_HOME")),
            opencode_db: get("OPENCODE_DATA")
                .unwrap_or_else(|| opencode_base(home, &get).join("opencode"))
                .join("opencode.db"),
            gemini_tmp: get("GEMINI_CLI_HOME")
                .unwrap_or_else(|| home.join(".gemini"))
                .join("tmp"),
            cursor_projects_dir: get("CURSOR_HOME")
                .unwrap_or_else(|| home.join(".cursor"))
                .join("projects"),
            grok_home: get("GROK_HOME").unwrap_or_else(|| home.join(".grok")),
            db_path,
        })
    }

    #[cfg(test)]
    pub fn fixture(home: &Path) -> Self {
        Self::resolve(home, Some(home.into()), |_| None).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_home_and_platform_data_dir() -> Result<()> {
        let home = Path::new("home");
        let config = Config::resolve(home, Some("data".into()), |key| {
            matches!(key, "LOCALAPPDATA" | "XDG_DATA_HOME").then(|| "local".into())
        })?;
        assert_eq!(config.claude_projects_dir, home.join(".claude/projects"));
        assert_eq!(config.codex_sessions_dir, home.join(".codex/sessions"));
        assert_eq!(
            config.antigravity_roots,
            [
                home.join(".gemini/antigravity/brain"),
                home.join(".gemini/antigravity-cli/brain"),
                home.join(".gemini/antigravity-ide/brain"),
            ]
        );
        assert_eq!(config.opencode_db, Path::new("local/opencode/opencode.db"));
        assert_eq!(config.gemini_tmp, home.join(".gemini/tmp"));
        assert_eq!(config.cursor_projects_dir, home.join(".cursor/projects"));
        assert_eq!(config.grok_home, home.join(".grok"));
        assert_eq!(config.db_path, Path::new("data/strayd/strayd.db"));
        #[cfg(unix)]
        assert_eq!(
            Config::fixture(home).opencode_db,
            home.join(".local/share/opencode/opencode.db")
        );
        Ok(())
    }

    #[test]
    fn overrides_work_without_a_platform_data_dir() -> Result<()> {
        let config = Config::resolve(Path::new("home"), None, |key| Some(key.into()))?;
        assert_eq!(config.codex_sessions_dir, Path::new("CODEX_HOME/sessions"));
        assert_eq!(
            config.antigravity_roots,
            [Path::new("ANTIGRAVITY_HOME/brain")]
        );
        assert_eq!(config.opencode_db, Path::new("OPENCODE_DATA/opencode.db"));
        assert_eq!(config.gemini_tmp, Path::new("GEMINI_CLI_HOME/tmp"));
        assert_eq!(
            config.cursor_projects_dir,
            Path::new("CURSOR_HOME/projects")
        );
        assert_eq!(config.grok_home, Path::new("GROK_HOME"));
        assert_eq!(config.db_path, Path::new("STRAYD_DB_PATH"));
        Ok(())
    }

    #[test]
    fn antigravity_override_can_point_directly_at_conversations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("id/.system_generated/logs"))?;
        assert_eq!(
            antigravity_roots(Path::new("home"), Some(dir.path().into())),
            [dir.path()]
        );
        Ok(())
    }
}
