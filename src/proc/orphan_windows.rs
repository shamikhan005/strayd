use super::{MAX_HOPS, Node};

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
    "code",
    "cursor",
    "antigravity",
    "zed",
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
        if ATTACHED.contains(&name.strip_suffix(".exe").unwrap_or(&name)) {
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
