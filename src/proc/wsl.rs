//! Read-only visibility into an already-running WSL distribution.
use std::{collections::HashMap, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Instant, timeout_at},
};

use super::{OrphanCandidate, candidate, reaper};

// Emit process rows separately from listeners. In the fallback only walk FDs
// of PID 1's children and join their socket inodes to TCP LISTEN (0A) rows.
const QUERY: &str = r#"
export LC_ALL=C
command -v ps >/dev/null || exit 1
if ss -tlnp 2>/dev/null; then
    fallback=0
else
    fallback=1
    awk '$4 == "0A" { split($2,a,":"); print "T", $10, a[2] }' /proc/net/tcp /proc/net/tcp6
fi
ps -ww --ppid 1 -o pid=,ppid=,rss=,pcpu=,args= |
while read -r pid ppid rss cpu args; do
    [ "$ppid" = 1 ] || continue
    IFS= read -r name < "/proc/$pid/comm" || continue
    cwd=$(readlink "/proc/$pid/cwd" | tr '\t\r\n' '   ')
    printf 'P\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$pid" "$ppid" "$rss" "$cpu" "$name" "$cwd" "$args"
    if [ "$fallback" = 1 ]; then
        find "/proc/$pid/fd" -lname 'socket:*' -printf "F $pid %l\n" 2>/dev/null
    fi
done
exit 0
"#;

#[derive(Default)]
pub(super) struct Bridge {
    warned: bool,
}

impl Bridge {
    pub(super) async fn scan(&mut self) -> Vec<OrphanCandidate> {
        match query().await {
            Ok(rows) => rows,
            Err(error) => {
                if !self.warned {
                    tracing::warn!(%error, "WSL scan unavailable, continuing with native processes");
                    self.warned = true;
                }
                Vec::new()
            }
        }
    }
}

async fn query() -> Result<Vec<OrphanCandidate>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    // An unqualified -e would start a stopped default distro. Pin the query
    // to a name from the running-only list, passed as a separate argument.
    let list = run(&["--list", "--running", "--quiet"], deadline).await?;
    let distro = running_distro(&list).context("no running WSL distribution")?;
    let output = run(&["-d", &distro, "-e", "sh", "-c", QUERY], deadline).await?;
    Ok(parse(&String::from_utf8_lossy(&output)))
}

fn running_distro(bytes: &[u8]) -> Option<String> {
    // Windows WSL normally redirects its management output as UTF-16LE.
    let list = if bytes.contains(&0) {
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes);
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    list.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty() && !s.contains(char::is_control))
        .map(str::to_owned)
}

async fn run(args: &[&str], deadline: Instant) -> Result<Vec<u8>> {
    const LIMIT: u64 = 512 * 1024;
    ensure!(Instant::now() < deadline, "WSL scan timed out");
    let root = std::env::var_os("SystemRoot").context("missing SystemRoot")?;
    let mut child = Command::new(PathBuf::from(root).join(r"System32\wsl.exe"))
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not launch wsl.exe")?;
    let pid = child.id().context("missing wsl.exe PID")?;
    let start = sysinfo::System::new()
        .ok()
        .and_then(|mut sys| reaper::start_time_sec(&mut sys, pid));
    let stdout = child.stdout.take().context("missing wsl.exe stdout")?;
    let mut bytes = Vec::new();
    let read = async {
        stdout.take(LIMIT + 1).read_to_end(&mut bytes).await?;
        ensure!(bytes.len() as u64 <= LIMIT, "WSL output too large");
        ensure!(child.wait().await?.success(), "wsl.exe query failed");
        Ok::<_, anyhow::Error>(())
    };
    let result = timeout_at(deadline, read)
        .await
        .context("WSL scan timed out")
        .and_then(|r| r);
    if result.is_err()
        && child.id() == Some(pid)
        && let Some(start) = start
    {
        // Only the local helper may be terminated. Never signal a guest PID.
        if let Ok(mut sys) = sysinfo::System::new()
            && reaper::start_time_sec(&mut sys, pid) == Some(start)
        {
            // Use the verified child handle without waiting for another utility.
            let _ = child.start_kill();
        }
    }
    result?;
    Ok(bytes)
}

fn process(line: &str) -> Option<OrphanCandidate> {
    let mut fields = line.splitn(7, '\t');
    let pid = fields.next()?.parse().ok()?;
    if pid <= 1 || fields.next()? != "1" {
        return None;
    }
    let memory_bytes = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
    let cpu_pct = fields.next()?.parse::<f32>().ok()?;
    let name = fields.next()?;
    let cwd = fields.next()?.trim_end();
    let cmdline = fields.next()?;
    if !cpu_pct.is_finite()
        || memory_bytes > i64::MAX as u64
        || name.is_empty()
        || !candidate(name, cmdline)
    {
        return None;
    }
    Some(OrphanCandidate {
        pid,
        // A Linux start time cannot identify a Windows process. Zero is
        // reserved for unverifiable identities and rejected by reap_process.
        start_time_sec: 0,
        name: name.into(),
        cmdline: cmdline.into(),
        cwd: (!cwd.is_empty()).then(|| cwd.into()),
        repo_root: None,
        bound_ports: Vec::new(),
        memory_bytes,
        cpu_pct,
        reason: "wsl_ppid_1".into(),
    })
}

fn parse(output: &str) -> Vec<OrphanCandidate> {
    let mut rows = Vec::new();
    let mut ports = HashMap::<u32, Vec<u16>>::new();
    let mut sockets = HashMap::new();
    for line in output.lines() {
        if let Some(row) = line.strip_prefix("P\t") {
            rows.extend(process(row));
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        match fields.next() {
            Some("LISTEN") => {
                let Some(port) = fields
                    .nth(2)
                    .and_then(|addr| addr.rsplit_once(':'))
                    .and_then(|(_, port)| port.parse().ok())
                else {
                    continue;
                };
                for owner in line.split("pid=").skip(1) {
                    if let Some(pid) = owner.split(',').next().and_then(|s| s.parse().ok()) {
                        ports.entry(pid).or_default().push(port);
                    }
                }
            }
            Some("T") => {
                if let (Some(inode), Some(port)) = (fields.next(), fields.next())
                    && let Ok(port) = u16::from_str_radix(port, 16)
                {
                    sockets.insert(inode, port);
                }
            }
            Some("F") => {
                if let Some(pid) = fields.next().and_then(|s| s.parse().ok())
                    && let Some(inode) = fields
                        .next()
                        .and_then(|s| s.strip_prefix("socket:["))
                        .and_then(|s| s.strip_suffix(']'))
                    && let Some(&port) = sockets.get(inode)
                {
                    ports.entry(pid).or_default().push(port);
                }
            }
            _ => {}
        }
    }
    for row in &mut rows {
        row.bound_ports = ports.remove(&row.pid).unwrap_or_default();
        row.bound_ports.sort_unstable();
        row.bound_ports.dedup();
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_a_listed_distribution() {
        let list: Vec<_> = "\u{feff}Ubuntu Work\r\nDebian\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(running_distro(&list).as_deref(), Some("Ubuntu Work"));
        assert_eq!(running_distro(b"\r\nDebian\n").as_deref(), Some("Debian"));
        assert_eq!(running_distro(b""), None);
    }

    #[test]
    fn ss_handles_shared_ipv6_and_duplicate_listeners() {
        let rows = parse(concat!(
            "LISTEN 0 128 [::]:5173 [::]:* users:((\"node\",pid=22,fd=9),(\"node\",pid=23,fd=8))\n",
            "LISTEN 0 128 127.0.0.1:5173 0.0.0.0:* users:((\"node\",pid=22,fd=7))\n",
            "P\t22\t1\t512\t0.5\tnode\t/home/my repo\tnode vite --host\r\n",
            "P\t23\t1\t300\t1.0\tuvx\t\tuvx mcp-server\n",
        ));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cwd.as_deref(), Some("/home/my repo"));
        assert_eq!(rows[0].memory_bytes, 512 * 1024);
        assert_eq!(rows[0].cpu_pct, 0.5);
        assert_eq!(rows[1].cwd, None);
        for row in rows {
            assert_eq!(row.reason, "wsl_ppid_1");
            assert_eq!(row.start_time_sec, 0);
            assert_eq!(row.bound_ports, [5173]);
        }
    }

    #[test]
    fn guest_pid_cannot_replace_or_reap_a_native_process() -> Result<()> {
        let db = crate::db::Database::open(std::path::Path::new(":memory:"))?;
        let mut snapshot = parse("P\t42\t1\t16\t0\tnode\t/work\tnode vite\n");
        snapshot.push(OrphanCandidate {
            pid: 42,
            start_time_sec: 123,
            name: "node.exe".into(),
            cmdline: "node.exe vite".into(),
            cwd: None,
            repo_root: None,
            bound_ports: vec![3000],
            memory_bytes: 0,
            cpu_pct: 0.,
            reason: "dead_parent".into(),
        });
        db.sync_orphan_processes(&snapshot, "now")?;
        let rows = db.list_orphan_processes()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].process, snapshot[1]);
        let guest = &rows[0].process;
        assert_eq!(guest.reason, "wsl_ppid_1");
        assert_eq!(
            reaper::reap_process(
                &mut sysinfo::System::new()?,
                guest.pid,
                guest.start_time_sec
            )?,
            reaper::ReapOutcome::SkippedMismatch
        );
        Ok(())
    }

    #[test]
    fn fallback_joins_inodes_and_ignores_malformed_or_unrelated_rows() {
        let rows = parse(concat!(
            "T 55 1F90\nT 56 0BB8\nT 57 FFFF\nT 58 invalid\n",
            "P\t7\t1\t8\t0\tcodex\t/tmp\tcodex exec\n",
            "F 7 socket:[55]\nF 7 socket:[56]\nF 8 socket:[57]\n",
            "P\t8\t2\t8\t0\tnode\t/tmp\tnode vite\n",
            "P\t9\t1\t8\t0\tsshd\t/\tsshd\n",
            "P\t10\t1\t8\tNaN\tclaude\t/\tclaude\n",
            "P\t11\t1\t8\t0\tnode\t/\tplaywright --type=renderer\n",
            "P\tbad\nLISTEN 0 1 *:invalid\n",
        ));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, 7);
        assert_eq!(rows[0].bound_ports, [3000, 8080]);
    }
}
