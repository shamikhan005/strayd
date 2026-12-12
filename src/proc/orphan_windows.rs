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
];

pub(super) fn candidate_override(name: &str) -> Option<bool> {
    let stem = name.strip_suffix(".exe")?;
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
        if ATTACHED.contains(&stem) || DESKTOP.contains(&stem) {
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
    fn desktop_children_require_the_original_living_host() {
        let host = Node {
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
            parent: Some(2),
            start: 20,
            name: "node.exe",
        };
        let parent = Node {
            parent: Some(3),
            start: 10,
            name: "wrapper.exe",
        };
        let ide = Node {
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
