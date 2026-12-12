use std::process::Command;

use anyhow::Result;
use rusqlite::Connection;
use sysinfo::{Pid, ProcessesToUpdate, System};

#[test]
fn reap_cli_requires_both_values_and_rechecks_the_target() -> Result<()> {
    if std::env::var_os("STRAYD_CLI_TEST_CHILD").is_some() {
        std::thread::sleep(std::time::Duration::from_secs(15));
        return Ok(());
    }
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "reap_cli_requires_both_values_and_rechecks_the_target",
        ])
        .env("STRAYD_CLI_TEST_CHILD", "1")
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let pid = child.id();
    let mut sys = System::new()?;
    let key = Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[key]), true);
    let start = sys.process(key).unwrap().start_time();
    assert_ne!(start, 0);
    let mut command = Command::new(env!("CARGO_BIN_EXE_strayd"));
    command.arg("--reap").arg(pid.to_string());
    assert!(!command.output()?.status.success());
    let reap = |time: u64| -> Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_strayd"))
            .arg("--reap")
            .arg(pid.to_string())
            .arg("--start-time")
            .arg(time.to_string())
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    assert_eq!(reap(start + 1)?, "SkippedMismatch");
    assert!(child.try_wait()?.is_none());
    assert_eq!(reap(start)?, "Terminated");
    assert!(!child.wait()?.success());
    assert_eq!(reap(start)?, "NotFound");
    Ok(())
}

#[test]
fn one_shot_prints_the_synced_snapshot_and_prunes_old_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("strayd.db");
    let db = Connection::open(&path)?;
    db.execute_batch(include_str!("../src/db/schema.sql"))?;
    db.execute(
        "INSERT INTO orphan_processes(pid,start_time_sec,name,cmdline,memory_bytes,cpu_pct,
                                      reason,first_seen_at,last_seen_at)
         VALUES (0,0,'stale','stale',0,0,'stale','old','old')",
        [],
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_strayd"))
        .arg("--orphans")
        .env("STRAYD_DB_PATH", &path)
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let mut table = stdout.lines();
    assert_eq!(
        table
            .next()
            .unwrap()
            .split('|')
            .map(str::trim)
            .collect::<Vec<_>>(),
        [
            "PID",
            "StartTime",
            "Name",
            "RAM MB",
            "Ports",
            "Reason",
            "Repo/CWD"
        ]
    );

    let mut stmt =
        db.prepare("SELECT pid,start_time_sec FROM orphan_processes ORDER BY pid,start_time_sec")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let pid: u32 = row.get(0)?;
        let start: u64 = row.get(1)?;
        assert_ne!(pid, 0);
        assert_ne!(start, 0);
        let mut columns = table.next().unwrap().split('|').map(str::trim);
        assert_eq!(columns.next().unwrap().parse::<u32>()?, pid);
        assert_eq!(columns.next().unwrap().parse::<u64>()?, start);
    }
    assert!(table.next().is_none());
    Ok(())
}
