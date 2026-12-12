use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result};
use strayd::reaper::{ReapOutcome, reap_process, start_time_sec};
use sysinfo::System;

#[test]
fn benign_child() {
    if std::env::var_os("STRAYD_ORPHAN_FIXTURE").is_some() {
        println!("ready");
        std::io::stdout().flush().unwrap();
        // Exit on our own if the parent test fails before reaping.
        std::thread::sleep(Duration::from_secs(15));
    }
}

#[test]
fn only_the_inspected_process_identity_can_be_reaped() -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", "benign_child", "--nocapture", "--quiet"])
        .env("STRAYD_ORPHAN_FIXTURE", "1")
        .stdout(Stdio::piped())
        .spawn()?;
    let output = BufReader::new(child.stdout.take().context("missing child stdout")?);
    assert!(
        output
            .lines()
            .any(|line| line.is_ok_and(|s| s.ends_with("ready")))
    );

    let pid = child.id();
    let mut sys = System::new()?;
    let start = start_time_sec(&mut sys, pid).context("child identity unavailable")?;
    assert_eq!(
        reap_process(&mut sys, pid, start + 1)?,
        ReapOutcome::SkippedMismatch
    );
    assert!(child.try_wait()?.is_none());
    assert_eq!(start_time_sec(&mut sys, pid), Some(start));

    assert_eq!(reap_process(&mut sys, pid, start)?, ReapOutcome::Terminated);
    assert!(!child.wait()?.success());
    assert_eq!(start_time_sec(&mut sys, pid), None);
    Ok(())
}
