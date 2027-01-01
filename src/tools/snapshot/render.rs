//! The text of a Snapshot: element lines, the tree and the tables.

use super::*;

/// One window's UI-tree children, pre-formatted for the `UI Tree:` section.
pub(super) struct WindowTree {
    pub(super) name: String,
    pub(super) children: Vec<String>,
}

/// Whether a name carries something to read. Icon fonts (Segoe Fluent Icons,
/// MDL2 Assets) draw glyphs from the Private Use Area, and a text element
/// holding only such a glyph reads as `text ""`.
pub(super) fn has_readable_text(name: &str) -> bool {
    name.chars()
        .any(|c| !c.is_whitespace() && !('\u{E000}'..='\u{F8FF}').contains(&c))
}

/// A name on one line: a multi-line name ("Ln 1,\n Col 5") would otherwise
/// break the tree it is printed in.
pub(crate) fn display_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a field holds, on one line and otherwise as it is: a break, a tab or
/// another control character is shown by its picture (`␍`, `␊`, `␉`), which no
/// ordinary text holds, so that a `\\` is always one the value has.
pub(crate) fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| match c as u32 {
            code @ 0..=0x1F => char::from_u32(0x2400 + code).unwrap_or(c),
            0x7F => '\u{2421}',
            _ => c,
        })
        .collect()
}

/// Longest field value printed on an element line.
pub(super) const MAX_SHOWN_VALUE_CHARS: usize = 60;

pub(super) fn setting(node: &state::ElementNode) -> String {
    setting_with_value(node, false)
}

pub(super) fn setting_with_value(node: &state::ElementNode, full: bool) -> String {
    let mut text = String::new();
    let states: Vec<_> = node
        .states
        .iter()
        .copied()
        // Said where the control's place is.
        .filter(|state| {
            ![
                crate::win32_tree::ROW_NOT_IN_VIEW,
                crate::win32_tree::ROW_UNPLACED,
            ]
            .contains(state)
        })
        .collect();
    if !states.is_empty() {
        text += &format!(", state={}", states.join("+"));
    }
    if let Some(percent) = node.scroll_position.vertical {
        text += &format!(", scroll={percent:.0}%");
    }
    if let Some(percent) = node.scroll_position.horizontal {
        text += &format!(", scroll_x={percent:.0}%");
    }
    if full {
        use crate::semantic::FullValue;
        match crate::semantic::full_value(node) {
            FullValue::Text(value) => {
                text += &format!(", value={}", serde_json::Value::String(value));
            }
            FullValue::Protected => text += ", value hidden (a protected field is never read)",
            FullValue::Unavailable => {
                text += &shown_value(&node.name, &node.value);
                text += ", full value unavailable (the control did not give it)";
            }
        }
    } else {
        text += &shown_value(&node.name, &node.value);
    }
    let placeholder = one_line(node.placeholder.trim());
    if !placeholder.is_empty() && display_name(&placeholder) != display_name(&node.name) {
        let shown: String = placeholder.chars().take(MAX_SHOWN_VALUE_CHARS).collect();
        let more = if shown.len() < placeholder.len() {
            "…"
        } else {
            ""
        };
        text += &format!(", placeholder=\"{shown}{more}\"");
    }
    text
}

pub(super) fn shown_value(name: &str, value: &str) -> String {
    let mut text = String::new();
    let value = one_line(value.trim());
    // Many controls repeat their name as their value.
    if !value.is_empty() && display_name(&value) != display_name(name) {
        let shown: String = value.chars().take(MAX_SHOWN_VALUE_CHARS).collect();
        let more = if shown.len() < value.len() { "…" } else { "" };
        text += &format!(", value=\"{shown}{more}\"");
    }
    text
}

pub(super) fn format_tree_line(node: &state::ElementNode, action: &str) -> String {
    let actions = node
        .supported_actions
        .iter()
        .map(|action| action.name())
        .collect::<Vec<_>>()
        .join(",");
    let parent = node
        .parent_id
        .map_or_else(|| "none".to_string(), |id| id.to_string());
    // A control with no accessible name is reported as an anonymous button or
    // checkbox, which tells the caller nothing about which one it is — a file
    // list shows a column of identical `checkbox ""` rows. Its AutomationId
    // usually does say ("SelectionCheckbox", "CloseButton"), so fall back to
    // that. Only when the name is empty: for a named control the id is
    // redundant, and every line is one the caller has to read.
    let identity = if node.name.trim().is_empty() && !node.automation_id.trim().is_empty() {
        format!(", automation_id={}", node.automation_id)
    } else {
        String::new()
    };
    let identity = format!("{identity}{}", setting(node));
    format!(
        "({},{}) {} \"{}\"  [id={}, parent={}, actions={}{identity}, action: {action}]",
        node.center.0,
        node.center.1,
        node.control_type,
        display_name(&node.name),
        node.element_id,
        parent,
        actions
    )
}

/// A control on one line with what acting on it needs: its id, type, name and
/// setting.
pub(crate) fn control_line(node: &state::ElementNode) -> String {
    let identity = if node.name.trim().is_empty() && !node.automation_id.trim().is_empty() {
        format!(" #{}", node.automation_id)
    } else {
        String::new()
    };
    format!(
        "id={} {} \"{}\"{identity}{}",
        node.element_id,
        node.control_type,
        display_name(&node.name),
        setting(node)
    )
}

pub(super) fn format_informative_line(node: &state::ElementNode) -> String {
    format!(
        "{} {} \"{}\"{}{}",
        place(node),
        node.control_type,
        display_name(&node.name),
        setting(node),
        disabled_mark(node)
    )
}

/// Where a control is, for its line: its center, or for a grid's row that has
/// no known place the area of the grid, which is not the row's.
pub(super) fn place(node: &state::ElementNode) -> String {
    use crate::win32_tree::{ROW_NOT_IN_VIEW, ROW_UNPLACED};
    match node
        .states
        .iter()
        .find(|state| [ROW_NOT_IN_VIEW, ROW_UNPLACED].contains(state))
    {
        Some(unplaced) => {
            if node.control_type == "treeitem" {
                format!("({unplaced})")
            } else {
                let (left, top, right, bottom) = node.bounding_box;
                format!("({unplaced}; grid at {left},{top}-{right},{bottom})")
            }
        }
        None => format!("({},{})", node.center.0, node.center.1),
    }
}

pub(super) fn append_element_limit_note(
    text: &mut String,
    omitted: usize,
    max_elements: Option<usize>,
) {
    if let Some(max) = max_elements
        && omitted > 0
    {
        text.push_str(&format!(
            "\nUI Tree Output: omitted {omitted} element(s) at max_elements={max}."
        ));
    }
}

/// Why a control is listed without an id when it is one that is acted on: it
/// is greyed out, so nothing can act on it until the application enables it.
pub(super) fn disabled_mark(node: &state::ElementNode) -> &'static str {
    if node.disabled { " [disabled]" } else { "" }
}

/// Renders the `UI Tree:` box-drawing text: `desktop` root, one `window
/// "..."` child per window that contributed elements, each followed by its
/// interactive/scrollable element lines.
pub(super) fn render_tree(window_trees: &[WindowTree]) -> String {
    if window_trees.is_empty() {
        return "No elements found.".to_string();
    }
    let mut lines = vec!["desktop".to_string()];
    let window_count = window_trees.len();
    for (i, tree) in window_trees.iter().enumerate() {
        let is_last_window = i == window_count - 1;
        let connector = if is_last_window {
            "\u{2514}\u{2500}\u{2500} "
        } else {
            "\u{251c}\u{2500}\u{2500} "
        };
        lines.push(format!("{connector}window \"{}\"", tree.name));
        let prefix = if is_last_window {
            "    "
        } else {
            "\u{2502}   "
        };
        let child_count = tree.children.len();
        for (j, child) in tree.children.iter().enumerate() {
            let child_connector = if j == child_count - 1 {
                "\u{2514}\u{2500}\u{2500} "
            } else {
                "\u{251c}\u{2500}\u{2500} "
            };
            lines.push(format!("{prefix}{child_connector}{child}"));
        }
    }
    lines.join("\n")
}

/// The columns `text` takes in a fixed-width font, where a character of an
/// East Asian script takes two.
pub(super) fn shown_width(text: &str) -> usize {
    text.chars()
        .map(|character| match character as u32 {
            0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        })
        .sum()
}

/// Renders a simple space-padded table (header, dashed rule, rows) —
/// structurally equivalent to the Python reference's `tabulate(tablefmt=
/// "simple")` output without pulling in a table-formatting dependency.
pub(super) fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let padded = |text: &str, width: usize| {
        let padding = width.saturating_sub(shown_width(text));
        format!("{text}{}", " ".repeat(padding))
    };
    let mut widths: Vec<usize> = headers.iter().map(|h| shown_width(h)).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(shown_width(cell));
            }
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(
        headers
            .iter()
            .enumerate()
            .map(|(i, h)| padded(h, widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string(),
    );
    lines.push(
        widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("  "),
    );
    for row in rows {
        lines.push(
            row.iter()
                .enumerate()
                .map(|(i, c)| padded(c, widths[i]))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string(),
        );
    }
    lines.join("\n")
}

pub(super) fn window_status(handle: isize) -> String {
    if window::is_minimized(handle) {
        "Minimized".to_string()
    } else if window::is_maximized(handle) {
        "Maximized".to_string()
    } else {
        "Normal".to_string()
    }
}

pub(super) const WINDOW_TABLE_HEADERS: &[&str] = &[
    "Name", "Depth", "Status", "Width", "Height", "Handle", "PID",
];

pub(super) fn window_table_row(window: &window::WindowInfo, depth: usize) -> Vec<String> {
    let status = window_status(window.handle);
    let (_, _, width, height) = window::get_window_rect(window.handle).unwrap_or((0, 0, 0, 0));
    vec![
        window.title.clone(),
        depth.to_string(),
        status,
        width.to_string(),
        height.to_string(),
        window.handle.to_string(),
        window.pid.to_string(),
    ]
}

pub(super) fn focused_window_text(foreground: &Option<window::WindowInfo>) -> String {
    match foreground {
        None => "No active window found".to_string(),
        Some(w) => format_table(WINDOW_TABLE_HEADERS, &[window_table_row(w, 0)]),
    }
}

pub(super) fn desktop_table(desktops: &[vdm::VirtualDesktop]) -> String {
    format_table(
        &["Name"],
        &desktops
            .iter()
            .map(|desktop| vec![desktop.name.clone()])
            .collect::<Vec<_>>(),
    )
}
