mod config;
mod db;
mod git;
mod ingest;
mod notify;
mod proc;
mod server;

use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use config::Config;
use db::{Database, OrphanRecord, SessionSummary};
use ingest::Tailer;
use notify::{Alerts, Desktop};
use proc::Scanner;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .try_init()
        .map_err(anyhow::Error::from_boxed)?;

    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let notify = !args.iter().any(|arg| arg == "--no-notify");
    let mut args = args
        .iter()
        .filter(|arg| *arg != "--no-notify")
        .map(|arg| arg.to_str().context("invalid argument"))
        .collect::<Result<Vec<_>>>()?;
    let no_web = args.contains(&"--no-web");
    let wsl = args.contains(&"--wsl");
    args.retain(|arg| !matches!(*arg, "--no-web" | "--wsl"));
    let mut port = None;
    if let Some(i) = args.iter().position(|arg| *arg == "--port") {
        port = Some(
            args.get(i + 1)
                .context("missing --port value")?
                .parse::<u16>()
                .context("invalid --port")?,
        );
        args.drain(i..=i + 1);
    }
    if wsl && !matches!(args.as_slice(), [] | ["--orphans"]) {
        anyhow::bail!("--wsl is read-only and only available for daemon or --orphans scans");
    }
    match args.as_slice() {
        ["--reap", pid, "--start-time", start] => {
            let pid = pid.parse().context("invalid PID")?;
            let start = start.parse().context("invalid start time in seconds")?;
            let outcome = proc::reaper::reap_process(&mut sysinfo::System::new()?, pid, start)?;
            writeln!(io::stdout().lock(), "{outcome:?}")?;
            Ok(())
        }
        ["--orphans"] => {
            let db = Database::open(&Config::load()?.db_path)?;
            let (_, db) = scan_orphans(Scanner::new(wsl)?, db, false).await?;
            print_orphans(&mut io::stdout().lock(), &db.list_orphan_processes()?)
        }
        ["--summary"] => {
            let config = Config::load()?;
            let tailer = Tailer::new(Database::open(&config.db_path)?, Arc::default());
            print_summary(&mut io::stdout().lock(), &tailer.summary(&config)?)
        }
        [] => {
            let alerts = if notify {
                Alerts::new(Desktop)
            } else {
                Alerts::default()
            };
            let web_port = if no_web {
                None
            } else if port.is_some() {
                port
            } else {
                Some(
                    std::env::var("STRAYD_PORT")
                        .map_or(Ok(4747), |s| s.parse())
                        .context("invalid STRAYD_PORT")?,
                )
            };
            run(
                Config::load()?,
                alerts,
                web_port,
                wsl,
                tokio::signal::ctrl_c(),
            )
            .await
        }
        _ => anyhow::bail!(
            "Usage: strayd [--no-notify] [--no-web | --port <u16>] [--wsl] [--summary | --orphans | --reap <pid> --start-time <sec>]"
        ),
    }
}

async fn scan_orphans(
    mut scanner: Scanner,
    db: Database,
    live: bool,
) -> Result<(Scanner, Database)> {
    let mut snapshot = scanner.scan_guests().await;
    tokio::task::spawn_blocking(move || {
        let result = scanner
            .scan_native(&mut snapshot)
            .and_then(|()| sync_orphans(&db, &snapshot, live));
        if live {
            if let Err(error) = result {
                tracing::warn!(%error, "Orphan scan failed");
            }
        } else {
            result?;
        }
        Ok((scanner, db))
    })
    .await?
}

fn sync_orphans(db: &Database, snapshot: &[proc::OrphanCandidate], live: bool) -> Result<()> {
    let new = db.sync_orphan_processes(snapshot, &chrono::Utc::now().to_rfc3339())?;
    if live {
        for p in new {
            tracing::info!(pid = p.pid, start_time_sec = p.start_time_sec, reason = %p.reason, "New orphan process");
        }
    }
    Ok(())
}

fn clipped(value: &str, max: usize, keep_end: bool) -> String {
    let value = value.replace(char::is_control, " ");
    if value.width() <= max {
        return value;
    }
    let dots = ".".repeat(max.min(3));
    let mut remaining = max - dots.len();
    let fits = |c: &char| {
        let width = c.width().unwrap_or_default();
        if width > remaining {
            return false;
        }
        remaining -= width;
        true
    };
    if keep_end {
        let tail = value.chars().rev().take_while(fits).collect::<Vec<_>>();
        format!("{dots}{}", tail.into_iter().rev().collect::<String>())
    } else {
        format!(
            "{}{dots}",
            value.chars().take_while(fits).collect::<String>()
        )
    }
}

fn print_orphans(out: &mut impl io::Write, rows: &[OrphanRecord]) -> Result<()> {
    let mut table = vec![
        [
            "PID",
            "StartTime",
            "Name",
            "RAM MB",
            "Ports",
            "Reason",
            "Repo/CWD",
        ]
        .map(String::from),
    ];
    for row in rows {
        let p = &row.process;
        let location = p.repo_root.as_deref().or(p.cwd.as_deref()).unwrap_or("-");
        let ports = p
            .bound_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        table.push([
            p.pid.to_string(),
            if p.start_time_sec == 0 {
                "-".into()
            } else {
                p.start_time_sec.to_string()
            },
            clipped(&p.name, 32, false),
            format!("{:.1}", p.memory_bytes as f64 / 1_048_576.),
            if ports.is_empty() { "-".into() } else { ports },
            p.reason.clone(),
            clipped(location, 60, true),
        ]);
    }
    let mut widths = [0; 7];
    for row in &table {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    for row in table {
        for (i, cell) in row.iter().enumerate() {
            let pad = widths[i] - cell.width();
            match i {
                6 => writeln!(out, "{cell}")?,
                3 => write!(out, "{:pad$}{cell} | ", "")?,
                _ => write!(out, "{cell}{:pad$} | ", "")?,
            }
        }
    }
    Ok(())
}

fn print_summary(out: &mut impl io::Write, rows: &[SessionSummary]) -> Result<()> {
    writeln!(
        out,
        "{:<11} {:<10} {:<8} {:<34} {:<24} {:>12} {:>12}",
        "Harness", "Session", "Status", "Repo/cwd", "Model", "Tokens", "API equiv."
    )?;
    for row in rows {
        let location = clipped(&row.location, 34, true);
        let session = row
            .session_id
            .strip_prefix("antigravity:")
            .unwrap_or(&row.session_id);
        let tokens = if row.total_tokens > 0 {
            row.total_tokens.to_string()
        } else {
            "-".into()
        };
        let cost = if !row.priced {
            "-".into()
        } else {
            format!("${:.6}", row.est_cost_usd)
        };
        writeln!(
            out,
            "{:<11} {:<10.10} {:<8} {}{:pad$} {:<24.24} {:>12} {:>12}",
            row.harness,
            session.replace(char::is_control, " "),
            row.status,
            location,
            "",
            row.model.replace(char::is_control, " "),
            tokens,
            cost,
            pad = 34 - location.width()
        )?;
    }
    writeln!(
        out,
        "\nEstimated pay-as-you-go API value — flat-rate subscriptions billed separately."
    )?;
    Ok(())
}

async fn scan_loop(mut scanner: Scanner, mut db: Database) -> Result<()> {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        (scanner, db) = scan_orphans(scanner, db, true).await?;
    }
}

async fn run(
    config: Config,
    alerts: Alerts,
    web_port: Option<u16>,
    wsl: bool,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let tailer =
        Tailer::new(Database::open(&config.db_path)?, Arc::clone(&stop)).with_alerts(alerts);
    let db = Database::open(&config.db_path)?;
    let scanner = Scanner::new(wsl)?;
    let web = if let Some(port) = web_port {
        Some(server::bind(port, Database::open(&config.db_path)?).await?)
    } else {
        None
    };
    let serve = async move {
        match web {
            Some(server) => server.await,
            None => std::future::pending().await,
        }
    };
    // Poll the server and shutdown independently, including during a WSL timeout.
    let mut worker = tokio::task::spawn_blocking(move || tailer.run(&config));
    let result = tokio::select! {
        biased;
        result = &mut worker => return result?,
        result = serve => result.map_err(anyhow::Error::from),
        signal = shutdown => signal.map_err(anyhow::Error::from),
        result = scan_loop(scanner, db) => result,
    };
    stop.store(true, Ordering::Release);
    worker.await??;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphan_table_aligns_wide_names_and_keeps_the_path_suffix() -> Result<()> {
        let row = OrphanRecord {
            process: proc::OrphanCandidate {
                pid: 42,
                start_time_sec: 1234567890,
                name: "工具".repeat(18),
                cmdline: String::new(),
                cwd: None,
                repo_root: Some(format!("{}/my-repo", "path/".repeat(20))),
                bound_ports: vec![12345, 12346, 12347],
                memory_bytes: 1_048_576,
                cpu_pct: 0.,
                reason: "reused_ancestor_pid".into(),
            },
            first_seen_at: String::new(),
            last_seen_at: String::new(),
        };
        let mut output = Vec::new();
        print_orphans(&mut output, &[row])?;
        let output = String::from_utf8(output)?;
        let mut lines = output.lines();
        let header = lines.next().unwrap();
        let row = lines.next().unwrap();
        for (a, b) in header.split('|').zip(row.split('|')).take(6) {
            assert_eq!(a.width(), b.width());
        }
        assert!(row.ends_with("my-repo"));
        assert_eq!(row.matches("...").count(), 2);
        Ok(())
    }

    #[test]
    fn summary_scans_then_prints_one_compact_row_per_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = Config {
            claude_projects_dir: temp.path().join("claude"),
            codex_sessions_dir: temp.path().join("codex"),
            db_path: temp.path().join("test.db"),
            ..Config::fixture(temp.path())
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
        let (rows, caption) = table.split_once("\n\n").unwrap();
        assert_eq!(rows.lines().count(), 2);
        assert!(rows.trim_end().ends_with('-'));
        assert!(rows.contains("API equiv."));
        assert!(caption.contains("flat-rate subscriptions billed separately."));
        assert!(table.contains("..."));
        assert!(rows.is_ascii());
        for value in ["claude", "project", "unknown", "981", "Status", "idle"] {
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
                ..Config::fixture(root)
            },
            Alerts::default(),
            Some(0),
            false,
            async { Ok(()) },
        )
        .await?;
        assert!(root.join("data/strayd.db").is_file());
        assert!(!root.join("projects").exists());
        assert!(!root.join("sessions").exists());
        Ok(())
    }
}
