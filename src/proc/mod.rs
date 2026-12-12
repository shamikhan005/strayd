use std::{collections::HashMap, ffi::OsStr};

use anyhow::{Result, ensure};
use listeners::{Protocol, SocketState};
use sysinfo::{
    CpuRefreshKind, Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind,
};

use crate::ingest::parser::RepoCache;

#[cfg(windows)]
#[path = "orphan_windows.rs"]
mod orphan;
#[cfg(unix)]
#[path = "orphan_unix.rs"]
mod orphan;

use reaper::is_live;
pub use strayd::reaper;

#[cfg(windows)]
mod wsl;

const KEYWORDS: &[&str] = &[
    "claude",
    "codex",
    "cursor-agent",
    "opencode",
    "gemini",
    "grok-build",
    "grok",
    "mcp",
    "playwright",
    "uvx",
    "vite",
    "next-server",
    "webpack",
    "uvicorn",
    "ts-node",
];
const MAX_HOPS: usize = 16;

#[derive(Debug, PartialEq, serde::Serialize)]
pub struct OrphanCandidate {
    pub pid: u32,
    pub start_time_sec: u64,
    pub name: String,
    pub cmdline: String,
    pub cwd: Option<String>,
    pub repo_root: Option<String>,
    pub bound_ports: Vec<u16>,
    pub memory_bytes: u64,
    pub cpu_pct: f32,
    pub reason: String,
}

#[derive(Clone, Copy)]
struct Node<'a> {
    parent: Option<u32>,
    start: u64,
    name: &'a str,
    args: &'a [std::ffi::OsString],
}

impl Node<'_> {
    fn command(&self) -> String {
        self.args
            .join(OsStr::new(" "))
            .to_string_lossy()
            .to_ascii_lowercase()
    }
}

impl<'a> From<&'a Process> for Node<'a> {
    fn from(process: &'a Process) -> Self {
        Self {
            parent: process.parent().map(Pid::as_u32),
            start: process.start_time(),
            name: process.name().to_str().unwrap_or_default(),
            args: process.cmd(),
        }
    }
}

fn candidate(name: &str, cmdline: &str) -> bool {
    if cmdline.trim().is_empty()
        || name.eq_ignore_ascii_case("strayd")
        || name.eq_ignore_ascii_case("strayd.exe")
    {
        return false;
    }
    let name = name.to_ascii_lowercase();
    let cmdline = cmdline.to_ascii_lowercase();
    if cmdline.split_ascii_whitespace().any(|arg| {
        matches!(
            arg.trim_matches(['"', '\'']),
            "--type=gpu-process"
                | "--type=renderer"
                | "--type=utility"
                | "--type=crashpad-handler"
                | "--type=zygote"
        )
    }) {
        return false;
    }
    if let Some(include) = orphan::candidate_override(&name, &cmdline) {
        return include;
    }
    KEYWORDS
        .iter()
        .any(|keyword| name.contains(keyword) || cmdline.contains(keyword))
}

fn tcp_ports(listeners: impl IntoIterator<Item = listeners::Listener>) -> HashMap<u32, Vec<u16>> {
    let mut ports = HashMap::<u32, Vec<u16>>::new();
    for socket in listeners {
        if socket.protocol == Protocol::TCP && socket.state == SocketState::Listen {
            ports
                .entry(socket.process.pid)
                .or_default()
                .push(socket.socket.port());
        }
    }
    for values in ports.values_mut() {
        values.sort_unstable();
        values.dedup();
    }
    ports
}

pub struct Scanner {
    sys: System,
    #[cfg(windows)]
    wsl: Option<wsl::Bridge>,
}

impl Scanner {
    pub fn new(wsl: bool) -> Result<Self> {
        #[cfg(unix)]
        ensure!(!wsl, "--wsl is only available on Windows");
        let mut sys = System::new()?;
        // Process CPU accounting needs the processor count, but no global counters.
        sys.refresh_cpu_list(CpuRefreshKind::nothing());
        Ok(Self {
            sys,
            #[cfg(windows)]
            wsl: wsl.then(wsl::Bridge::default),
        })
    }

    pub async fn scan_guests(&mut self) -> Vec<OrphanCandidate> {
        #[cfg(windows)]
        if let Some(bridge) = &mut self.wsl {
            return bridge.scan().await;
        }
        Vec::new()
    }

    pub fn scan_native(&mut self, orphans: &mut Vec<OrphanCandidate>) -> Result<()> {
        let refreshed = self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cpu()
                .with_memory()
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .with_cwd(UpdateKind::OnlyIfNotSet),
        );
        // A failed refresh must not clear the last good SQLite snapshot.
        ensure!(refreshed > 0, "could not refresh the process list");
        let mut ports = match listeners::get_all() {
            Ok(sockets) => tcp_ports(sockets),
            Err(error) => {
                tracing::warn!(%error, "Could not read TCP listeners");
                HashMap::new()
            }
        };
        let mut repos = RepoCache::default();
        for process in self.sys.processes().values() {
            let pid = process.pid().as_u32();
            if pid == std::process::id()
                || process.cmd().is_empty()
                || process.start_time() == 0
                || !is_live(process)
            {
                continue;
            }
            let name = process.name().to_string_lossy();
            let cmdline = process
                .cmd()
                .join(OsStr::new(" "))
                .to_string_lossy()
                .into_owned();
            if !candidate(&name, &cmdline) {
                continue;
            }
            let Some(reason) = orphan::classify(process.into(), |parent| {
                self.sys
                    .process(Pid::from_u32(parent))
                    .filter(|p| is_live(p))
                    .map(Node::from)
            }) else {
                continue;
            };
            let (cwd, repo_root) = match process.cwd().filter(|p| !p.as_os_str().is_empty()) {
                Some(path) => {
                    let (cwd, root) = repos.resolve(&path.to_string_lossy());
                    (Some(cwd), root)
                }
                None => (None, None),
            };
            orphans.push(OrphanCandidate {
                pid,
                start_time_sec: process.start_time(),
                name: name.into_owned(),
                cmdline,
                cwd,
                repo_root,
                bound_ports: ports.remove(&pid).unwrap_or_default(),
                memory_bytes: process.memory(),
                cpu_pct: process.cpu_usage(),
                reason: reason.into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_insensitive_name_or_args_but_ignores_self_and_empty_commands() {
        assert!(candidate("Claude", "run"));
        assert!(candidate("grok", "grok run"));
        assert!(candidate("grok-build", "grok-build mcp"));
        assert!(candidate("node", "Node Tools/Next-Server"));
        assert!(!candidate("strayd.exe", "strayd --codex"));
        assert!(!candidate("codex", "  "));
        assert!(!candidate("node", "node app.js"));
        assert!(!candidate("codex.exe", "codex.exe --type=gpu-process"));
        assert!(!candidate("node.exe", "node --TYPE=renderer mcp"));
    }

    #[test]
    fn only_listening_tcp_ports_are_grouped_and_deduplicated() {
        let socket = |pid, port, protocol, state| listeners::Listener {
            process: listeners::Process {
                pid,
                name: String::new(),
                path: String::new(),
            },
            socket: ([127, 0, 0, 1], port).into(),
            protocol,
            state,
        };
        let ports = tcp_ports([
            socket(2, 8080, Protocol::TCP, SocketState::Listen),
            socket(2, 3000, Protocol::TCP, SocketState::Listen),
            socket(2, 3000, Protocol::TCP, SocketState::Listen),
            socket(3, 5030, Protocol::TCP, SocketState::Established),
            socket(4, 5050, Protocol::UDP, SocketState::Listen),
        ]);
        assert_eq!(ports, HashMap::from([(2, vec![3000, 8080])]));
    }

    #[test]
    fn live_listener_is_attributed_to_this_process() -> Result<()> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let ports = tcp_ports(listeners::get_all().map_err(|e| anyhow::anyhow!("{e}"))?);
        let port = listener.local_addr()?.port();
        assert!(
            ports
                .get(&std::process::id())
                .is_some_and(|bound| bound.contains(&port)),
            "expected the OS TCP table to expose this process's loopback listener"
        );
        Ok(())
    }
}
