//! Process identity checks shared by the supervisor and integration tests.

#[path = "proc/reaper.rs"]
pub mod reaper;

#[test]
fn current_process_has_a_stable_identity() -> anyhow::Result<()> {
    let mut sys = sysinfo::System::new()?;
    let pid = std::process::id();
    let start = reaper::start_time_sec(&mut sys, pid).unwrap();
    assert_eq!(reaper::start_time_sec(&mut sys, pid), Some(start));
    Ok(())
}
