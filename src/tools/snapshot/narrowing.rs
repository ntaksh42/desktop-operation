//! The short report `find`, `role`, `summary` and `root_id` give.

use super::*;

/// The short report `find`, `role` and `summary` return instead of the desktop
/// tables and the full tree. Every element line costs the caller reading, so it
/// carries only what choosing an id needs.
#[derive(Default)]
pub(super) struct Narrowing {
    pub(super) full_value: bool,
    pub(super) find_value: bool,
    pub(super) find: Option<String>,
    pub(super) role: Option<String>,
    pub(super) summary: bool,
}

/// A row outside the viewport has no actionable element id.
pub(super) struct HiddenRow {
    pub(super) owner: isize,
    pub(super) row: usize,
    pub(super) name: String,
    pub(super) value: String,
}

/// The rows that `find` names and no view shows, of the lists among the
/// controls that `meant` lets through.
pub(in crate::tools) fn hidden_list_matches(
    result: &SnapshotResult,
    find: &str,
    exact: bool,
    meant: impl Fn(&&state::ElementNode) -> bool,
) -> (Vec<String>, bool) {
    let needle = display_name(find).to_lowercase();
    let filter = Narrowing {
        find: Some(needle.clone()),
        role: Some("listitem".into()),
        summary: true,
        ..Default::default()
    };
    let nodes = result
        .interactive_nodes
        .iter()
        .chain(&result.informative_nodes)
        .filter(meant)
        .map(|node| (node, false))
        .collect::<Vec<_>>();
    let (rows, complete) = filter.offscreen(&nodes);
    let candidates = rows
        .into_iter()
        .filter(|r| {
            !exact
                || r.name.to_lowercase() == needle
                || crate::list_view::row_id(r.row).to_lowercase() == needle
        })
        .map(|r| format!("{:?} #{}", r.name, crate::list_view::row_id(r.row)))
        .collect();
    (candidates, complete)
}

/// Verification uses the same name, role and offscreen rules as Snapshot.
/// An unread window or an interrupted native scan cannot prove an exact count,
/// except that of another window of the application than `window`, the one
/// counted in, and its dialogs and lists.
pub(in crate::tools) fn count_matches(
    result: &SnapshotResult,
    window: isize,
    find: &str,
    role: Option<&str>,
    find_value: bool,
) -> Result<usize, String> {
    if let Some(unread) = result
        .unread
        .iter()
        .find(|unread| unread.belongs_to(window))
    {
        return Err(format!("Window read incomplete: {}", unread.describe()));
    }
    if !result.complete && result.unread.is_empty() {
        return Err("Window read incomplete".into());
    }
    let filter = Narrowing {
        find_value,
        find: Some(display_name(find).to_lowercase()),
        role: role.map(str::to_lowercase),
        summary: true,
        ..Default::default()
    };
    let nodes = result
        .interactive_nodes
        .iter()
        .chain(&result.scrollable_nodes)
        .chain(&result.informative_nodes)
        .map(|node| (node, false))
        .collect::<Vec<_>>();
    let (extra, complete) = filter.offscreen(&nodes);
    if !complete {
        return Err("List read incomplete".into());
    }
    Ok(nodes
        .iter()
        .filter(|(node, _)| filter.matches(node))
        .count()
        + extra.len())
}

/// Whether the value of a row, a field or a choice contains `text`, which is
/// in lower case. A password field's value is never read.
pub(super) fn holds(node: &state::ElementNode, text: &str) -> bool {
    display_name(&node.value).to_lowercase().contains(text)
}

/// Most labels named as having no field that could be read.
pub(super) const MAX_UNREAD_LABELS: usize = 5;

/// Short texts with nothing listed on their row to the right of them, though
/// there is room: where a form keeps the field a label names.
pub(super) fn labels_without_field(elements: &[(&state::ElementNode, bool)]) -> Vec<String> {
    const LONGEST: usize = 40;
    const ROOM: i32 = 60;
    const REACH: i32 = 500;
    elements
        .iter()
        .filter(|(label, covered)| {
            !covered
                && label.control_type == "text"
                && has_readable_text(&label.name)
                && label.name.chars().count() <= LONGEST
        })
        .filter(|(label, _)| {
            let (_, top, right, bottom) = label.bounding_box;
            let beside = |other: &state::ElementNode| {
                let (x, y) = (other.bounding_box.0, other.bounding_box.1);
                let middle = (y + other.bounding_box.3) / 2;
                x >= right - 4 && x < right + REACH && middle >= top && middle <= bottom
                    || y < (top + bottom) / 2
                        && (top + bottom) / 2 < other.bounding_box.3
                        && x >= right - 4
                        && x < right + REACH
            };
            let room = window::get_window_rect(label.owner_handle)
                .is_none_or(|(x, _, width, _)| right + ROOM < x + width);
            room && !elements.iter().any(|(other, _)| {
                other.owner_handle == label.owner_handle
                    && other.element_id != label.element_id
                    && beside(other)
            })
        })
        .take(MAX_UNREAD_LABELS)
        .map(|(label, _)| format!("{:?}", display_name(&label.name)))
        .collect()
}

/// How `find` matched an element, ordered from strongest to weakest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FindMatch {
    Name,
    AutomationId,
    Value,
}

/// Whether `id` equals `needle` (already lowercased) or contains it starting
/// at a word boundary (start, after `_`/`-`/`.`/space, camelCase jump, or
/// letter-to-digit transition).
fn automation_id_matches(id: &str, needle: &str) -> bool {
    if needle.is_empty() || id.is_empty() {
        return false;
    }
    let lowered_id = id.to_lowercase();
    if lowered_id == needle {
        return true;
    }
    let chars: Vec<char> = id.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    for i in 0..chars.len() {
        let boundary = i == 0 || {
            let prev = chars[i - 1];
            let curr = chars[i];
            matches!(prev, '_' | '-' | '.' | ' ')
                || prev.is_whitespace()
                || (curr.is_uppercase() && prev.is_lowercase())
                || (curr.is_ascii_digit() && !prev.is_ascii_digit())
        };
        if !boundary {
            continue;
        }
        let mut hay = chars[i..].iter().flat_map(|c| c.to_lowercase());
        let matches = needle_chars
            .iter()
            .copied()
            .all(|want| hay.next() == Some(want));
        if matches {
            return true;
        }
    }
    false
}

impl Narrowing {
    pub(super) fn from_params(params: &SnapshotParams) -> Result<Option<Self>, String> {
        let summary = opt_bool(&params.summary, false)?;
        // Spaces run together as names are printed, so a printed name fits.
        let lowered =
            |value: &Option<String>| value.as_ref().map(|v| display_name(v).to_lowercase());
        let (find, role) = (lowered(&params.find), lowered(&params.role));
        let full_value = params.full_value.unwrap_or_default();
        if full_value && (summary || (find.is_none() && role.is_none())) {
            return Err("full_value requires find or role and no summary".into());
        }
        Ok(
            (summary || find.is_some() || role.is_some() || params.root_id.is_some()).then_some(
                Self {
                    full_value,
                    find_value: params.find_value.unwrap_or(false),
                    find,
                    role,
                    summary,
                },
            ),
        )
    }

    fn match_kind(&self, node: &state::ElementNode) -> Option<FindMatch> {
        if self
            .role
            .as_ref()
            .is_some_and(|role| node.control_type.to_lowercase() != *role)
        {
            return None;
        }
        let Some(text) = self.find.as_ref() else {
            return Some(FindMatch::Name);
        };
        if display_name(&node.name).to_lowercase().contains(text)
            || display_name(&node.placeholder)
                .to_lowercase()
                .contains(text)
        {
            Some(FindMatch::Name)
        } else if automation_id_matches(&node.automation_id, text) {
            Some(FindMatch::AutomationId)
        } else if self.find_value && holds(node, text) {
            Some(FindMatch::Value)
        } else {
            None
        }
    }

    pub(super) fn matches(&self, node: &state::ElementNode) -> bool {
        self.match_kind(node).is_some()
    }

    /// Read native rows without scrolling or creating ids for invisible items.
    pub(super) fn offscreen(
        &self,
        elements: &[(&state::ElementNode, bool)],
    ) -> (Vec<HiddenRow>, bool) {
        let Some(find) = self.find.as_deref().filter(|name| !name.is_empty()) else {
            return (vec![], true);
        };
        if self.role.as_deref().is_some_and(|r| r != "listitem") {
            return (vec![], true);
        }
        let mut owners = std::collections::BTreeMap::new();
        let mut visible = std::collections::HashSet::new();
        for (node, _) in elements {
            if let Some(list) = node.list_view
                && let Some(row) = crate::list_view::row_of(&node.automation_id)
            {
                owners.insert(list, node.owner_handle);
                visible.insert((list, row));
            }
        }
        let mut rows = Vec::new();
        let lists = owners.keys().copied().collect::<Vec<_>>();
        let complete = crate::list_view::visit_unseen_names(
            &lists,
            |list, row| visible.contains(&(list, row)),
            |list, row, name, read_value| {
                let named = display_name(name).to_lowercase().contains(find)
                    || automation_id_matches(&crate::list_view::row_id(row), find);
                if named || self.find_value {
                    let value = if self.summary && named {
                        String::new()
                    } else if let Some(value) = read_value() {
                        value
                    } else {
                        return false;
                    };
                    if !named && !display_name(&value).to_lowercase().contains(find) {
                        return true;
                    }
                    rows.push(HiddenRow {
                        owner: owners[&list],
                        row,
                        name: display_name(name),
                        value,
                    });
                }
                true
            },
        )
        .is_some();
        (rows, complete)
    }

    /// `elements` pairs each node with whether another window covers it, and
    /// `windows` names the owner handles. Text has no id: it cannot be acted on.
    pub(super) fn render(
        &self,
        windows: &[(isize, String)],
        elements: &[(&state::ElementNode, bool)],
        scan_complete: bool,
        max_elements: Option<usize>,
    ) -> String {
        let mut matched: Vec<_> = elements
            .iter()
            .filter_map(|(node, covered)| self.match_kind(node).map(|kind| (kind, *node, *covered)))
            .collect();
        matched.sort_unstable_by_key(|(kind, node, _)| (*kind, node.element_id));
        let has_name_match = matched.iter().any(|(kind, _, _)| *kind == FindMatch::Name);
        let (mut hidden, complete) = self.offscreen(elements);
        let count = matched.len() + hidden.len();
        let mut lines = vec![if scan_complete && complete {
            format!("Matches: {count}")
        } else if count == 0 {
            "Matches: unknown (incomplete read). Wait for the target element before retrying."
                .into()
        } else {
            format!("Matches: at least {count} (incomplete read)")
        }];
        if self.find.is_some() && !matched.is_empty() && !has_name_match {
            lines.push("No name matches; listed items matched automation_id or value only.".into());
        }
        let nodes: Vec<_> = matched.iter().map(|(_, node, _)| *node).collect();
        let fields = fields_meant(&nodes);
        if self.full_value && fields.len() != 1 {
            lines.push(format!(
                "Full value is given for a single matching edit or combobox; {} match. Narrow \
                 find, role or window to one.",
                fields.len()
            ));
        }
        if count == 0
            && !self.find_value
            && let Some(find) = self.find.as_deref().filter(|find| !find.is_empty())
        {
            let holding = elements
                .iter()
                .filter(|(node, _)| {
                    holds(node, find)
                        && self
                            .role
                            .as_ref()
                            .is_none_or(|role| node.control_type.to_lowercase() == *role)
                })
                .count();
            if holding > 0 {
                lines.push(format!(
                    "No name matches, but the value of {holding} listed control(s) does; pass \
                     find_value=true to list them."
                ));
            }
        }
        if count == 0 && self.find_value {
            let unread = labels_without_field(elements);
            if !unread.is_empty() {
                lines.push(format!(
                    "No value could be read beside these labels, so one shown there was not \
                     searched; Screenshot the window to read it: {}.",
                    unread.join(", ")
                ));
            }
        }
        if !complete {
            lines.push(
                "Offscreen list search incomplete (unreadable list, row limit or time limit)."
                    .into(),
            );
        }
        let limit = if self.summary {
            usize::MAX
        } else {
            max_elements.unwrap_or(usize::MAX)
        };
        let omitted = count.saturating_sub(limit);
        let all: Vec<_> = elements.iter().map(|(node, _)| *node).collect();
        let listed: Vec<_> = matched.iter().map(|(_, node, _)| *node).collect();
        matched.truncate(limit);
        hidden.truncate(limit - matched.len());
        for (handle, name) in windows {
            let owned: Vec<_> = matched
                .iter()
                .filter(|(_, node, _)| node.owner_handle == *handle)
                .collect();
            let extra = hidden
                .iter()
                .filter(|r| &r.owner == handle)
                .collect::<Vec<_>>();
            if owned.is_empty() && extra.is_empty() {
                continue;
            }
            lines.push(format!("window \"{name}\""));
            if self.summary {
                let mut counts = std::collections::BTreeMap::<&str, usize>::new();
                if !extra.is_empty() {
                    counts.insert("listitem", extra.len());
                }
                for (_, node, _) in &owned {
                    *counts.entry(node.control_type.as_str()).or_default() += 1;
                }
                lines.extend(
                    counts
                        .iter()
                        .map(|(control_type, count)| format!("  {control_type}: {count}")),
                );
                continue;
            }
            lines.extend(owned.iter().map(|(kind, node, covered)| {
                let identity = if node.automation_id.trim().is_empty() {
                    String::new()
                } else {
                    format!(" #{}", node.automation_id)
                };
                let match_note = if self.find.is_some() && *kind == FindMatch::AutomationId {
                    " [matched automation_id]"
                } else {
                    ""
                };
                let covered = format!(
                    "{}{}{}",
                    disabled_mark(node),
                    if *covered { " [covered]" } else { "" },
                    match_note
                );
                let id = if node.informative {
                    String::new()
                } else {
                    format!("id={} ", node.element_id)
                };
                let identity = format!(
                    "{identity}{}",
                    setting_with_value(node, self.full_value && fields[..] == [node.element_id])
                );
                format!(
                    "  {id}{} \"{}\"{identity} {}{covered}{}",
                    node.control_type,
                    display_name(&node.name),
                    place(node),
                    branch_note(node, &listed, &all)
                )
            }));
            for HiddenRow {
                row, name, value, ..
            } in extra
            {
                lines.push(format!(
                    "  listitem {name:?} #{}{} [offscreen]",
                    crate::list_view::row_id(*row),
                    shown_value(name, value)
                ));
            }
        }
        let mut text = lines.join("\n");
        append_element_limit_note(&mut text, omitted, max_elements);
        text
    }
}

/// The fields among the `matched` controls, by id, counted before any are left
/// out of the report. A label often has the name of its field and is none, a
/// combo box and the text field in it are one, and a text field goes before a
/// combo box that matches as well.
fn fields_meant(matched: &[&state::ElementNode]) -> Vec<u64> {
    let of_kind = |kind: &str| -> Vec<&state::ElementNode> {
        matched
            .iter()
            .copied()
            .filter(|node| node.control_type == kind)
            .collect()
    };
    let combos = of_kind("combobox");
    let mut edits = of_kind("edit");
    edits.retain(|edit| {
        !combos
            .iter()
            .any(|combo| edit.parent_id == Some(combo.element_id))
    });
    let fields = if edits.is_empty() { combos } else { edits };
    fields.iter().map(|field| field.element_id).collect()
}

/// The names of the tree items `node` is below, outermost first.
pub(crate) fn branch(node: &state::ElementNode, nodes: &[&state::ElementNode]) -> Vec<String> {
    let mut names = Vec::new();
    let mut parent = node.parent_id;
    while let Some(item) = parent.and_then(|id| nodes.iter().find(|other| other.element_id == id)) {
        if names.len() >= 32 {
            break;
        }
        if item.control_type == "treeitem" {
            names.push(display_name(&item.name));
        }
        parent = item.parent_id;
    }
    names.reverse();
    names
}

/// Says which branch of its tree the tree item `node` is in, when `listed`
/// holds another of the same name.
pub(crate) fn branch_note(
    node: &state::ElementNode,
    listed: &[&state::ElementNode],
    nodes: &[&state::ElementNode],
) -> String {
    let twin = |other: &&state::ElementNode| {
        other.element_id != node.element_id
            && other.control_type == node.control_type
            && other.name == node.name
    };
    if node.control_type != "treeitem" || !listed.iter().any(twin) {
        return String::new();
    }
    match branch(node, nodes)[..] {
        [] => " at the top of its tree".to_string(),
        ref names => format!(
            " under {}",
            names
                .iter()
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(" > ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_prefers_name_marks_id_only_and_skips_midword_id_matches() {
        let make = |id: u64, name: &str, automation_id: &str| state::ElementNode {
            element_id: id,
            control_type: "button".into(),
            name: name.into(),
            automation_id: automation_id.into(),
            owner_handle: 1,
            ..Default::default()
        };
        let id_only_mid = make(1, "", "_buttonExpand");
        let id_only_word = make(2, "", "_buttonClose");
        let by_name = make(3, "Settings", "panelAction");
        let elements = [
            (&id_only_mid, false),
            (&id_only_word, false),
            (&by_name, false),
        ];
        let windows = [(1, "App".to_string())];

        // Mid-word "TON" must not match "_buttonExpand" or "_buttonClose".
        let ton = Narrowing {
            full_value: false,
            find_value: false,
            find: Some("ton".into()),
            role: None,
            summary: false,
        };
        let ton_out = ton.render(&windows, &elements, true, None);
        assert!(ton_out.starts_with("Matches: 0"), "{ton_out}");

        // Word-boundary "button" matches both automation ids and marks them id-only.
        let button = Narrowing {
            full_value: false,
            find_value: false,
            find: Some("button".into()),
            role: None,
            summary: false,
        };
        let button_out = button.render(&windows, &elements, true, None);
        assert!(button_out.contains("Matches: 2"), "{button_out}");
        assert!(button_out.contains("No name matches"), "{button_out}");
        assert!(
            button_out.contains("[matched automation_id]"),
            "{button_out}"
        );

        // Name match ranks ahead of automation_id-only match even with a higher id.
        let id_named = make(1, "", "openSettings");
        let name_match = make(2, "Settings", "other");
        let mixed = [(&id_named, false), (&name_match, false)];
        let settings = Narrowing {
            full_value: false,
            find_value: false,
            find: Some("settings".into()),
            role: None,
            summary: false,
        };
        let settings_out = settings.render(&windows, &mixed, true, None);
        let name_pos = settings_out.find("id=2 ").unwrap();
        let id_pos = settings_out.find("id=1 ").unwrap();
        assert!(name_pos < id_pos, "{settings_out}");
        assert!(
            settings_out
                .lines()
                .any(|l| l.contains("id=1 ") && l.contains("[matched automation_id]")),
            "{settings_out}"
        );
        assert!(
            settings_out
                .lines()
                .any(|l| l.contains("id=2 ") && !l.contains("[matched automation_id]")),
            "{settings_out}"
        );
    }

    #[test]
    fn a_combo_box_and_the_field_in_it_are_one_field() {
        let node = |id: u64, kind: &str, parent: Option<u64>| state::ElementNode {
            element_id: id,
            control_type: kind.into(),
            name: "File name".into(),
            parent_id: parent,
            ..Default::default()
        };
        let label = node(1, "text", None);
        let combo = node(2, "combobox", None);
        let inside = node(3, "edit", Some(2));
        let edit = node(4, "edit", None);
        assert_eq!(fields_meant(&[&label, &combo, &inside]), [2]);
        assert_eq!(fields_meant(&[&label, &combo]), [2]);
        assert_eq!(fields_meant(&[&combo, &inside, &edit]), [4]);
        assert_eq!(fields_meant(&[&combo, &node(5, "combobox", None)]), [2, 5]);
        assert!(fields_meant(&[&label]).is_empty());
    }
}
