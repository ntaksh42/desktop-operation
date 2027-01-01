//! `MultiEdit` tool: types text into multiple fields, identified by
//! coordinates or UI element labels.

use rmcp::schemars;
use serde::Deserialize;

use crate::params::ListOrString;
use crate::semantic::{self, PointTarget};
use crate::state::ElementNode;
use crate::tools::support::{InputTarget, describe_node, resolve_label_value};
use crate::tools::typing::{self, CaretPosition};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MultiEditParams {
    /// Coordinates and text to type: `[[x, y, text], ...]`. Provide `locs`
    /// and/or `labels`.
    pub locs: Option<ListOrString<(i32, i32, String)>>,
    /// UI element ids and text to type: `[[id, text], ...]`.
    /// Provide `locs` and/or `labels`.
    pub labels: Option<ListOrString<(i64, String)>>,
    /// Optional window title containing `locs` (for background input on
    /// custom-drawn surfaces without a Snapshot).
    pub window: Option<String>,
}

/// How long to let the keyboard queue drain before moving to the next field.
///
/// Scaled off the configured input settle delay so a machine that needs the
/// slower setting gets a proportionally longer gap here too.
fn field_settle_delay() -> std::time::Duration {
    crate::input_sim::input_settle_delay() * 3
}

/// Types each `(x, y, text)` entry (with `clear=true`) and returns the
/// confirmation message.
pub fn multi_edit(params: MultiEditParams) -> Result<String, String> {
    if params.locs.is_none() && params.labels.is_none() {
        return Err("Either locs or labels must be provided.".to_string());
    }

    if crate::background::reason().is_some() {
        return multi_edit_in_background(params);
    }

    let mut entries: Vec<(InputTarget, String)> = Vec::new();
    if let Some(locs) = params.locs {
        entries.extend(
            locs.into_list()?
                .into_iter()
                .map(|(x, y, text)| (InputTarget::Point(x, y), text)),
        );
    }
    if let Some(labels) = params.labels {
        let labels = labels.into_list()?;
        let total = entries.len() + labels.len();
        for (label, text) in labels {
            let target = InputTarget::from_label(label)
                .map_err(|error| format!("Completed 0 of {total} edits: {error}"))?;
            entries.push((target, text));
        }
    }
    if entries.is_empty() {
        return Err("At least one loc or label entry must be provided.".to_string());
    }

    let total = entries.len();
    for (target, _) in &entries {
        let (x, y) = target
            .resolve()
            .map_err(|error| format!("Completed 0 of {total} edits: {error}"))?;
        if let (InputTarget::Point(_, _), Some(window)) = (target, params.window.as_deref()) {
            crate::tools::click::window_containing(window, x, y)
                .map_err(|error| format!("Completed 0 of {total} edits: {error}"))?;
        }
    }
    let _overlay = crate::overlay::InputOverlay::show();
    let mut elements = Vec::new();
    for (index, (target, text)) in entries.iter().enumerate() {
        if index > 0 {
            // `SendInput` queues keystrokes; it does not wait for the target
            // to consume them. Moving to the next field immediately clicked
            // away while the previous field's characters were still arriving,
            // and they landed in whichever field had focus by then — observed
            // as "first field" and "replacement" coming out interleaved as
            // "fitrsat field" and "rcephlaoceument". Let the queue drain
            // before taking focus somewhere else.
            std::thread::sleep(field_settle_delay());
        }
        let (x, y) = target
            .resolve()
            .map_err(|error| format!("Completed {index} of {total} edits: {error}"))?;
        let warning = typing::type_at_report(x, y, text, CaretPosition::Idle, true, false)
            .map_err(|error| format!("Completed {index} of {total} edits; current field may be partially modified: {error}"))?;
        elements.push(format!(
            "({x},{y}) with text '{text}'{}",
            warning
                .map(|warning| format!(" ({warning})"))
                .unwrap_or_default()
        ));
    }

    Ok(format!("Multi-edited elements at: {}", elements.join(", ")))
}

/// Background-mode `MultiEdit`: replaces each field's value through UI
/// Automation. Every field is found before the first one is written.
fn multi_edit_in_background(params: MultiEditParams) -> Result<String, String> {
    let locs = params
        .locs
        .map(ListOrString::into_list)
        .transpose()?
        .unwrap_or_default();
    let labels = params
        .labels
        .map(ListOrString::into_list)
        .transpose()?
        .unwrap_or_default();
    let total = locs.len() + labels.len();
    if total == 0 {
        return Err("At least one loc or label entry must be provided.".to_string());
    }
    enum EditTarget {
        Node(Box<ElementNode>),
        Posted(Option<isize>, (i32, i32)),
    }
    let mut fields: Vec<(EditTarget, String)> = Vec::with_capacity(total);
    for (x, y, text) in locs {
        let window = crate::tools::click::window_for_point(params.window.as_deref(), x, y)
            .map_err(|error| format!("Completed 0 of {total} edits: {error}"))?;
        let found = match (params.window.is_some(), window) {
            (true, Some(host)) => semantic::node_in_window_at(x, y, host, PointTarget::Text),
            _ => semantic::node_at_point(x, y, PointTarget::Text),
        };
        let target = match found {
            Ok(node) => EditTarget::Node(Box::new(node)),
            Err(error)
                if semantic::has_no_uia_route(&error)
                    || (window.is_some() && semantic::is_nothing_recorded(&error)) =>
            {
                EditTarget::Posted(window, (x, y))
            }
            Err(error) => return Err(format!("Completed 0 of {total} edits: {error}")),
        };
        fields.push((target, text));
    }
    for (label, text) in labels {
        let node = resolve_label_value(label)
            .map_err(|error| format!("Completed 0 of {total} edits: {error}"))?;
        fields.push((EditTarget::Node(Box::new(node)), text));
    }
    // What can be known to fail is found before the first field changes.
    if total > 1 {
        for (index, (target, text)) in fields.iter().enumerate() {
            if let EditTarget::Node(node) = target {
                semantic::refuse_unwritable(node, text).map_err(|error| {
                    format!(
                        "Completed 0 of {total} edits, because entry {} cannot be written: {error}",
                        index + 1
                    )
                })?;
            }
        }
    }
    let mut lines = Vec::with_capacity(total);
    for (index, (target, text)) in fields.iter().enumerate() {
        match target {
            EditTarget::Node(node) => {
                let watch = semantic::OpenedWindows::since_now(crate::window::root_window(
                    node.owner_handle,
                ));
                let report = typing::set_value_report(node, text, semantic::ValueEdit::Replace)
                    .map_err(|error| {
                        stopped_at(index, total, &lines, &describe_node(node), &error)
                    })?;
                let answer = super::invoke_element::describe_answer(&watch).unwrap_or_default();
                lines.push(format!("{}: {report}{answer}", describe_node(node)));
            }
            EditTarget::Posted(window, point) => {
                let label = format!("({},{})", point.0, point.1);
                let landing = typing::posted_keys(*window, *point, text, false)
                    .map_err(|error| stopped_at(index, total, &lines, &label, &error))?;
                lines.push(format!("{label}: posted '{text}' without the mouse or keyboard; {}. Look before repeating it.", landing.describe()));
            }
        }
    }
    Ok(format!(
        "Multi-edited (background mode):\n{}",
        lines.join("\n")
    ))
}

/// What became of each field when the one at `index` could not be written.
fn stopped_at(index: usize, total: usize, done: &[String], failed: &str, error: &str) -> String {
    let mut message = format!("Completed {index} of {total} edits: {failed} was not: {error}");
    if !done.is_empty() {
        message += &format!("\nWritten before it:\n{}", done.join("\n"));
    }
    let left = total - index - 1;
    if left > 0 {
        message += &format!("\nNot tried: the last {left}.");
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_batch_that_stops_tells_the_written_fields_from_the_failed_one() {
        let message = stopped_at(
            1,
            3,
            &["element 1 (\"a\"): Field now holds \"x\".".to_string()],
            "element 2 (\"b\")",
            "gone",
        );
        assert!(message.starts_with("Completed 1 of 3 edits: element 2 (\"b\") was not: gone"));
        assert!(message.contains("Written before it:\nelement 1 (\"a\")"));
        assert!(message.ends_with("Not tried: the last 1."));
    }

    #[test]
    fn invalid_batch_reports_zero_completed_before_any_input() {
        let result = multi_edit(MultiEditParams {
            locs: None,
            labels: Some(ListOrString::List(vec![(-1, "a".into()), (-2, "b".into())])),
            window: None,
        });
        assert!(result.unwrap_err().contains("Completed 0 of 2"));
    }
}
