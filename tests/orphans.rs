use std::process::Command;

use anyhow::Result;
use rusqlite::Connection;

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
