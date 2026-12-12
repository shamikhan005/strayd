use std::{fmt::Write, process::Stdio, time::Duration};

use serde::Serialize;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{db::SessionSummary, ingest::parser::local_absolute, proc::reaper};

#[derive(Serialize)]
pub struct Handoff {
    pub markdown: String,
    pub git_status: String,
    pub commits: String,
    pub diff_stat: String,
    pub unavailable: Vec<&'static str>,
}

async fn git(dir: &str, args: &[&str]) -> Option<String> {
    if !local_absolute(dir) || dir.starts_with("//") {
        return None;
    }
    // Use -C rather than changing the daemon's working directory or searching
    // for an executable inside the session repo. Never prompt or fetch objects.
    let mut child = Command::new("git")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "color.ui=false",
            "-c",
            "log.showSignature=false",
            "-C",
            dir,
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let pid = child.id()?;
    let start = sysinfo::System::new()
        .ok()
        .and_then(|mut sys| reaper::start_time_sec(&mut sys, pid));
    let mut bytes = Vec::new();
    let stdout = child.stdout.take()?;
    let run = async {
        stdout.take(64 * 1024).read_to_end(&mut bytes).await?;
        child.wait().await
    };
    match timeout(Duration::from_secs(2), run).await {
        Ok(Ok(status)) if status.success() || bytes.len() == 64 * 1024 => {
            let output = String::from_utf8_lossy(&bytes);
            let mut lines = output.lines().take(40).collect::<Vec<_>>().join("\n");
            if output.lines().count() > 40 || bytes.len() == 64 * 1024 {
                lines.push_str("\n... (truncated)");
            }
            Some(lines)
        }
        Err(_) => {
            tracing::warn!(pid, "Git handoff command timed out");
            if let Some(start) = start
                && child.id() == Some(pid)
            {
                let _ = tokio::task::spawn_blocking(move || {
                    reaper::reap_process(&mut sysinfo::System::new()?, pid, start)
                })
                .await;
            }
            None
        }
        _ => None,
    }
}

pub async fn handoff(session: SessionSummary) -> Handoff {
    let dir = &session.location;
    let history = async {
        let start = chrono::DateTime::parse_from_rfc3339(&session.started_at).ok()?;
        git(
            dir,
            &[
                "log",
                &format!("--since={}", start.to_rfc3339()),
                "--oneline",
                "-n",
                "20",
            ],
        )
        .await
    };
    let (status, commits, diff) = tokio::join!(
        git(dir, &["status", "--short", "--ignore-submodules=all"]),
        history,
        git(
            dir,
            &[
                "diff",
                "--stat",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all"
            ]
        )
    );
    let cost = if session.priced {
        format!("${:.6}", session.est_cost_usd)
    } else {
        "-".into()
    };
    let mut markdown = format!(
        "# Session handoff\n\n- Session: {} ({})\n- Model: {}\n- Repo: {}\n- Branch: {}\n- Started: {}\n- Status: {}\n- Tokens: {}\n- API equiv.: {}\n",
        session.session_id,
        session.harness,
        session.model,
        dir,
        session.git_branch.as_deref().unwrap_or("-"),
        session.started_at,
        session.status,
        session.total_tokens,
        cost
    );
    let mut unavailable = Vec::new();
    for (key, heading, data, empty) in [
        (
            "commits",
            "Recent commits since start",
            &commits,
            "No commits",
        ),
        ("git_status", "Working tree", &status, "Clean"),
        ("diff_stat", "Unstaged diff", &diff, "No changes"),
    ] {
        let _ = writeln!(markdown, "\n## {heading}\n");
        match data.as_deref() {
            None => {
                unavailable.push(key);
                markdown.push_str("Unavailable\n");
            }
            Some("") => {
                let _ = writeln!(markdown, "{empty}");
            }
            Some(text) => {
                for line in text.lines() {
                    let _ = writeln!(markdown, "    {line}");
                }
            }
        }
    }
    Handoff {
        markdown,
        unavailable,
        git_status: status.unwrap_or_default(),
        commits: commits.unwrap_or_default(),
        diff_stat: diff.unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_or_relative_repos_never_use_daemon_checkout() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for path in ["", ".", dir.path().to_str().unwrap()] {
            assert!(git(path, &["status", "--short"]).await.is_none());
        }
        Ok(())
    }
}
