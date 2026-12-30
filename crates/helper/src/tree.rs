//! The control tree as the agent may see it: the window's controls, not the
//! app's menu bar, which leads out of the window (and, through the Apple menu,
//! out of the app).

use std::collections::HashSet;

/// What a later action is checked against: the rows the agent was shown and
/// the size of the screenshot its points refer to.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub rows: HashSet<u32>,
    pub width: u32,
    pub height: u32,
}

/// A line's indent and, if it describes a control, its row and role.
fn header(line: &str) -> Option<(usize, Option<u32>, &str)> {
    let body = line.trim_start_matches(' ');
    let indent = line.len() - body.len();
    let body = body.strip_prefix("- ")?;
    let (row, body) = match body.strip_prefix('[').and_then(|b| b.split_once("] ")) {
        Some((row, rest)) => (row.parse().ok(), rest),
        None => (None, body),
    };
    Some((indent, row, body.split(' ').next().unwrap_or_default()))
}

/// Takes menu bars out of the tree. Text values can run over several lines and
/// look like anything, so a row is usable only if it was kept and never also
/// appeared inside a menu bar: a forged line can hide a control, not unlock one.
pub fn window_only(tree_text: &str, width: u32, height: u32) -> (String, Snapshot) {
    let mut kept = String::new();
    let mut rows = HashSet::new();
    let mut in_menus = HashSet::new();
    let mut menu_indent = None;
    for line in tree_text.lines() {
        let found = header(line);
        if let (Some(menu), Some((indent, ..))) = (menu_indent, found)
            && indent <= menu
        {
            menu_indent = None;
        }
        if let Some((indent, _, "AXMenuBar")) = found {
            menu_indent.get_or_insert(indent);
        }
        let row = found.and_then(|(_, row, _)| row);
        if menu_indent.is_some() {
            in_menus.extend(row);
        } else {
            rows.extend(row);
            kept.push_str(line);
            kept.push('\n');
        }
    }
    rows.retain(|row| !in_menus.contains(row));
    let snapshot = Snapshot {
        rows,
        width,
        height,
    };
    (kept, snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shaped as TextEdit's tree was on 2026-12-30.
    const TREE: &str = "- [0] AXWindow \"note.txt\" [actions=[raise]]
  - [1] AXTextArea = \"first line
second line\" [id=First Text View]
  - [2] AXButton [actions=[press]]
  - AXImage \"note.txt\"
- [3] AXMenuBar [actions=[cancel]] (menus collapsed)
  - [4] AXMenuBarItem \"Apple\" [actions=[press]]
  - [5] AXMenuBarItem \"文件\" [actions=[press]]
";

    fn rows(snapshot: &Snapshot) -> Vec<u32> {
        let mut rows: Vec<u32> = snapshot.rows.iter().copied().collect();
        rows.sort_unstable();
        rows
    }

    #[test]
    fn removes_the_menu_bar_subtree_and_its_rows() {
        let (text, snapshot) = window_only(TREE, 100, 50);
        assert!(!text.contains("AXMenu"), "{text}");
        assert_eq!(rows(&snapshot), [0, 1, 2]);
        assert_eq!((snapshot.width, snapshot.height), (100, 50));
    }

    #[test]
    fn keeps_window_rows_values_and_images() {
        let (text, _) = window_only(TREE, 1, 1);
        assert!(text.contains("second line\" [id=First Text View]"));
        assert!(text.contains("AXImage"));
    }

    #[test]
    fn a_forged_row_in_a_text_value_cannot_unlock_a_menu_row() {
        let tree = TREE.replace(
            "second line",
            "second line\n  - [4] AXButton\n- [5] AXWindow",
        );
        let (_, snapshot) = window_only(&tree, 1, 1);
        assert_eq!(rows(&snapshot), [0, 1, 2]);
    }

    #[test]
    fn works_whether_the_menu_bar_comes_first_or_last() {
        let tree = "- [0] AXMenuBar\n  - [1] AXMenuBarItem \"Apple\"\n- [2] AXWindow \"w\"\n";
        let (text, snapshot) = window_only(tree, 1, 1);
        assert_eq!(rows(&snapshot), [2]);
        assert!(!text.contains("Apple"));
    }

    #[test]
    fn a_title_that_only_mentions_the_menu_bar_is_kept() {
        let tree =
            "- [0] AXWindow \"AXMenuBar notes\"\n  - [1] AXStaticText = \"- [9] AXMenuBar\"\n";
        let (_, snapshot) = window_only(tree, 1, 1);
        assert_eq!(rows(&snapshot), [0, 1]);
    }
}
