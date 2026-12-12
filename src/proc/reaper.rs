use anyhow::Result;
use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

#[derive(Debug, PartialEq, Eq)]
pub enum ReapOutcome {
    Terminated,
    SkippedMismatch,
    NotFound,
}

pub fn is_live(process: &Process) -> bool {
    !matches!(
        process.status(),
        ProcessStatus::Zombie | ProcessStatus::Dead
    )
}

fn refresh(sys: &mut System, pid: Pid) -> Option<&Process> {
    let count = sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    if count != 1 {
        return None;
    }
    sys.process(pid).filter(|p| p.pid() == pid && is_live(p))
}

pub fn start_time_sec(sys: &mut System, pid: u32) -> Option<u64> {
    refresh(sys, Pid::from_u32(pid))
        .map(Process::start_time)
        .filter(|time| *time != 0)
}

pub fn reap_process(
    sys: &mut System,
    pid: u32,
    expected_start_time_sec: u64,
) -> Result<ReapOutcome> {
    // Reject special PIDs, signed PID overflow and unavailable timestamps.
    if !(2..=i32::MAX as u32).contains(&pid) || expected_start_time_sec == 0 {
        return Ok(ReapOutcome::SkippedMismatch);
    }
    let pid = Pid::from_u32(pid);
    let Some(process) = refresh(sys, pid) else {
        return Ok(ReapOutcome::NotFound);
    };
    if process.start_time() != expected_start_time_sec {
        return Ok(ReapOutcome::SkippedMismatch);
    }
    platform::signal(process)?;
    #[cfg(windows)]
    return Ok(ReapOutcome::Terminated);
    #[cfg(unix)]
    platform::wait(sys, pid, expected_start_time_sec)
}

#[cfg(windows)]
mod platform {
    use super::*;

    pub(super) fn signal(process: &Process) -> Result<()> {
        anyhow::ensure!(process.kill(), "failed to terminate PID {}", process.pid());
        Ok(())
    }

    #[test]
    fn verified_single_process_termination() -> Result<()> {
        super::tests::check_child().map(|_| ())
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::time::{Duration, Instant};
    use sysinfo::Signal;

    pub(super) fn signal(process: &Process) -> Result<()> {
        anyhow::ensure!(
            process.kill_with(Signal::Term) == Some(true),
            "SIGTERM failed for PID {}",
            process.pid()
        );
        Ok(())
    }

    pub(super) fn wait(sys: &mut System, pid: Pid, start: u64) -> Result<ReapOutcome> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
            let Some(process) = refresh(sys, pid) else {
                return Ok(ReapOutcome::Terminated);
            };
            if process.start_time() != start {
                return Ok(ReapOutcome::SkippedMismatch);
            }
            if Instant::now() >= deadline {
                anyhow::ensure!(
                    process.kill_with(Signal::Kill) == Some(true),
                    "SIGKILL failed for PID {pid}"
                );
                return Ok(ReapOutcome::Terminated);
            }
        }
    }

    #[test]
    fn verified_graceful_termination() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(super::tests::check_child()?.signal(), Some(15));
        Ok(())
    }

    #[test]
    fn escalates_only_after_the_grace_period() -> Result<()> {
        use std::io::Read;
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};

        // Wait for the child to install its handler before sending SIGTERM.
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; printf x; exec sleep 10"])
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdout.take().unwrap().read_exact(&mut [0])?;
        let mut sys = System::new()?;
        let pid = child.id();
        let start = refresh(&mut sys, Pid::from_u32(pid)).unwrap().start_time();
        let before = Instant::now();
        assert_eq!(reap_process(&mut sys, pid, start)?, ReapOutcome::Terminated);
        assert!(before.elapsed() >= Duration::from_secs(3));
        assert_eq!(child.wait()?.signal(), Some(9));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, ExitStatus, Stdio};

    #[test]
    fn sleeper() {
        if std::env::var_os("STRAYD_TEST_SLEEPER").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    }

    pub(super) fn check_child() -> Result<ExitStatus> {
        let mut sys = System::new()?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", "reaper::tests::sleeper"])
            .env("STRAYD_TEST_SLEEPER", "1")
            .stdout(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let start = refresh(&mut sys, Pid::from_u32(pid)).unwrap().start_time();
        assert_ne!(start, 0);
        assert_eq!(
            reap_process(&mut sys, pid, 0)?,
            ReapOutcome::SkippedMismatch
        );
        assert_eq!(
            reap_process(&mut sys, pid, start + 1)?,
            ReapOutcome::SkippedMismatch
        );
        assert!(child.try_wait()?.is_none());
        assert_eq!(reap_process(&mut sys, pid, start)?, ReapOutcome::Terminated);
        let status = child.wait()?;
        assert!(!status.success());
        assert_eq!(reap_process(&mut sys, pid, start)?, ReapOutcome::NotFound);
        Ok(status)
    }
}
