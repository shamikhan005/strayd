use super::{MAX_HOPS, Node};

const ATTACHED: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "tcsh",
    "nu",
    "pwsh",
    "terminal",
    "iterm2",
    "gnome-terminal",
    "gnome-terminal-server",
    "gnome-terminal-",
    "konsole",
    "xterm",
    "kitty",
    "alacritty",
    "wezterm",
    "wezterm-gui",
    "ghostty",
    "tmux",
    "tmux: server",
    "screen",
    "code",
    "cursor",
    "antigravity",
    "zed",
    "idea",
    "idea64",
];

pub(super) fn classify<'a>(
    mut child: Node<'a>,
    lookup: impl Fn(u32) -> Option<Node<'a>>,
) -> Option<&'static str> {
    if child.parent == Some(1) {
        return Some("ppid_1");
    }
    for hop in 0..MAX_HOPS {
        let Some(pid) = child.parent else {
            return Some("dead_ancestor");
        };
        let Some(parent) = lookup(pid) else {
            return Some("dead_ancestor");
        };
        if child.start != 0 && parent.start > child.start {
            return Some(if hop == 0 {
                "reused_parent_pid"
            } else {
                "reused_ancestor_pid"
            });
        }
        let name = parent.name.trim_start_matches('-').to_ascii_lowercase();
        if ATTACHED.contains(&name.as_str()) {
            return None;
        }
        if matches!(name.as_str(), "systemd" | "launchd") {
            return Some("subreaper_orphan");
        }
        child = parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_attached_reparented_dead_and_reused() {
        let child = Node {
            parent: Some(2),
            start: 20,
            name: "node",
        };
        let parent = Node {
            parent: Some(3),
            start: 10,
            name: "wrapper",
        };
        let ide = Node {
            parent: Some(1),
            start: 5,
            name: "Code",
        };
        assert_eq!(classify(child, |_| Some(ide)), None);
        assert_eq!(
            classify(
                Node {
                    parent: Some(1),
                    ..child
                },
                |_| None
            ),
            Some("ppid_1")
        );
        assert_eq!(classify(child, |_| None), Some("dead_ancestor"));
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
        assert_eq!(
            tree(Node {
                name: "-zsh",
                ..ide
            }),
            None
        );
        assert_eq!(tree(Node { start: 11, ..ide }), Some("reused_ancestor_pid"));
        for name in ["systemd", "launchd"] {
            assert_eq!(tree(Node { name, ..ide }), Some("subreaper_orphan"));
        }
        assert_eq!(classify(child, |_| Some(parent)), None);
    }
}
