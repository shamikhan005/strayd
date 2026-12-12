use super::{MAX_HOPS, Node};

const DESKTOP: &[&str] = &[
    "chatgpt",
    "claude",
    "agy",
    "code",
    "cursor",
    "antigravity",
    "zed",
    "sihost",
    "opencode-desktop",
];

// These products also ship CLIs with the same executable names.
const SHARED: &[&str] = &["grok", "grok-build", "opencode"];

pub(super) fn candidate_override(name: &str, cmdline: &str) -> Option<bool> {
    let stem = name.strip_suffix(".exe")?;
    if SHARED.contains(&stem) {
        let args = cmdline
            .split_once(".exe")
            .map_or(cmdline, |(_, args)| args)
            .trim_matches([' ', '"']);
        if args.is_empty()
            || args == stem
            || args.split_ascii_whitespace().any(|arg| {
                matches!(arg, "--desktop" | "--gui")
                    || arg.starts_with("--user-data-dir=")
                    || arg.starts_with("grok://")
                    || arg.starts_with("opencode://")
            })
        {
            return Some(false);
        }
    }
    if DESKTOP.contains(&stem) || stem == "explorer" {
        return Some(false);
    }
    matches!(stem, "node" | "node_repl" | "cmd").then_some(true)
}

const ATTACHED: &[&str] = &[
    "bash",
    "zsh",
    "fish",
    "sh",
    "pwsh",
    "powershell",
    "cmd",
    "windowsterminal",
    "mintty",
    "wezterm",
    "alacritty",
    "conhost",
    "openconsole",
    "idea64",
];

pub(super) fn classify<'a>(
    mut child: Node<'a>,
    lookup: impl Fn(u32) -> Option<Node<'a>>,
) -> Option<&'static str> {
    for hop in 0..MAX_HOPS {
        let Some(pid) = child.parent else {
            return Some("detached_tree");
        };
        let Some(parent) = lookup(pid) else {
            return Some(if hop == 0 {
                "dead_parent"
            } else {
                "detached_tree"
            });
        };
        if child.start != 0 && parent.start > child.start {
            return Some(if hop == 0 {
                "reused_parent_pid"
            } else {
                "reused_ancestor_pid"
            });
        }
        let name = parent.name.to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        if stem == "explorer" {
            // Explorer launches both desktop hosts and detached CLI processes.
            let child_name = child.name.to_ascii_lowercase();
            let child_stem = child_name.strip_suffix(".exe").unwrap_or(&child_name);
            return (!DESKTOP.contains(&child_stem)).then_some("detached_tree");
        }
        if ATTACHED.contains(&stem)
            || DESKTOP.contains(&stem)
            || (SHARED.contains(&stem)
                && candidate_override(&name, &parent.command()) == Some(false))
        {
            return None;
        }
        child = parent;
    }
    // Reaching the depth limit alone does not prove detachment.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_gui_hosts_from_leaked_cli_and_mcp_children() {
        for name in ["grok.exe", "grok-build.exe", "opencode.exe"] {
            assert!(!super::super::candidate(name, name));
            assert!(!super::super::candidate(
                name,
                &format!("C:/Program Files/{name} --desktop")
            ));
            assert!(super::super::candidate(name, &format!("{name} mcp serve")));
            let host = Node {
                args: &[],
                name,
                parent: Some(1),
                start: 1,
            };
            let child = Node {
                args: &[],
                name: "mcp.exe",
                parent: Some(2),
                start: 2,
            };
            assert_eq!(classify(child, |_| Some(host)), None);
            let args = [name.into(), "mcp".into(), "serve".into()];
            let cli = Node {
                args: &args,
                ..host
            };
            assert_eq!(
                classify(child, |pid| (pid == 2).then_some(cli)),
                Some("detached_tree")
            );
            assert_eq!(classify(child, |_| None), Some("dead_parent"));
            assert_eq!(
                classify(Node { name, ..child }, |_| None),
                Some("dead_parent")
            );
            assert_eq!(
                classify(child, |_| Some(Node { start: 3, ..host })),
                Some("reused_parent_pid")
            );
        }
    }

    #[test]
    fn desktop_children_require_the_original_living_host() {
        let host = Node {
            args: &[],
            parent: Some(1),
            start: 5,
            name: "ChatGPT.exe",
        };
        for name in [
            "ChatGPT.exe",
            "Claude.exe",
            "Cursor.exe",
            "Code.exe",
            "Antigravity.exe",
            "agy.exe",
            "explorer.exe",
        ] {
            assert!(!super::super::candidate(name, "codex mcp"));
        }
        for name in [
            "codex.exe",
            "codex-code-mode-host.exe",
            "codex-computer-use-swift.exe",
            "node_repl.exe",
            "node.exe",
            "cmd.exe",
            "mcp.exe",
        ] {
            let child = Node {
                args: &[],
                parent: Some(2),
                start: 10,
                name,
            };
            assert!(super::super::candidate(name, name));
            assert_eq!(classify(child, |_| Some(host)), None);
            assert_eq!(classify(child, |_| None), Some("dead_parent"));
            assert_eq!(
                classify(child, |_| Some(Node { start: 11, ..host })),
                Some("reused_parent_pid")
            );
            assert_eq!(
                classify(child, |_| Some(Node {
                    name: "explorer.exe",
                    ..host
                })),
                Some("detached_tree")
            );
        }
    }

    #[test]
    fn checks_each_link_before_trusting_terminal_names() {
        let child = Node {
            args: &[],
            parent: Some(2),
            start: 20,
            name: "node.exe",
        };
        let parent = Node {
            args: &[],
            parent: Some(3),
            start: 10,
            name: "wrapper.exe",
        };
        let ide = Node {
            args: &[],
            parent: None,
            start: 5,
            name: "Code.EXE",
        };
        assert_eq!(classify(child, |_| Some(ide)), None);
        assert_eq!(classify(child, |_| None), Some("dead_parent"));
        assert_eq!(
            classify(child, |_| Some(Node { start: 21, ..ide })),
            Some("reused_parent_pid")
        );
        let tree = |root| {
            classify(
                child,
                |pid| if pid == 2 { Some(parent) } else { Some(root) },
            )
        };
        assert_eq!(tree(ide), None);
        assert_eq!(tree(Node { start: 11, ..ide }), Some("reused_ancestor_pid"));
        assert_eq!(
            tree(Node {
                name: "explorer.exe",
                ..ide
            }),
            Some("detached_tree")
        );
        assert_eq!(classify(child, |_| Some(parent)), None);
    }
}
