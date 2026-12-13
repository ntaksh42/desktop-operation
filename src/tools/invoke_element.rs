use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::json;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWL_STYLE, GetWindow, GetWindowLongW, WS_POPUP,
};

use crate::delivery::Disposition;
use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::semantic::{self, Delivery, ElementAction, NOT_SENT, OpenedWindows, poll_until};
use crate::state::{self, ElementNode, SupportedAction};
use crate::tool_policy::Observation;
use crate::tools::click::{self, ClickButton, ClickParams};
use crate::tools::opened;
use crate::tools::snapshot;
use crate::tools::support;
use crate::tools::wait_for;
use crate::window;

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct InvokeElementParams {
    /// Generation-scoped element id from a retained Snapshot.
    pub element_id: Option<u64>,
    /// Element ids from retained Snapshots, invoked in order
    /// (after `element_id`, when both are given) — e.g. the buttons 8, ×, 9, =.
    pub element_ids: Option<ListOrString<u64>>,
    /// What to do with the elements. Defaults to `auto`: the first of press,
    /// select, toggle and expand/collapse they offer. `check`, `uncheck`,
    /// `expand` and `collapse` leave an element alone that is already so, which
    /// makes them safe to repeat. `context_menu` opens the element's context
    /// menu without moving the pointer or bringing the window forward.
    pub action: Option<ElementAction>,
    /// Click the last validated center when no semantic UIA action exists.
    /// Needs headed=true.
    pub fallback_to_click: Option<BoolOrString>,
    /// Report the text the element's window shows afterwards that it did not
    /// show at that window's last Snapshot. By default, check briefly. Set true to poll
    /// for up to 400 ms when there is no other confirmation, or false to skip
    /// it; false also skips listing new controls (new_elements), such as the
    /// items of a menu it opened.
    pub report_text: Option<BoolOrString>,
    /// After acting, wait until the application shows this text (substring,
    /// case-insensitive).
    pub wait_for: Option<String>,
    /// After acting, wait until the application no longer shows this text, such
    /// as "Loading".
    pub wait_for_gone: Option<String>,
    /// Wait for a new window in the target process whose title contains this
    /// string (case-insensitive). One action only. Does not dismiss the window.
    pub wait_for_window: Option<String>,
    /// Shared deadline for the requested waits, in seconds (up to
    /// 120). Defaults to 10. For double_click this also extends the tool deadline
    /// for row lookup and confirmation. An explicit timeout allows longer text polling.
    pub wait_timeout: Option<f64>,
    /// Instead of an id: the control whose name or automation id is this text
    /// (an exact match wins over a partial one). The window is read afresh,
    /// so no Snapshot is needed first. When more than one control fits,
    /// nothing is done and the candidates are listed with their ids.
    pub find: Option<String>,
    /// Instead of an id, or with find: the control type, such as button or
    /// menuitem.
    pub role: Option<String>,
    /// Fuzzy title of the window find and role look in. Defaults to the
    /// window of the latest Snapshot.
    pub window: Option<String>,
    /// Instead of an id, from this server only: a control just read that is
    /// not worth keeping a Snapshot for.
    #[serde(skip)]
    #[doc(hidden)]
    pub node: Option<Box<ElementNode>>,
}

impl InvokeElementParams {
    pub(crate) fn has_wait(&self) -> bool {
        self.action == Some(ElementAction::DoubleClick)
            || self.wait_for.is_some()
            || self.wait_for_gone.is_some()
            || self.wait_for_window.is_some()
    }
}

/// A candidate with what tells it from others of the same name: its
/// automation id and where it is.
fn candidate_line(node: &ElementNode) -> String {
    let mut line = snapshot::control_line(node);
    if !node.name.trim().is_empty() && !node.automation_id.trim().is_empty() {
        line += &format!(" #{}", node.automation_id);
    }
    line += &format!(" at ({},{})", node.center.0, node.center.1);
    line
}

/// Why a control may be missing from a window read through its messages.
const READ_BY_MESSAGES_NOTE: &str = "Its application answers no UI Automation now (it shows a \
     dialog, or is still carrying out an earlier action), so the window was read through its \
     window messages, which find only its standard controls: buttons, check boxes, fields and \
     combo boxes, not menus, lists or controls it draws itself. Answer the dialog first.";

/// Direct target for Type and Scroll.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct NamedTarget {
    /// Control name or automation id. Exact matches take precedence over
    /// partial matches. Can be combined with role and window.
    pub find: Option<String>,
    /// Control type, such as edit or list. Can be used with or without find.
    pub role: Option<String>,
    /// Fuzzy window title for find or role. Defaults to the window of the
    /// latest Snapshot.
    pub window: Option<String>,
}

impl NamedTarget {
    pub(crate) fn resolve_label(
        &self,
        has_location: bool,
        label: Option<i64>,
    ) -> Result<Option<i64>, String> {
        let by_name = has_named_target(self.find.as_deref(), self.role.as_deref())?;
        if by_name && (has_location || label.is_some()) {
            return Err("Pass loc/label or find/role, not both".to_string());
        }
        validate_named_window(self.window.as_deref(), by_name)?;
        if !by_name {
            return Ok(label);
        }
        let id = find_by_name(
            self.window.as_deref(),
            self.find.as_deref(),
            self.role.as_deref(),
            "label",
            false,
        )?;
        i64::try_from(id)
            .map(Some)
            .map_err(|_| format!("The selected element id is out of range. {NOT_SENT}"))
    }
}

fn has_named_target(find: Option<&str>, role: Option<&str>) -> Result<bool, String> {
    for (name, value) in [("find", find), ("role", role)] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            return Err(format!("{name} is empty"));
        }
    }
    Ok(find.is_some() || role.is_some())
}

fn validate_named_window(window: Option<&str>, by_name: bool) -> Result<(), String> {
    if window.is_some() && !by_name {
        return Err("window picks where find and role look; pass find or role with it".to_string());
    }
    Ok(())
}

/// Most candidates listed when find and role fit more than one control.
const MAX_LISTED_CANDIDATES: usize = 10;

fn row_needs_search(node: &ElementNode, find: Option<&str>) -> bool {
    node.list_view.is_some()
        && find.is_some_and(|name| {
            let needle = snapshot::display_name(name).to_lowercase();
            node.automation_id.to_lowercase() != needle
        })
}

/// The id of the one control of `window` that `find` and `role` name, from a
/// fresh capture kept as the window's Snapshot.
/// The id of the one control of `window` that `find` and `role` name in its
/// read of a moment ago, by the action before this one, which saves reading
/// it again. `None` when there is no such read or it does not name one.
fn find_in_recent_read(
    window: Option<&str>,
    find: Option<&str>,
    role: Option<&str>,
) -> Option<u64> {
    let kept = snapshot::recent_read_of(window)?;
    let in_opened = opened::is_reference(window);
    match fitting(
        kept.interactive_nodes
            .iter()
            .chain(&kept.scrollable_nodes)
            .filter(|node| !in_opened || opened::includes(node.owner_handle)),
        find,
        role,
    )
    .as_slice()
    {
        [only] if !row_needs_search(only, find) => Some(only.element_id),
        _ => None,
    }
}

/// How often a control missing from a window that has just opened is looked
/// for.
const OPENED_POLL: Duration = Duration::from_millis(50);

fn find_by_name(
    window: Option<&str>,
    find: Option<&str>,
    role: Option<&str>,
    id_parameter: &str,
    reveal_list_row: bool,
) -> Result<u64, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let in_opened = opened::is_reference(window);
    let meant = |node: &&ElementNode| !in_opened || opened::includes(node.owner_handle);
    let deadline = Instant::now() + opened::CONTROL_TIMEOUT;
    // A window that has just opened is shown before its controls are, so one
    // missing there is looked for again.
    let capture = loop {
        let read = snapshot::capture_named_window_with_ids(window);
        let shown = read.as_ref().is_ok_and(|capture| {
            let nodes = capture
                .interactive_nodes
                .iter()
                .chain(&capture.scrollable_nodes)
                .chain(&capture.informative_nodes)
                .filter(meant);
            !fitting(nodes, find, role).is_empty()
        });
        if !in_opened || shown || opened::resolve().is_err() || Instant::now() >= deadline {
            break read.map_err(refuse)?;
        }
        std::thread::sleep(OPENED_POLL);
    };
    let nodes = capture
        .interactive_nodes
        .iter()
        .chain(&capture.scrollable_nodes)
        .filter(meant);
    let fit = fitting(nodes, find, role);
    // Controls of a window that takes no input are listed without ids.
    let blocked = capture
        .text
        .lines()
        .filter(|line| line.contains(snapshot::TAKES_NO_INPUT))
        .collect::<Vec<_>>();
    let chosen = if fit.is_empty()
        && !blocked.is_empty()
        && !fitting(
            capture
                .informative_nodes
                .iter()
                .filter(meant)
                .filter(|node| !node.disabled),
            find,
            role,
        )
        .is_empty()
    {
        Err(format!(
            "The control that find and role name is shown, but cannot be used now. {NOT_SENT}\n{}",
            blocked.join("\n")
        ))
    } else if fit.is_empty() {
        let disabled = fitting(
            capture
                .informative_nodes
                .iter()
                .filter(meant)
                .filter(|node| node.disabled),
            find,
            role,
        );
        if reveal_list_row
            && capture.actionable_complete
            && disabled.is_empty()
            && blocked.is_empty()
            && role.is_none_or(|r| r.eq_ignore_ascii_case("listitem"))
            && let Some(name) = find.filter(|n| !n.trim().is_empty())
        {
            let mut lists = Vec::new();
            for list in capture
                .interactive_nodes
                .iter()
                .filter(meant)
                .filter_map(|node| node.list_view)
            {
                if !lists.contains(&list) {
                    lists.push(list);
                }
            }
            if let Some((list, row)) = crate::list_view::reveal_named_row(&lists, name) {
                // Only act on the exact row we found, through a fresh snapshot.
                let fresh = snapshot::capture_named_window_with_ids(window).map_err(refuse)?;
                let matches = fitting(
                    fresh.interactive_nodes.iter().filter(meant),
                    find,
                    Some("listitem"),
                );
                let result =
                    choose(&matches, fresh.actionable_complete, id_parameter).and_then(|id| {
                        let node = matches[0];
                        if node.list_view == Some(list)
                            && crate::list_view::row_of(&node.automation_id) == Some(row)
                            && node.name.to_lowercase() == name.to_lowercase()
                        {
                            Ok(id)
                        } else {
                            Err(refuse("The list changed while revealing the row".into()))
                        }
                    });
                snapshot::retain_observation(fresh);
                return result;
            }
        }
        refuse_disabled(&disabled)
            .and_then(|()| choose(&fit, capture.actionable_complete, id_parameter))
            .map_err(|error| {
                if capture.text.contains(snapshot::READ_BY_MESSAGES) {
                    format!("{error}\n{READ_BY_MESSAGES_NOTE}")
                } else {
                    error
                }
            })
    } else if let Some(needle) = find
        && fit.iter().any(|node| row_needs_search(node, find))
    {
        let normalized = snapshot::display_name(needle).to_lowercase();
        let exact = fit
            .iter()
            .any(|node| snapshot::display_name(&node.name).to_lowercase() == normalized);
        let (hidden, complete) = snapshot::hidden_list_matches(&capture, needle, exact, meant);
        if !complete {
            Err(refuse(
                "List search incomplete; use a visible row id".into(),
            ))
        } else if hidden.is_empty() {
            choose(&fit, capture.actionable_complete, id_parameter)
        } else {
            let mut message = format!(
                "{} controls match including {} offscreen; use a visible row id.",
                fit.len() + hidden.len(),
                hidden.len()
            );
            for node in fit.iter().take(MAX_LISTED_CANDIDATES) {
                message += &format!("\n  {}", candidate_line(node));
            }
            for name in hidden.iter().take(MAX_LISTED_CANDIDATES) {
                message += &format!("\n  {name} [offscreen]");
            }
            Err(format!("{message}\n{NOT_SENT}"))
        }
    } else {
        choose(&fit, capture.actionable_complete, id_parameter)
    };
    // Kept either way, so that the listed ids, or the one chosen, work.
    snapshot::retain_observation(capture);
    chosen
}

/// Why nothing is done when the only controls `find` and `role` name are
/// disabled: they are shown, greyed out, and the application takes no action
/// on them until something else enables them.
fn refuse_disabled(disabled: &[&ElementNode]) -> Result<(), String> {
    if disabled.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{} that find and role name {} disabled (greyed out), so the application takes no action on {} now; something else has to enable {} first. {NOT_SENT}",
        if disabled.len() == 1 {
            "The control"
        } else {
            "The controls"
        },
        if disabled.len() == 1 { "is" } else { "are" },
        if disabled.len() == 1 { "it" } else { "them" },
        if disabled.len() == 1 { "it" } else { "them" },
    );
    for node in disabled.iter().take(MAX_LISTED_CANDIDATES) {
        message += &format!(
            "
  {} {:?}",
            node.control_type, node.name
        );
    }
    Err(message)
}

/// The id of the one control in `fit`, or why none is chosen. A window not
/// read to the end (`complete` false) can hold another control that fits, or
/// the one whose whole name is `find`, so then none is.
fn choose(fit: &[&ElementNode], complete: bool, id_parameter: &str) -> Result<u64, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    match fit {
        // A window not read to the end can hold another control that fits,
        // or the one whose whole name is `find`.
        [only] if complete => Ok(only.element_id),
        [] if complete => Err(refuse("No control fits find and role".to_string())),
        [] => Err(refuse(
            "No control fits find and role in the part of the window read before the scan \
             ran out of time; Snapshot it with a larger timeout_ms"
                .to_string(),
        )),
        candidates => {
            let mut message = refuse(if complete {
                format!(
                    "{} controls fit find and role; pass the {id_parameter} of the one meant",
                    candidates.len()
                )
            } else {
                format!(
                    "The scan of the window ran out of time, so more controls may fit; {} \
                     did. Pass the {id_parameter} of the one meant",
                    candidates.len()
                )
            });
            for node in candidates.iter().take(MAX_LISTED_CANDIDATES) {
                message += "\n  ";
                message += &candidate_line(node);
            }
            let more = candidates.len().saturating_sub(MAX_LISTED_CANDIDATES);
            if more > 0 {
                message += &format!("\n  (and {more} more; narrow find or role)");
            }
            Err(message)
        }
    }
}

/// The controls among `nodes` that `find` and `role` name, each once. Those
/// whose whole name or automation id is `find` stand alone when there are
/// any.
fn fitting<'a>(
    nodes: impl Iterator<Item = &'a ElementNode>,
    find: Option<&str>,
    role: Option<&str>,
) -> Vec<&'a ElementNode> {
    // Names are compared as a Snapshot prints them: spaces run together and
    // line breaks become one space, so a name copied from it still fits.
    let lowered = |value: &str| snapshot::display_name(value).to_lowercase();
    let (find, role) = (find.map(lowered), role.map(lowered));
    let fits = |node: &&ElementNode| {
        role.as_ref()
            .is_none_or(|role| node.control_type.to_lowercase() == *role)
            && find.as_ref().is_none_or(|find| {
                lowered(&node.name).contains(find)
                    || node.automation_id.to_lowercase().contains(find)
            })
    };
    let mut matches: Vec<&ElementNode> = Vec::new();
    for node in nodes.filter(fits) {
        if !matches.iter().any(|known| listed_twice(known, node)) {
            matches.push(node);
        }
    }
    let exact: Vec<&ElementNode> = matches
        .iter()
        .copied()
        .filter(|node| {
            find.as_ref().is_some_and(|find| {
                lowered(&node.name) == *find || node.automation_id.to_lowercase() == *find
            })
        })
        .collect();
    if exact.is_empty() { matches } else { exact }
}

/// Whether two controls are one: an application's popup can be listed both
/// under its window and as a window of its own.
fn listed_twice(a: &ElementNode, b: &ElementNode) -> bool {
    a.control_type == b.control_type && a.name == b.name && a.center == b.center
}

/// Checks the saved center still sits inside the element's own saved bounds.
///
/// This is the part specific to the fallback: the element's geometry has to be
/// self-consistent before its center is worth clicking. Whether the *window*
/// can receive that click — minimized, moved, occluded — is
/// [`support::validate_element_point`]'s job, which the caller runs next.
fn validate_fallback(
    element: &ElementNode,
    owner_bounds: (i32, i32, i32, i32),
) -> Result<(), String> {
    let (left, top, right, bottom) = element.bounding_box;
    let (x, y) = element.center;
    if x < left || x >= right || y < top || y >= bottom {
        return Err("Element center is outside its saved bounds".to_string());
    }
    let (owner_x, owner_y, owner_width, owner_height) = owner_bounds;
    if x < owner_x || x >= owner_x + owner_width || y < owner_y || y >= owner_y + owner_height {
        return Err("Element center is outside the current owner window".to_string());
    }
    Ok(())
}

/// The answer to an InvokeElement call: a text, and the same as data, so that
/// nobody has to tell from the wording whether repeating an action is safe.
#[derive(Debug)]
pub struct Outcome {
    pub ok: bool,
    pub(crate) matched_window: Option<isize>,
    pub message: String,
    pub data: serde_json::Value,
    pub disposition: Disposition,
}

impl Outcome {
    /// Nothing was done.
    fn refused(message: String) -> Self {
        Self {
            ok: false,
            matched_window: None,
            data: json!({"outcome": "refused", "message": message, "elements": []}),
            message,
            disposition: Disposition::NotDelivered,
        }
    }
}

/// What became of one requested element.
#[derive(Debug, Serialize)]
struct Step {
    element_id: u64,
    sent: Delivery,
    /// Whether the result was seen, rather than assumed from sending.
    confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
}

impl Step {
    fn not_sent(element: &ElementNode) -> Self {
        Self {
            element_id: element.element_id,
            sent: Delivery::No,
            confirmed: false,
            action: None,
            state: None,
        }
    }
}

/// A text to wait for, or with `gone` to wait for the end of.
#[derive(Debug, Serialize)]
struct Wait {
    text: String,
    gone: bool,
    met: bool,
}

/// Invokes every requested element in order, then reports what text changed
/// in their windows.
///
/// Taking several ids and reporting the result saves the caller a round trip
/// per button and another for the Snapshot that would only confirm it: a
/// calculator's "8 × 9 =" is one call that answers with "72".
pub fn invoke_element(params: InvokeElementParams) -> Result<String, String> {
    let outcome = invoke_and_wait(params);
    if outcome.ok {
        Ok(outcome.message)
    } else {
        Err(outcome.message)
    }
}

pub(super) fn invoke_and_wait(params: InvokeElementParams) -> Outcome {
    match act(params) {
        Ok(acted) => acted.observe(),
        Err(refused) => refused,
    }
}

/// A popup may be a separate window (WinForms) or a subtree of the
/// original menu. A sibling on the menu bar is never a submenu command.
fn in_submenu(
    node: &ElementNode,
    parent: &ElementNode,
    shown_before: &[isize],
    nodes: &[ElementNode],
) -> bool {
    if node.owner_handle != parent.owner_handle {
        return is_popup_of(node.owner_handle, parent, shown_before);
    }
    // Use this capture's ids: the parent was opened in an older generation.
    let mut ancestor = node.parent_id;
    for _ in 0..nodes.len() {
        let Some(item) = ancestor.and_then(|id| nodes.iter().find(|n| n.element_id == id)) else {
            break;
        };
        if item.control_type == "menuitem" {
            return item.owner_handle == parent.owner_handle
                && item.name == parent.name
                && (item.runtime_id == parent.runtime_id && !item.runtime_id.is_empty()
                    || item.center == parent.center);
        }
        ancestor = item.parent_id;
    }
    false
}

/// The popups of the process `pid` shown now.
fn shown_popups(pid: u32) -> Vec<isize> {
    window::all_top_level()
        .into_iter()
        .filter(|&handle| {
            window::is_shown(handle)
                && window::process_id(handle) == pid
                && window::is_captionless_popup(handle)
        })
        .collect()
}

/// Whether `popup` is what `parent` opened: it came up since, or goes by the
/// name of `parent`, as some toolkits call it.
fn is_popup_of(popup: isize, parent: &ElementNode, shown_before: &[isize]) -> bool {
    popup != parent.owner_handle
        && window::is_captionless_popup(popup)
        && (!shown_before.contains(&popup)
            || crate::uia::window_root_name(popup).is_some_and(|name| {
                snapshot::display_name(&name).to_lowercase()
                    == snapshot::display_name(&parent.name).to_lowercase()
            }))
}

/// The item `name` of the popup `parent` opened, read from that popup alone:
/// the rest of the application need not be read again for it. `None` when it
/// opened none of its own, or the item is not the only one of that name.
fn popup_item(
    name: &str,
    expected: &str,
    parent: &ElementNode,
    shown_before: &[isize],
    pid: u32,
) -> Option<ElementNode> {
    shown_popups(pid)
        .into_iter()
        .filter(|&handle| is_popup_of(handle, parent, shown_before))
        .find_map(|handle| {
            let capture = snapshot::capture_popup_with_ids(handle).ok()?;
            let exact: Vec<_> = fitting(
                capture.interactive_nodes.iter(),
                Some(name),
                Some("menuitem"),
            )
            .into_iter()
            .filter(|node| snapshot::display_name(&node.name).to_lowercase() == expected)
            .collect();
            match exact[..] {
                [only] if capture.actionable_complete => Some(only.clone()),
                _ => None,
            }
        })
}

/// Re-read after opening each parent. Only retry lookups, never an action.
fn menu_item(
    window: &str,
    name: &str,
    root: Option<(isize, u32)>,
    parent: Option<(&ElementNode, &[isize])>,
) -> Result<ElementNode, String> {
    let expected = snapshot::display_name(name).to_lowercase();
    let in_opened = opened::is_reference(Some(window));
    let deadline = Instant::now() + Duration::from_millis(650);
    loop {
        if !in_opened
            && let Some(((parent, shown_before), (handle, pid))) = parent.zip(root)
            && window::process_id(handle) == pid
            && let Some(item) = popup_item(name, &expected, parent, shown_before, pid)
        {
            return Ok(item);
        }
        let capture = snapshot::capture_named_window_with_ids(Some(window))
            .map_err(|e| format!("{e}. {NOT_SENT}"))?;
        if let Some((handle, pid)) = root
            && (!capture.scanned_windows.contains(&handle) || window::process_id(handle) != pid)
        {
            return Err(format!("The original menu window changed. {NOT_SENT}"));
        }
        let exact: Vec<_> = fitting(
            capture.interactive_nodes.iter(),
            Some(name),
            Some("menuitem"),
        )
        .into_iter()
        .filter(|node| {
            snapshot::display_name(&node.name).to_lowercase() == expected
                && (!in_opened || opened::includes(node.owner_handle))
                && root.is_none_or(|(_, pid)| window::process_id(node.owner_handle) == pid)
                && parent.is_none_or(|(parent, shown_before)| {
                    in_submenu(node, parent, shown_before, &capture.interactive_nodes)
                })
        })
        .collect();
        if !exact.is_empty() || parent.is_none() || Instant::now() >= deadline {
            let id = choose(&exact, capture.actionable_complete, "element_id");
            snapshot::retain_observation(capture);
            return state::resolve_element(id?).map_err(|e| format!("{e}. {NOT_SENT}"));
        }
        std::thread::sleep(Duration::from_millis(35));
    }
}

pub(super) fn menu(window: &str, path: &[String]) -> Result<String, String> {
    if window.trim().is_empty()
        || !(2..=10).contains(&path.len())
        || path.iter().any(|name| name.trim().is_empty())
    {
        return Err(format!(
            "Menu requires a window and 2–10 non-empty item names. {NOT_SENT}"
        ));
    }
    let mut report = Vec::new();
    let mut root = None;
    let mut parent: Option<(ElementNode, Vec<isize>)> = None;
    let started = crate::delivery::attempts();
    for (level, name) in path.iter().enumerate() {
        let before = crate::delivery::attempts();
        let opened_by = parent
            .as_ref()
            .map(|(item, shown_before)| (item, shown_before.as_slice()));
        let result = menu_item(window, name, root, opened_by).and_then(|item| {
            if root.is_none() {
                root = Some((item.owner_handle, window::process_id(item.owner_handle)));
            }
            let action = if level + 1 < path.len() {
                if !item
                    .supported_actions
                    .contains(&SupportedAction::ExpandCollapse)
                {
                    return Err(format!("The item is not an expandable menu. {NOT_SENT}"));
                }
                ElementAction::Expand
            } else {
                ElementAction::Auto
            };
            let shown_before = shown_popups(window::process_id(item.owner_handle));
            let message = invoke_element(InvokeElementParams {
                node: Some(Box::new(item.clone())),
                action: Some(action),
                report_text: Some(BoolOrString::Bool(false)),
                ..Default::default()
            })?;
            parent = Some((item, shown_before));
            Ok(message)
        });
        match result {
            Ok(message) => report.push(message),
            Err(error) => {
                if before > started
                    && crate::delivery::attempts() == before
                    && error.ends_with(NOT_SENT)
                {
                    // The prefix already opened. Count the refused command as
                    // the last step so the batch cannot be marked retry-safe.
                    crate::delivery::attempt();
                }
                report.push(format!("Menu item {name:?} (level {}): {error}", level + 1));
                return Err(report.join("\n"));
            }
        }
    }
    Ok(report.join("\n"))
}

/// Actions that were carried out, and what is needed to see their effect.
pub struct Acted {
    double_click_timing: Option<(Duration, Duration, Instant)>,
    messages: Vec<String>,
    steps: Vec<Step>,
    /// Why not every element was acted on.
    stopped: Option<String>,
    /// Whether the action that stopped the batch reached its element.
    failed: Option<Delivery>,
    /// The windows acted on, the last one last.
    owners: Vec<(isize, u32)>,
    /// The title of each window acted on, as it was when acted on.
    owner_titles: Vec<(isize, String)>,
    /// Windows a menu item was chosen in: their closing is the menu closing.
    menu_owners: Vec<isize>,
    watches: Vec<OpenedWindows>,
    before: Option<state::DesktopState>,
    titles_before: Vec<String>,
    waits: Vec<Wait>,
    wait_timeout: Duration,
    window_title: Option<String>,
    matched_window: Option<isize>,
    text_poll_budget: Option<Duration>,
    closure: Option<ClosureWatch>,
    /// Controls the action brought up, with ids kept for acting on them.
    controls: Vec<ElementNode>,
    /// Controls of the windows the action opened.
    opened_controls: Vec<ElementNode>,
    /// The window acted on as it looked before the action.
    /// The window acted on, its picture before, and the area of the element
    /// whose own repainting does not count as the action taking effect.
    picture_before: Option<(isize, Picture, Option<ScreenRect>)>,
    _observation: Observation,
}

/// Which kind of visible window the last delivered action may close.
#[derive(Clone, Copy)]
enum ClosureWatch {
    CloseButton,
    Dialog,
    Menu,
}

impl ClosureWatch {
    fn before(owner: isize, element: &ElementNode) -> Option<Self> {
        if !window::is_shown(owner) {
            return None;
        }
        let hwnd = HWND(owner as *mut _);
        let class = crate::win32_tree::class_name(hwnd);
        if class == "#32768" {
            return Some(Self::Menu);
        }
        if element.control_type == "button" && element.automation_id.eq_ignore_ascii_case("close") {
            return Some(Self::CloseButton);
        }
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) }
            .ok()
            .filter(|owner| !owner.0.is_null())?;
        let popup_menu_item = element.control_type == "menuitem"
            && unsafe { GetWindowLongW(hwnd, GWL_STYLE) as u32 } & WS_POPUP.0 != 0;
        Self::owned(
            &class,
            window::is_enabled(owner.0 as isize),
            popup_menu_item,
        )
    }

    fn owned(class: &str, owner_enabled: bool, popup_menu_item: bool) -> Option<Self> {
        if class == "#32770" || !owner_enabled {
            Some(Self::Dialog)
        } else if popup_menu_item {
            Some(Self::Menu)
        } else {
            None
        }
    }
}

/// Carries the actions out. The caller holds the input lock for this, and need
/// not for [`Acted::observe`].
pub fn act(params: InvokeElementParams) -> Result<Acted, Outcome> {
    carry_out(params).map_err(Outcome::refused)
}

fn carry_out(params: InvokeElementParams) -> Result<Acted, String> {
    crate::deadline::track_sending();
    let started = Instant::now();
    let mut ids: Vec<u64> = params.element_id.into_iter().collect();
    if let Some(more) = params.element_ids {
        ids.extend(more.into_list()?);
    }
    let window_title = params.wait_for_window.map(|s| s.trim().to_string());
    if window_title.as_ref().is_some_and(String::is_empty)
        || (window_title.is_some() && ids.len() > 1)
    {
        return Err(format!(
            "wait_for_window requires a nonblank title and a single action. {NOT_SENT}"
        ));
    }
    let by_name = has_named_target(params.find.as_deref(), params.role.as_deref())?;
    let read = params.node.map(|node| *node);
    ids.extend(read.iter().map(|node| node.element_id));
    if by_name && !ids.is_empty() {
        return Err("Pass element ids or find/role, not both".to_string());
    }
    validate_named_window(params.window.as_deref(), by_name)?;
    if ids.is_empty() && !by_name {
        return Err("Provide element_id, element_ids, or find/role".to_string());
    }
    let fallback_to_click = opt_bool(&params.fallback_to_click, false)?;
    let mut text_poll_budget =
        opt_bool(&params.report_text, true)?.then_some(if params.report_text.is_some() {
            TEXT_CHANGE_TIMEOUT
        } else {
            DEFAULT_TEXT_TIMEOUT
        });
    let action = params.action.unwrap_or_default();
    let waits: Vec<_> = [(params.wait_for, false), (params.wait_for_gone, true)]
        .into_iter()
        .filter_map(|(text, gone)| {
            text.filter(|text| !text.is_empty()).map(|text| Wait {
                text,
                gone,
                met: false,
            })
        })
        .collect();
    let wait_timeout = wait_for::validate_timeout(params.wait_timeout)?;
    if action == ElementAction::DoubleClick
        && params.wait_timeout.is_some()
        && text_poll_budget.is_some()
        && waits.is_empty()
        && window_title.is_none()
    {
        text_poll_budget = Some(wait_timeout);
    }
    let named = || {
        find_by_name(
            params.window.as_deref(),
            params.find.as_deref(),
            params.role.as_deref(),
            "element_id",
            true,
        )
    };
    // Named from a read of a moment ago, the control can have gone since;
    // then the window is read again and the action tried once more.
    let mut quick = false;
    if by_name {
        match find_in_recent_read(
            params.window.as_deref(),
            params.find.as_deref(),
            params.role.as_deref(),
        ) {
            Some(id) => {
                quick = true;
                ids.push(id);
            }
            None => ids.push(named()?),
        }
    }
    // Read before acting: measure changes against the retained Snapshot of
    // each window being acted on.
    let located = Instant::now();
    let before = (text_poll_budget.is_some() || !waits.is_empty())
        .then(state::combined_state)
        .flatten();

    // Resolved up front, so a stale id stops the whole batch before it starts.
    let resolve = |ids: &[u64]| {
        ids.iter()
            .map(|id| state::resolve_element(*id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("{}. {NOT_SENT}", error.trim_end_matches('.')))
    };
    let mut elements = match read.map_or_else(|| resolve(&ids), |node| Ok(vec![node])) {
        Err(_) if quick => {
            quick = false;
            ids = vec![named()?];
            resolve(&ids)?
        }
        resolved => resolved?,
    };
    let mut messages = Vec::with_capacity(elements.len());
    let mut steps: Vec<Step> = Vec::with_capacity(elements.len());
    let mut owners: Vec<(isize, u32)> = Vec::new();
    let mut owner_titles: Vec<(isize, String)> = Vec::new();
    let mut menu_owners: Vec<isize> = Vec::new();
    let mut watches: Vec<OpenedWindows> = Vec::new();
    let mut titles_before = Vec::new();
    let mut stopped = None;
    let mut failed = None;
    let mut closure = None;
    let mut picture_before = None;
    for index in 0..elements.len() {
        let mut element = elements[index].clone();
        if stopped.is_some() {
            steps.push(Step::not_sent(&element));
            continue;
        }
        let owner = window::root_window(element.owner_handle);
        crate::badge::set_target(owner);
        match owners.iter().position(|(known, _)| *known == owner) {
            Some(index) => {
                let last = owners.remove(index);
                owners.push(last);
            }
            None => {
                let process = window::process_id(owner);
                owners.push((owner, process));
                owner_titles.push((owner, window::window_title(HWND(owner as *mut _))));
                if !waits.is_empty() {
                    let windows = window::titled_windows_of(process);
                    titles_before.extend(windows.into_iter().map(|window| window.title));
                }
                watches.push(OpenedWindows::since_now(owner));
            }
        }
        let closure_before = ClosureWatch::before(owner, &element);
        // Kept per window: in a batch, the last element's window being a
        // menu says nothing about the windows acted on before it.
        if (element.control_type == "menuitem"
            || matches!(closure_before, Some(ClosureWatch::Menu)))
            && !menu_owners.contains(&owner)
        {
            menu_owners.push(owner);
        }
        // Taken once, of the first window acted on, when no menu, dialog or
        // wait will say whether the action did anything.
        let measure = index == 0
            && text_poll_budget.is_some()
            && waits.is_empty()
            && window_title.is_none()
            && closure_before.is_none()
            && reads_back_nothing(action, &element);
        if measure && action != ElementAction::DoubleClick {
            picture_before = Picture::of(owner, None).map(|picture| (owner, picture, None));
        }
        // A double-click first selects its row, which repaints it and what
        // shows the selection whether or not the double-click does anything:
        // the picture is taken once the row is selected, with where the row
        // then is, so only the double-click is measured.
        let mut before_post = |row: ScreenRect| {
            if measure {
                picture_before =
                    Picture::of(owner, Some(row)).map(|picture| (owner, picture, Some(row)));
            }
        };
        let mut outcome = invoke_reported(&element, action, fallback_to_click, &mut before_post);
        if quick
            && let Err(error) = &outcome
            && Delivery::of_error(error) == Delivery::No
        {
            quick = false;
            elements = resolve(&[named()?])?;
            element = elements[0].clone();
            outcome = invoke_reported(&element, action, fallback_to_click, &mut before_post);
        }
        let element = &element;
        match outcome {
            Ok((message, mut step)) => {
                closure = closure_before.filter(|_| step.sent == Delivery::Yes);
                if matches!(closure, Some(ClosureWatch::Dialog)) && !step.confirmed {
                    let gone = || !window::is_shown(owner);
                    // Observe a pending close before dispatching another action
                    // that could otherwise get credit for it.
                    step.confirmed = if index + 1 < elements.len() {
                        poll_until(DIALOG_CLOSE_PATIENCE, gone)
                    } else {
                        gone()
                    };
                }
                messages.push(message);
                steps.push(step);
            }
            Err(error) => {
                let sent = Delivery::of_error(&error);
                failed = Some(sent);
                steps.push(Step {
                    sent,
                    ..Step::not_sent(element)
                });
                stopped = Some(if messages.is_empty() {
                    error
                } else {
                    format!("Stopped at element {}: {error}", element.element_id)
                });
            }
        }
    }
    let mut processes: Vec<u32> = owners.iter().map(|(_, pid)| *pid).collect();
    processes.dedup();
    Ok(Acted {
        double_click_timing: (action == ElementAction::DoubleClick).then(|| {
            (
                located.duration_since(started),
                located.elapsed(),
                Instant::now(),
            )
        }),
        messages,
        steps,
        stopped,
        failed,
        owners,
        watches,
        owner_titles,
        menu_owners,
        before,
        titles_before,
        waits,
        wait_timeout,
        window_title,
        matched_window: None,
        text_poll_budget,
        closure,
        controls: Vec::new(),
        opened_controls: Vec::new(),
        picture_before,
        _observation: Observation::begin(processes),
    })
}

impl Acted {
    /// Waits for what was asked for and reports what the windows show.
    pub fn observe(mut self) -> Outcome {
        if let Some(error) = self.stopped.take() {
            self.messages.push(error);
            return self.failed("stopped");
        }
        let deadline = Instant::now() + self.wait_timeout;
        let (owner, pid) = self.owners.last().copied().unwrap_or_default();
        if let Some(title) = &self.window_title {
            let needle = title.to_lowercase();
            let watch = &self.watches[0]; // validated single action
            let mut found = None;
            poll_until(self.wait_timeout, || {
                found = watch
                    .windows()
                    .into_iter()
                    .find(|w| w.title.to_lowercase().contains(&needle));
                found.is_some()
            });
            let Some(dialog) = found else {
                self.messages.push(format!("Timed out waiting for a new window containing {title:?} in pid {pid}. The action was sent. Check the application before retrying."));
                if self.text_poll_budget.is_some() {
                    let candidates: Vec<_> = watch
                        .windows()
                        .into_iter()
                        .filter(|w| window::is_shown(w.handle) && !w.title.trim().is_empty())
                        .collect();
                    if let [candidate] = candidates.as_slice() {
                        self.messages.push(format!("Unmatched new window {:?} in pid {pid}. Inspect its controls before acting.", candidate.title));
                        self.read_opened_window(candidate.handle);
                    }
                }
                return self.failed("wait_timed_out");
            };
            self.matched_window = Some(dialog.handle);
            self.steps[0].confirmed = true;
            self.messages.push(format!(
                "Observed new window {:?} in pid {pid}.",
                dialog.title
            ));
        }
        let report_target = self.text_poll_budget.map(|_| report_target(owner));
        // What the last wait read, when that is all there is to read.
        let mut read = None;
        for index in 0..self.waits.len() {
            let Wait { text, gone, .. } = &self.waits[index];
            let (text, gone) = (text.clone(), *gone);
            // Text the window acted on showed goes when that window closes.
            let owner_showed = gone && self.owner_showed(owner, &text);
            match wait_for::application_text(
                owner,
                pid,
                &text,
                gone,
                owner_showed,
                deadline,
                report_target,
            ) {
                Ok(met) => {
                    read = met.read;
                    self.waits[index].met = true;
                    // Text that was there before, or never was, shows nothing.
                    if self.showed_before(owner, &text) == gone {
                        if let Some(last) = self.steps.last_mut() {
                            last.confirmed = true;
                        }
                        self.messages.push(met.message);
                    } else {
                        self.messages.push(format!(
                            "{} The last Snapshot {} it already, so this does not prove the \
                             action worked.",
                            met.message,
                            if gone { "did not show" } else { "showed" }
                        ));
                    }
                }
                Err(error) => {
                    self.messages.push(format!(
                        "{error} The action above was carried out; do not repeat it, look at the \
                         window with Snapshot."
                    ));
                    return self.failed("wait_timed_out");
                }
            }
        }

        // A closure check can outlast the wait capture. If the window stays
        // open, report what it shows after that check.
        if matches!(
            self.closure,
            Some(ClosureWatch::CloseButton | ClosureWatch::Dialog)
        ) {
            read = None;
        }
        let closed = match self.closure {
            Some(ClosureWatch::CloseButton) => {
                poll_until(CLOSE_PATIENCE, || !window::is_shown(owner))
            }
            Some(ClosureWatch::Dialog) => {
                poll_until(DIALOG_CLOSE_PATIENCE, || !window::is_shown(owner))
            }
            _ => false,
        };
        if closed && let Some(last) = self.steps.last_mut() {
            last.confirmed = true;
            if self.text_poll_budget.is_none() {
                let message = self.closed_message(owner);
                self.messages.push(message);
            }
        }
        if let Some(budget) = self.text_poll_budget {
            let settled = !self.waits.is_empty() || self.steps.iter().all(|step| step.confirmed);
            let patience = if settled {
                budget.min(DEFAULT_TEXT_TIMEOUT)
            } else {
                budget
            };
            for (window, _) in self.owners.clone().iter() {
                if !window::is_shown(*window) {
                    let message = self.closed_message(*window);
                    self.messages.push(message);
                    continue;
                }
                let read = read.take_if(|_| *window == owner && window::process_id(owner) == pid);
                let mut report = text_change_report(*window, self.before.as_ref(), patience, read);
                // The window can close while it is being read.
                if report.text == WINDOW_CLOSED {
                    report.text = self.closed_message(*window);
                }
                self.messages.push(report.text);
                // Controls that were not there before (a menu's items, a
                // panel that opened) are the application's answer, even
                // when they sit in a popup the window's picture leaves out.
                // Compared with nothing, or with a part of the window, every
                // control looks new.
                let read_before = self.before.as_ref().is_some_and(|before| {
                    !before.partly_read.contains(&window::root_window(owner))
                        && before.nodes().any(|node| {
                            window::root_window(node.owner_handle) == window::root_window(owner)
                        })
                });
                if *window == owner
                    && read_before
                    && !report.controls.is_empty()
                    && let Some(last) = self.steps.last_mut()
                {
                    last.confirmed |= last.sent == Delivery::Yes;
                }
                self.controls.extend(report.controls);
                if *window == owner {
                    self.compare_picture(owner);
                }
            }
            // The window acted on going away is the application's answer.
            if !window::is_shown(owner)
                && let Some(last) = self.steps.last_mut()
            {
                last.confirmed |= last.sent == Delivery::Yes;
            }
            // A menu closes before the dialog its item opens is up.
            if matches!(self.closure, Some(ClosureWatch::Menu))
                && !window::is_shown(owner)
                && self.opened().is_empty()
            {
                poll_until(OPEN_PATIENCE, || !self.opened().is_empty());
            }
        }
        // Many applications open a window after the action returned.
        let opened = self.opened();
        let unnamed: Vec<String> = opened
            .iter()
            .filter(|title| {
                !self
                    .messages
                    .iter()
                    .any(|message| names_opened(message, title))
            })
            .cloned()
            .collect();
        if !unnamed.is_empty() {
            self.messages.push(semantic::describe_opened(&unnamed));
        }
        // A window or dialog that opened is an answer, too.
        if !opened.is_empty()
            && let Some(last) = self.steps.last_mut()
        {
            last.confirmed |= last.sent == Delivery::Yes;
        }
        // The controls of a window that opened are what the caller acts on
        // next; listing them saves the Snapshot the caller would take.
        if self.text_poll_budget.is_some() {
            self.read_opened_windows();
        }
        self.finish("completed", &opened)
    }

    /// Says which window acted on closed. A menu's popup has no title and
    /// closes whenever one of its items is chosen: calling that "the window"
    /// reads as if the application's window went away.
    fn closed_message(&self, window: isize) -> String {
        let title = self
            .owner_titles
            .iter()
            .find(|(handle, _)| *handle == window)
            .map(|(_, title)| title.trim())
            .unwrap_or_default();
        if !title.is_empty() {
            format!("The window {title:?} closed.")
        } else if self.menu_owners.contains(&window) {
            "The menu closed.".to_string()
        } else {
            WINDOW_CLOSED.to_string()
        }
    }

    /// When nothing yet confirms the action, says whether the picture of the
    /// window acted on changed: many controls draw what they show themselves,
    /// and new text alone can come from elsewhere.
    fn compare_picture(&mut self, owner: isize) {
        let Some((window, before, own_area)) = self.picture_before.take() else {
            return;
        };
        let unconfirmed = self
            .steps
            .last()
            .is_some_and(|step| step.sent == Delivery::Yes && !step.confirmed);
        if window != owner || !unconfirmed {
            return;
        }
        let Some(after) = Picture::of(owner, own_area) else {
            return;
        };
        let changed = after.changed_since(&before);
        // A row repaints itself when double-clicked (its focus frame, its
        // highlight) whether or not the application does anything with it.
        let elsewhere = after.changed_outside(&before);
        if changed >= PICTURE_CHANGE_SHARE && elsewhere < PICTURE_CHANGE_SHARE {
            self.messages.push(
                "Only the element itself was repainted, which does not show the action took \
                 effect; Screenshot the window to see whether it did."
                    .to_string(),
            );
        } else if changed >= PICTURE_CHANGE_SHARE {
            if let Some(last) = self.steps.last_mut() {
                last.confirmed = true;
            }
            self.messages.push(format!(
                "The window's picture changed ({:.0}% of it), so the action took effect \
                 where text is not exposed; Screenshot it to see.",
                (elsewhere * 100.0).max(1.0)
            ));
        } else {
            self.messages
                .push("The window's picture did not change either.".to_string());
        }
    }

    /// Reads the windows the action opened, keeping each read as that
    /// window's Snapshot so the ids of its controls work at once.
    fn read_opened_windows(&mut self) {
        let windows: Vec<_> = self
            .watches
            .iter()
            .flat_map(OpenedWindows::windows)
            .filter(|window| window::is_shown(window.handle))
            .take(MAX_OPENED_READS)
            .collect();
        for opened in windows {
            self.read_opened_window(opened.handle);
        }
    }

    fn read_opened_window(&mut self, handle: isize) {
        let Ok(capture) = snapshot::capture_window_with_ids(handle) else {
            return;
        };
        self.opened_controls.extend(
            capture
                .interactive_nodes
                .iter()
                .filter(|node| window::root_window(node.owner_handle) == handle)
                .filter(|node| {
                    !node.name.trim().is_empty() || !node.automation_id.trim().is_empty()
                })
                .cloned(),
        );
        snapshot::retain_observation(capture);
    }

    fn opened(&self) -> Vec<String> {
        let mut opened: Vec<String> = self
            .watches
            .iter()
            .flat_map(OpenedWindows::titles)
            .collect();
        opened.sort();
        opened.dedup();
        opened
    }

    /// Whether a wait for `text` would have found it before the action.
    /// Whether the window `owner` itself showed `text` when it was acted on,
    /// in its title or in its last read.
    fn owner_showed(&self, owner: isize, text: &str) -> bool {
        let text = text.to_lowercase();
        let has = |shown: &String| shown.to_lowercase().contains(&text);
        self.owner_titles
            .iter()
            .any(|(handle, title)| *handle == owner && has(title))
            || self.before.as_ref().is_some_and(|state| {
                let nodes = state.nodes().chain(&state.informative_nodes);
                window_text(nodes, &state.value_text, owner).iter().any(has)
            })
    }

    fn showed_before(&self, owner: isize, text: &str) -> bool {
        let text = text.to_lowercase();
        let has = |shown: &String| shown.to_lowercase().contains(&text);
        self.titles_before.iter().any(has)
            || self.before.as_ref().is_some_and(|state| {
                let nodes = state.nodes().chain(&state.informative_nodes);
                window_text(nodes, &state.value_text, owner).iter().any(has)
            })
    }

    /// Many clients pass on only the text of an error, so it says as well which
    /// elements were acted on.
    fn failed(mut self, outcome: &str) -> Outcome {
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|step| {
                format!(
                    "{} sent={} confirmed={}",
                    step.element_id,
                    step.sent.name(),
                    step.confirmed
                )
            })
            .collect();
        self.messages
            .push(format!("Elements: {}", steps.join("; ")));
        let opened = self.opened();
        self.finish(outcome, &opened)
    }

    fn finish(mut self, outcome: &str, opened: &[String]) -> Outcome {
        let listed_opened = !self.opened_controls.is_empty();
        if !opened.is_empty() && self.controls.is_empty() {
            // A dialog's text and buttons are what the caller acts on next,
            // and window messages read them even while its application
            // answers nothing else.
            let dialogs = crate::win32_tree::dialogs(DIALOG_READ_BUDGET);
            let described: Vec<String> = opened
                .iter()
                .filter_map(|title| {
                    let dialog = dialogs.iter().find(|dialog| &dialog.title == title)?;
                    (!dialog.buttons.is_empty()).then(|| describe_dialog(dialog))
                })
                .collect();
            if listed_opened {
                // Its controls are listed below, with ids.
                self.messages.extend(described);
            } else if described.len() == opened.len() {
                self.messages.extend(described);
                self.messages.push(
                    "Press a button with InvokeElement(window=<dialog title>, find=<button>, \
                     role=button), or Snapshot it with window=<title> for its other controls."
                        .to_string(),
                );
            } else {
                self.messages.extend(described);
                self.messages
                    .push(semantic::SNAPSHOT_OPENED.trim_start().to_string());
            }
        }
        // The data lists the new controls as `new_elements`. The text, which
        // a client may show instead of the data, lists them as lines.
        // The opened windows' controls come first: those windows are in
        // front. Each control names its window, so a "Close" of the window
        // behind is not taken for the dialog's.
        let mut controls = std::mem::take(&mut self.opened_controls);
        for control in std::mem::take(&mut self.controls) {
            if !controls
                .iter()
                .any(|known| known.element_id == control.element_id)
            {
                controls.push(control);
            }
        }
        let titles = WindowTitles::of(&controls);
        if let Some((lookup, delivery, since)) = self.double_click_timing {
            self.messages.push(format!(
                "Double-click timing (ms): lookup/reveal={}, delivery={}, observation={}",
                lookup.as_millis(),
                delivery.as_millis(),
                since.elapsed().as_millis()
            ));
        }
        let message = self.messages.join("\n");
        let text = match describe_new_controls(&controls, &titles) {
            Some(controls) => format!("{message}\n{controls}"),
            None => message.clone(),
        };
        let disposition = disposition(&self.steps, self.failed);
        let new_elements: Vec<_> = controls
            .iter()
            .take(MAX_REPORTED_CONTROLS)
            .map(|control| {
                let mut entry = json!({
                    "element_id": control.element_id,
                    "control_type": control.control_type,
                    "name": control.name,
                    "window": titles.of_control(control),
                });
                if !control.automation_id.is_empty() {
                    entry["automation_id"] = json!(control.automation_id);
                }
                if !control.states.is_empty() {
                    entry["state"] = json!(control.states.join("+"));
                }
                entry
            })
            .collect();
        let mut data = json!({
            "outcome": outcome,
            "message": message,
            "elements": self.steps,
            "waits": self.waits,
            "opened_windows": opened,
            "new_elements": new_elements,
        });
        if let Some(title) = self.window_title {
            data["window_wait"] = json!({"title": title, "met": self.matched_window.is_some()});
        }
        let more = controls.len().saturating_sub(MAX_REPORTED_CONTROLS);
        if more > 0 {
            data["new_elements_not_listed"] = json!(more);
        }
        Outcome {
            disposition,
            ok: outcome == "completed",
            matched_window: self.matched_window,
            data,
            message: text,
        }
    }
}

/// Whether `message` already says that the window `title` opened. A menu item
/// is often named like the dialog it opens, so the title alone does not say so.
fn names_opened(message: &str, title: &str) -> bool {
    let named = format!("{title:?}");
    message.split("Opened window ").skip(1).any(|rest| {
        rest.lines()
            .next()
            .is_some_and(|titles| titles.contains(&named))
    })
}

/// What became of a batch, from what became of each element and of the action
/// that stopped it, if one did.
fn disposition(steps: &[Step], failed: Option<Delivery>) -> Disposition {
    let sent: Vec<&Step> = steps
        .iter()
        .filter(|step| step.sent == Delivery::Yes)
        .collect();
    if steps.iter().any(|step| step.sent == Delivery::Unknown) {
        Disposition::DeliveryUncertain
    } else if sent.is_empty() {
        Disposition::NotDelivered
    } else if failed == Some(Delivery::No) {
        Disposition::PartiallyDelivered
    } else if failed.is_none() && sent.iter().all(|step| step.confirmed) {
        Disposition::DeliveredVerified
    } else {
        Disposition::DeliveredUnverified
    }
}

fn state_nodes(state: &state::DesktopState) -> impl Iterator<Item = &ElementNode> {
    state
        .informative_nodes
        .iter()
        .chain(&state.scrollable_nodes)
}

/// The readable text the top-level window `owner` shows — element names, then
/// field values — in document order, without repeats. Entries are matched by
/// their window's current root, since the window a Snapshot recorded may have
/// been reparented since.
fn window_text<'a>(
    nodes: impl Iterator<Item = &'a ElementNode>,
    values: &[(isize, String)],
    owner: isize,
) -> Vec<String> {
    let names = nodes
        .filter(|node| window::root_window(node.owner_handle) == owner)
        .map(|node| node.name.as_str());
    let values = values
        .iter()
        .filter(|(handle, _)| window::root_window(*handle) == owner)
        .map(|(_, value)| value.as_str());
    let mut text: Vec<String> = Vec::new();
    for name in names.chain(values) {
        let name = name.trim();
        // Icon fonts label buttons with private-use code points, which read
        // as nothing to the caller.
        let is_glyph = name.chars().all(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
        if !name.is_empty() && !is_glyph && !text.iter().any(|seen| seen == name) {
            text.push(name.to_string());
        }
    }
    text
}

/// How long reading the dialogs an action opened may take.
const DIALOG_READ_BUDGET: Duration = Duration::from_millis(400);

/// Most characters of a dialog's text to quote.
const MAX_DIALOG_TEXT: usize = 300;

/// A dialog's title, text and buttons on one line.
fn describe_dialog(dialog: &crate::win32_tree::Dialog) -> String {
    let mut line = format!("Dialog {:?}", dialog.title);
    if !dialog.text.is_empty() {
        let text: String = dialog.text.chars().take(MAX_DIALOG_TEXT).collect();
        let cut = if text.len() < dialog.text.len() {
            "..."
        } else {
            ""
        };
        line += &format!(" says {:?}", format!("{text}{cut}"));
    }
    let buttons: Vec<String> = dialog
        .buttons
        .iter()
        .map(|button| format!("{button:?}"))
        .collect();
    line += &format!(", with buttons {}.", buttons.join(", "));
    line
}

/// The longer observation window, when deliberately requested by the caller.
const TEXT_CHANGE_TIMEOUT: Duration = Duration::from_millis(400);
/// The default observation window, also used after explicit confirmation.
const DEFAULT_TEXT_TIMEOUT: Duration = Duration::from_millis(80);
const TEXT_CHANGE_INTERVAL: Duration = Duration::from_millis(60);
/// How long a window gets to go after its close button was pressed.
const CLOSE_PATIENCE: Duration = Duration::from_millis(1500);
/// A dialog action may post its dismissal before returning.
const DIALOG_CLOSE_PATIENCE: Duration = DEFAULT_TEXT_TIMEOUT;
/// How long a menu that closed gets for the window its item opens.
const OPEN_PATIENCE: Duration = Duration::from_millis(1000);
/// Most changed lines to report; a window that redrew wholesale needs a
/// Snapshot, not a list.
const MAX_REPORTED_TEXT: usize = 15;
/// Most new controls to list; past that, the window is a new screen to look at
/// with Snapshot.
const MAX_REPORTED_CONTROLS: usize = 25;
/// Most opened windows to read for their controls.
const MAX_OPENED_READS: usize = 2;

/// Whether a control that could be used at the last Snapshot is now listed for
/// its text, because it was disabled. Its name is nothing new.
fn was_usable(before: &state::DesktopState, node: &ElementNode) -> bool {
    node.control_type != "text"
        && before.interactive_nodes.iter().any(|known| {
            known.owner_handle == node.owner_handle
                && known.control_type == node.control_type
                && known.name == node.name
        })
}

/// What an action's window shows afterwards.
struct WindowReport {
    text: String,
    /// Controls that were not there at the window's last Snapshot. Their ids
    /// are kept, so they can be acted on without another Snapshot.
    controls: Vec<ElementNode>,
}

impl WindowReport {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            controls: Vec::new(),
        }
    }
}

fn report_target(owner: isize) -> isize {
    // Use the same starting window as the caller's Snapshot. Starting from
    // a menu can leave out the window behind it and invalidate its IDs.
    state::snapshot_target(owner)
        .filter(|target| window::exists(*target))
        .unwrap_or(owner)
}

/// Describes the text `owner` shows now that it did not show `before`, and the
/// controls it shows that it did not. `read` is an actionable capture from the
/// last successful wait. If it still matches the report scope, use it directly.
///
/// The last capture is kept as the window's Snapshot, so the ids of the new
/// controls work at once.
fn text_change_report(
    owner: isize,
    before: Option<&state::DesktopState>,
    patience: Duration,
    read: Option<snapshot::SnapshotResult>,
) -> WindowReport {
    let deadline = Instant::now() + patience;
    let seen = before
        .map(|state| window_text(state_nodes(state), &state.value_text, owner))
        .unwrap_or_default();
    let blocked = || !window::is_enabled(owner);
    const BLOCKED: &str = "The window acted on is not taking input until a dialog is answered \
                           or its work ends.";
    let target = report_target(owner);
    let mut read = read.filter(|capture| {
        capture.scanned_windows.first() == Some(&target)
            && capture.use_dom == state::last_used_dom(target)
    });
    let mut observed_controls = None;
    let capture_with_ids = || snapshot::capture_window_with_ids(target);
    let mut first = true;
    let mut with_ids = None;
    // `None` while a dialog blocks the window: its text is not the answer.
    let new_text = loop {
        if !window::exists(owner) {
            return WindowReport::text(WINDOW_CLOSED);
        }
        if blocked() {
            break None;
        }
        if !first && Instant::now() >= deadline {
            break Some(Vec::new());
        }
        first = false;
        let from_wait = read.is_some();
        let capture = read.take().map_or_else(capture_with_ids, Ok);
        let result = match capture {
            Ok(result) => result,
            Err(_) if !window::is_shown(owner) => return WindowReport::text(WINDOW_CLOSED),
            Err(error) => {
                return WindowReport::text(format!(
                    "Window text: could not be read after the action: {error}"
                ));
            }
        };
        // The dialog can have opened during the capture.
        if window::exists(owner) && blocked() {
            with_ids = Some(result);
            break None;
        }
        let now = window_text(
            result
                .informative_nodes
                .iter()
                .chain(&result.scrollable_nodes)
                .filter(|node| !before.is_some_and(|before| was_usable(before, node))),
            &result.value_text,
            owner,
        );
        let new_text: Vec<String> = now
            .into_iter()
            .filter(|text| !seen.contains(text))
            .collect();
        if from_wait && new_text.is_empty() {
            let nodes = result
                .interactive_nodes
                .iter()
                .chain(&result.scrollable_nodes);
            let controls = new_controls(nodes, before);
            if !controls.is_empty() {
                observed_controls = Some(controls);
            }
        }
        with_ids = Some(result);
        if !new_text.is_empty() || observed_controls.is_some() {
            break Some(new_text);
        }
        if deadline.saturating_duration_since(Instant::now()) <= TEXT_CHANGE_INTERVAL {
            break Some(new_text);
        }
        std::thread::sleep(TEXT_CHANGE_INTERVAL);
    };
    // A window a dialog blocks shows UI Automation almost none of its
    // controls. Kept as its Snapshot, that read would take the place of the
    // caller's and leave the ids the caller holds for the window naming nothing.
    if blocked() {
        return WindowReport {
            text: BLOCKED.to_string(),
            controls: Vec::new(),
        };
    }
    let controls = match with_ids.map_or_else(capture_with_ids, Ok) {
        Ok(capture) if window::exists(owner) => {
            let nodes = capture
                .interactive_nodes
                .iter()
                .chain(&capture.scrollable_nodes);
            let controls = observed_controls.unwrap_or_else(|| new_controls(nodes, before));
            snapshot::retain_observation(capture);
            controls
        }
        _ => Vec::new(),
    };
    let text = match new_text {
        None => BLOCKED.to_string(),
        Some(new_text) => describe_new_text(&new_text),
    };
    WindowReport { text, controls }
}

/// The controls among `nodes` that `before` did not have in the same window,
/// each once: an application's popup can be listed both under its window and
/// as a window of its own.
fn new_controls<'a>(
    nodes: impl Iterator<Item = &'a ElementNode>,
    before: Option<&state::DesktopState>,
) -> Vec<ElementNode> {
    fn identity(node: &ElementNode) -> (isize, &str, &str, &str) {
        (
            window::root_window(node.owner_handle),
            &node.control_type,
            &node.name,
            &node.automation_id,
        )
    }
    let known: std::collections::HashSet<_> = before.map_or_else(Default::default, |before| {
        before.nodes().map(identity).collect()
    });
    let mut controls: Vec<ElementNode> = Vec::new();
    for node in nodes {
        // A control with neither name nor automation id cannot be told apart
        // from its siblings by its line.
        if node.name.trim().is_empty() && node.automation_id.trim().is_empty() {
            continue;
        }
        // A window read only in part before may have had it all along.
        let unknown = before.is_some_and(|before| {
            before
                .partly_read
                .contains(&window::root_window(node.owner_handle))
        });
        // Read through window messages, a control has no automation id, and
        // a field takes its name from the label beside it: one UI Automation
        // read it before is found by its place.
        let read_before = crate::win32_tree::read_here(&node.runtime_id)
            && before.is_some_and(|before| {
                before.nodes().any(|known| {
                    window::root_window(known.owner_handle)
                        == window::root_window(node.owner_handle)
                        && known.control_type == node.control_type
                        && (known.name == node.name || known.bounding_box == node.bounding_box)
                })
            });
        let listed = controls.iter().any(|control| listed_twice(control, node));
        if !listed && !unknown && !read_before && !known.contains(&identity(node)) {
            controls.push(node.clone());
        }
    }
    controls
}

/// Whether acting on `element` this way leaves no state to read back, as a
/// press or a double-click does: only then is the window's picture needed to
/// tell whether it did anything.
fn reads_back_nothing(action: ElementAction, element: &ElementNode) -> bool {
    match action {
        ElementAction::Invoke | ElementAction::DoubleClick => true,
        ElementAction::Auto => matches!(
            SupportedAction::highest_priority(&element.supported_actions),
            Some(SupportedAction::Invoke) | None
        ),
        _ => false,
    }
}

use crate::semantic::ScreenRect;

/// Side of the square cells a window's picture is compared in, in pixels.
const PICTURE_CELL: u32 = 16;
/// Share of cells that must change for the picture to count as changed: a
/// blinking caret or a clock changes a cell or two, a new page many.
const PICTURE_CHANGE_SHARE: f64 = 0.005;
/// Most colour difference within a cell that is taken for no change.
const PICTURE_TOLERANCE: u32 = 6;

/// What a window looked like, as the mean colour of each cell, for telling
/// whether an action changed what it shows when no text or control did: a
/// custom-drawn page, a canvas, a tab whose header is not exposed.
struct Picture {
    size: (u32, u32),
    cells: Vec<[u32; 3]>,
    /// The same cells, from only the pixels outside the area left out, when
    /// one was: a row's own repainting is not counted, while a neighbour
    /// sharing a cell with it still is.
    outside: Option<Vec<[u32; 3]>>,
}

impl Picture {
    /// The picture of `handle`'s window, also measured without the screen
    /// area `leave_out` when given.
    fn of(handle: isize, leave_out: Option<ScreenRect>) -> Option<Self> {
        let (image, rect, _) = crate::capture::capture_window_bounded(handle).ok()?;
        let screen = (rect.left, rect.top, rect.right, rect.bottom);
        Some(Self::measure(&image, screen, leave_out))
    }

    #[cfg(test)]
    fn from_image(image: &image::RgbaImage) -> Self {
        let (width, height) = image.dimensions();
        Self::measure(image, (0, 0, width as i32, height as i32), None)
    }

    /// Measures `image`, which shows the screen area `screen`.
    fn measure(
        image: &image::RgbaImage,
        screen: ScreenRect,
        leave_out: Option<ScreenRect>,
    ) -> Self {
        let (width, height) = image.dimensions();
        let columns = width.div_ceil(PICTURE_CELL);
        let rows = height.div_ceil(PICTURE_CELL);
        // The area in the picture's pixels: the picture can be scaled from
        // the screen.
        let scale_x = f64::from(width) / f64::from((screen.2 - screen.0).max(1));
        let scale_y = f64::from(height) / f64::from((screen.3 - screen.1).max(1));
        let left_out = leave_out.map(|(left, top, right, bottom)| {
            let to_x = |x: i32| (f64::from(x - screen.0) * scale_x).floor() as i64;
            let to_y = |y: i32| (f64::from(y - screen.1) * scale_y).floor() as i64;
            (to_x(left), to_y(top), to_x(right), to_y(bottom))
        });
        let mut sums = vec![[0u64; 4]; (columns * rows) as usize];
        let mut outside_sums = left_out.map(|_| vec![[0u64; 4]; (columns * rows) as usize]);
        for (x, y, pixel) in image.enumerate_pixels() {
            let index = ((y / PICTURE_CELL) * columns + x / PICTURE_CELL) as usize;
            let add = |cell: &mut [u64; 4]| {
                for channel in 0..3 {
                    cell[channel] += u64::from(pixel[channel]);
                }
                cell[3] += 1;
            };
            add(&mut sums[index]);
            if let (Some(outside), Some((left, top, right, bottom))) = (&mut outside_sums, left_out)
            {
                let (x, y) = (i64::from(x), i64::from(y));
                if !(left..right).contains(&x) || !(top..bottom).contains(&y) {
                    add(&mut outside[index]);
                }
            }
        }
        let means = |sums: &[[u64; 4]]| -> Vec<[u32; 3]> {
            sums.iter()
                .map(|sum| {
                    let count = sum[3].max(1);
                    [0, 1, 2].map(|channel| (sum[channel] / count) as u32)
                })
                .collect()
        };
        Self {
            size: (width, height),
            cells: means(&sums),
            outside: outside_sums.as_deref().map(means),
        }
    }

    /// The share of cells that differ from `before`, or all of them when the
    /// window changed size.
    fn changed_since(&self, before: &Self) -> f64 {
        Self::share_changed(self.size, &self.cells, before.size, &before.cells)
    }

    /// As [`Self::changed_since`], from only the pixels outside the area both
    /// pictures left out; all of them when either left none out.
    fn changed_outside(&self, before: &Self) -> f64 {
        match (&self.outside, &before.outside) {
            (Some(now), Some(then)) => Self::share_changed(self.size, now, before.size, then),
            _ => self.changed_since(before),
        }
    }

    fn share_changed(
        size: (u32, u32),
        cells: &[[u32; 3]],
        size_before: (u32, u32),
        before: &[[u32; 3]],
    ) -> f64 {
        if size != size_before || cells.is_empty() {
            return 1.0;
        }
        let changed = cells
            .iter()
            .zip(before)
            .filter(|(now, then)| {
                (0..3).any(|channel| now[channel].abs_diff(then[channel]) > PICTURE_TOLERANCE)
            })
            .count();
        changed as f64 / cells.len() as f64
    }
}

/// The titles of the windows a list of controls belongs to.
struct WindowTitles(Vec<(isize, String)>);

/// How a window without a title of its own, a popup, is named.
const POPUP_OVER: &str = "popup over ";

impl WindowTitles {
    fn of(controls: &[ElementNode]) -> Self {
        let mut titles: Vec<(isize, String)> = Vec::new();
        for control in controls {
            let root = window::root_window(control.owner_handle);
            if !titles.iter().any(|(handle, _)| *handle == root) {
                let mut title = window::window_title(HWND(root as *mut _));
                // A popup (an open menu) has no title of its own.
                if title.trim().is_empty()
                    && let Some(owner) = window::owner_of(root)
                {
                    title = format!(
                        "{POPUP_OVER}{:?}",
                        window::window_title(HWND(owner as *mut _))
                    );
                }
                titles.push((root, title));
            }
        }
        Self(titles)
    }

    /// The window's title, or [`POPUP_OVER`] and its owner's for a popup.
    fn of_control(&self, control: &ElementNode) -> &str {
        let root = window::root_window(control.owner_handle);
        self.0
            .iter()
            .find(|(handle, _)| *handle == root)
            .map_or("", |(_, title)| title.as_str())
    }
}

/// Lists the controls that came up, for acting on them without a Snapshot,
/// under the window each belongs to.
fn describe_new_controls(controls: &[ElementNode], titles: &WindowTitles) -> Option<String> {
    if controls.is_empty() {
        return None;
    }
    let mut report = String::from("New controls, ready for InvokeElement:");
    let mut window = None;
    for control in controls.iter().take(MAX_REPORTED_CONTROLS) {
        let title = titles.of_control(control);
        if window != Some(title) {
            report += &if title.starts_with(POPUP_OVER) {
                format!("\n in {title}:")
            } else {
                format!("\n in window {title:?}:")
            };
            window = Some(title);
        }
        report += "\n  ";
        report += &snapshot::control_line(control);
    }
    let more = controls.len().saturating_sub(MAX_REPORTED_CONTROLS);
    if more > 0 {
        report +=
            &format!("\n  (and {more} more; Snapshot the window with find or role for the rest)");
    }
    Some(report)
}

/// Said of a window acted on that closed, when nothing names it better.
const WINDOW_CLOSED: &str = "The window closed.";

const NO_TEXT_CHANGE: &str = "Window text: no change since the last Snapshot.";

/// Says which text appeared.
pub(super) fn combo_text(owner: isize) -> Option<Vec<String>> {
    let capture = snapshot::capture_window_with_ids(owner).ok()?;
    Some(window_text(capture.informative_nodes.iter(), &[], owner))
}

pub(super) fn combo_change(before: Option<Vec<String>>, after: Option<Vec<String>>) -> String {
    let (Some(before), Some(after)) = (before, after) else {
        return "\nCould not compare the surrounding window text.".into();
    };
    let added: Vec<_> = after
        .into_iter()
        .filter(|line| !before.contains(line))
        .collect();
    if added.is_empty() {
        String::new()
    } else {
        format!("\n{}", describe_new_text(&added))
    }
}

fn describe_new_text(new_text: &[String]) -> String {
    if new_text.is_empty() {
        return NO_TEXT_CHANGE.to_string();
    }
    let shown: Vec<String> = new_text
        .iter()
        .take(MAX_REPORTED_TEXT)
        .map(|text| {
            // On one line, as a Snapshot prints it, not with escaped breaks.
            let text = snapshot::display_name(text);
            format!("{:?}", text.chars().take(120).collect::<String>())
        })
        .collect();
    let more = new_text.len().saturating_sub(MAX_REPORTED_TEXT);
    let mut report = format!("Window text now showing: {}", shown.join(", "));
    if more > 0 {
        report += &format!(" (and {more} more; call Snapshot for the rest)");
    }
    report
}

/// [`invoke_one`], noting what it sent for an answer given without it, and
/// sending nothing once the call was answered so.
fn invoke_reported(
    element: &ElementNode,
    action: ElementAction,
    fallback_to_click: bool,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<(String, Step), String> {
    if !crate::deadline::may_send() {
        return Err(format!(
            "The call was answered before element {} was acted on. {NOT_SENT}",
            element.element_id
        ));
    }
    let outcome = invoke_one(element, action, fallback_to_click, before_post);
    let sent = match &outcome {
        Ok((_, step)) => step.sent,
        Err(error) => Delivery::of_error(error),
    };
    crate::deadline::sent(match sent {
        Delivery::Yes => Some(true),
        Delivery::No => Some(false),
        Delivery::Unknown => None,
    });
    outcome
}

/// Acts on one element.
fn invoke_one(
    element: &ElementNode,
    action: ElementAction,
    fallback_to_click: bool,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<(String, Step), String> {
    let has_action = SupportedAction::highest_priority(&element.supported_actions).is_some();
    if has_action || action != ElementAction::Auto || !fallback_to_click {
        let performed = semantic::perform_measured(element, action, before_post)?;
        crate::delivery::performed(&performed);
        return Ok((
            format!(
                "{} element {} ({:?}).{}",
                performed.action,
                element.element_id,
                element.name,
                performed.describe_unhinted()
            ),
            Step {
                element_id: element.element_id,
                sent: if performed.already {
                    Delivery::No
                } else {
                    Delivery::Yes
                },
                // A window or dialog that opened is an answer, too.
                confirmed: performed.state.is_some()
                    || performed.blocked
                    || !performed.opened.is_empty(),
                action: Some(performed.action),
                state: performed.state,
            },
        ));
    }
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let owner_bounds = window::get_window_rect(element.owner_handle)
        .ok_or_else(|| refuse("Element owner window is closed".to_string()))?;
    validate_fallback(element, owner_bounds).map_err(refuse)?;
    // Run the same window-state and occlusion checks a `label` click gets.
    // Passing `loc` below bypasses them, so they have to happen here.
    let (x, y) = support::validate_element_point(element).map_err(refuse)?;
    crate::background::ensure_input_allowed("The click fallback").map_err(refuse)?;
    click::click(ClickParams {
        loc: Some(ListOrString::List(vec![x, y])),
        label: None,
        button: Some(ClickButton::Left),
        clicks: Some(1),
        modifier: None,
    })?;
    Ok((
        format!("Clicked element {} fallback.", element.element_id),
        Step {
            sent: Delivery::Yes,
            action: Some("click"),
            ..Step::not_sent(element)
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ElementNode, SupportedAction};

    fn picture(width: u32, height: u32, paint: impl Fn(u32, u32) -> u8) -> Picture {
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            let value = paint(x, y);
            image::Rgba([value, value, value, 255])
        });
        Picture::from_image(&image)
    }

    #[test]
    fn exact_and_partial_list_names_need_search_but_row_ids_do_not() {
        let row = ElementNode {
            name: "KV-XH16ML".into(),
            automation_id: "ListViewItem-37".into(),
            list_view: Some(1),
            ..Default::default()
        };
        assert!(row_needs_search(&row, Some("KV-XH16")));
        assert!(row_needs_search(&row, Some("kv-xh16ml")));
        assert!(!row_needs_search(&row, Some("ListViewItem-37")));
        assert!(!row_needs_search(&ElementNode::default(), Some("KV")));
    }

    #[test]
    fn menu_path_rejects_siblings_and_uses_fresh_parent_ids() {
        let parent = ElementNode {
            element_id: 1,
            name: "File".into(),
            control_type: "menuitem".into(),
            ..Default::default()
        };
        let fresh = ElementNode {
            element_id: 11,
            ..parent.clone()
        };
        let sibling = ElementNode {
            element_id: 12,
            name: "View".into(),
            ..fresh.clone()
        };
        let child = ElementNode {
            element_id: 13,
            parent_id: Some(11),
            name: "Open".into(),
            ..fresh.clone()
        };
        let nodes = [fresh, sibling, child];
        assert!(!in_submenu(&nodes[1], &parent, &[], &nodes));
        assert!(in_submenu(&nodes[2], &parent, &[], &nodes));
    }

    #[test]
    fn a_blinking_caret_is_no_change_and_a_new_page_is() {
        let before = picture(320, 240, |_, _| 255);
        // A caret: one pixel wide, a few high.
        let caret = picture(320, 240, |x, y| {
            if x == 40 && (20..34).contains(&y) {
                0
            } else {
                255
            }
        });
        assert!(caret.changed_since(&before) < PICTURE_CHANGE_SHARE);
        // Another page: a dark half.
        let page = picture(320, 240, |x, _| if x < 160 { 30 } else { 255 });
        assert!(page.changed_since(&before) >= PICTURE_CHANGE_SHARE);
    }

    #[test]
    fn a_rows_own_repainting_is_left_out_but_a_neighbour_in_its_cells_is_not() {
        let measure = |paint: &dyn Fn(u32, u32) -> u8| {
            let image = image::RgbaImage::from_fn(320, 320, |x, y| {
                let value = paint(x, y);
                image::Rgba([value, value, value, 255])
            });
            // The row: x 10..300, y 100..110, cutting through cells.
            Picture::measure(&image, (0, 0, 320, 320), Some((10, 100, 300, 110)))
        };
        let before = measure(&|_, _| 255);
        // The row highlighted.
        let highlighted = measure(&|x, y| {
            if (10..300).contains(&x) && (100..110).contains(&y) {
                0
            } else {
                255
            }
        });
        assert!(highlighted.changed_since(&before) >= PICTURE_CHANGE_SHARE);
        assert!(highlighted.changed_outside(&before) < PICTURE_CHANGE_SHARE);
        // A control just below the row, sharing its cells, changed.
        let neighbour = measure(&|x, y| {
            if (10..300).contains(&x) && (110..112).contains(&y) {
                0
            } else {
                255
            }
        });
        assert!(neighbour.changed_outside(&before) >= PICTURE_CHANGE_SHARE);
    }

    #[test]
    fn a_window_of_another_size_has_changed() {
        let before = picture(100, 100, |_, _| 255);
        let after = picture(120, 100, |_, _| 255);
        assert_eq!(after.changed_since(&before), 1.0);
    }

    #[test]
    fn only_actions_without_state_need_a_picture() {
        let node = |actions: Vec<SupportedAction>| ElementNode {
            supported_actions: actions,
            ..Default::default()
        };
        assert!(reads_back_nothing(
            ElementAction::DoubleClick,
            &node(vec![SupportedAction::SelectionItem])
        ));
        assert!(reads_back_nothing(
            ElementAction::Auto,
            &node(vec![SupportedAction::Invoke])
        ));
        assert!(!reads_back_nothing(
            ElementAction::Auto,
            &node(vec![SupportedAction::Toggle])
        ));
        assert!(!reads_back_nothing(
            ElementAction::Expand,
            &node(vec![SupportedAction::ExpandCollapse])
        ));
    }

    #[test]
    fn candidates_of_one_name_are_told_apart_by_id_and_place() {
        let node = ElementNode {
            element_id: 7,
            control_type: "button".to_string(),
            name: "Close".to_string(),
            automation_id: "_buttonClose".to_string(),
            center: (10, 20),
            ..Default::default()
        };
        assert_eq!(
            candidate_line(&node),
            "id=7 button \"Close\" #_buttonClose at (10,20)"
        );
    }

    #[test]
    fn a_dialog_is_described_by_its_text_and_buttons() {
        let dialog = crate::win32_tree::Dialog {
            handle: 1,
            pid: 2,
            title: "App".to_string(),
            text: "x".repeat(MAX_DIALOG_TEXT + 5),
            buttons: vec!["OK".to_string(), "Cancel".to_string()],
        };
        let line = describe_dialog(&dialog);
        assert!(line.starts_with("Dialog \"App\" says \"xxx"), "{line}");
        assert!(line.contains("x...\""), "{line}");
        assert!(
            line.ends_with(", with buttons \"OK\", \"Cancel\"."),
            "{line}"
        );
    }

    #[test]
    fn an_owned_popup_menu_item_does_not_override_a_dialog() {
        assert!(matches!(
            ClosureWatch::owned("CustomPopup", true, true),
            Some(ClosureWatch::Menu)
        ));
        assert!(matches!(
            ClosureWatch::owned("CustomPopup", false, true),
            Some(ClosureWatch::Dialog)
        ));
        assert!(matches!(
            ClosureWatch::owned("#32770", true, true),
            Some(ClosureWatch::Dialog)
        ));
        assert!(ClosureWatch::owned("CustomPopup", true, false).is_none());
    }

    #[test]
    #[ignore = "requires a Windows desktop session; run with --ignored"]
    fn only_the_owned_popup_gets_menu_patience_for_a_menuitem() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::w;

        let create = |style, owner| unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("InvokeElement closure fixture"),
                style | WS_VISIBLE,
                25,
                25,
                100,
                100,
                owner,
                None,
                None,
                None,
            )
            .expect("could not create closure fixture")
        };
        let normal = create(WS_OVERLAPPEDWINDOW, None);
        let popup = create(WS_POPUP, Some(normal));
        let item = element((0, 0, 10, 10), (5, 5));
        let normal_watch = ClosureWatch::before(normal.0 as isize, &item);
        let popup_watch = ClosureWatch::before(popup.0 as isize, &item);
        unsafe {
            DestroyWindow(popup).expect("could not close popup fixture");
            DestroyWindow(normal).expect("could not close owner fixture");
        }
        assert!(normal_watch.is_none());
        assert!(matches!(popup_watch, Some(ClosureWatch::Menu)));
        assert!(ClosureWatch::before(popup.0 as isize, &item).is_none());
    }

    #[test]
    fn double_click_budgets_include_lookup_and_observation() {
        let params = InvokeElementParams {
            action: Some(ElementAction::DoubleClick),
            ..Default::default()
        };
        assert!(params.has_wait());
        assert!(!InvokeElementParams::default().has_wait());
    }

    #[test]
    fn invalid_window_waits_are_rejected_before_delivery() {
        for args in [
            json!({"element_id":1, "wait_for_window":"  "}),
            json!({"element_ids":[1,2],"wait_for_window":"Done"}),
        ] {
            let err = invoke_element(serde_json::from_value(args).unwrap()).unwrap_err();
            assert!(
                err.contains("wait_for_window") && err.contains(NOT_SENT),
                "{err}"
            );
        }
    }

    #[test]
    fn a_menu_item_named_like_its_dialog_does_not_say_it_opened() {
        let acted = r#"invoke element 7 ("Save As")."#;
        assert!(!names_opened(acted, "Save As"));
        let opened = semantic::describe_opened(&["Save As".to_string(), "Other".to_string()]);
        assert!(names_opened(&opened, "Save As"));
        assert!(names_opened(&format!("{acted} {opened}"), "Other"));
        assert!(!names_opened(&opened, "Save"));
    }

    fn element(bounds: (i32, i32, i32, i32), center: (i32, i32)) -> ElementNode {
        ElementNode {
            element_id: 1,
            parent_id: None,
            owner_handle: 10,
            runtime_id: vec![42, 7],
            automation_id: "settings".to_string(),
            supported_actions: Vec::new(),
            name: "Settings".to_string(),
            control_type: "menuitem".to_string(),
            center,
            bounding_box: bounds,
            has_focus: false,
            ..Default::default()
        }
    }

    #[test]
    fn a_disabled_control_is_named_instead_of_reported_missing() {
        assert!(refuse_disabled(&[]).is_ok());
        let greyed = element((0, 0, 10, 10), (5, 5));
        let error = refuse_disabled(&[&greyed]).unwrap_err();
        assert!(error.contains("is disabled"), "{error}");
        assert!(error.contains("\"Settings\""), "{error}");
        assert!(
            error.ends_with(NOT_SENT) || error.contains(NOT_SENT),
            "{error}"
        );
    }

    #[test]
    fn semantic_action_uses_documented_priority() {
        assert_eq!(
            SupportedAction::highest_priority(&[
                SupportedAction::ExpandCollapse,
                SupportedAction::SelectionItem,
                SupportedAction::Invoke,
            ]),
            Some(SupportedAction::Invoke)
        );
    }

    #[test]
    fn window_text_keeps_one_windows_readable_names_once() {
        let mut result = element((0, 0, 10, 10), (5, 5));
        result.name = "72".to_string();
        let repeated = result.clone();
        let mut glyph = result.clone();
        glyph.name = "\u{e0e3}".to_string();
        let mut other_window = result.clone();
        other_window.owner_handle = 11;
        other_window.name = "elsewhere".to_string();
        let nodes = [result, repeated, glyph, other_window];
        let values = [(10, "typed".to_string()), (11, "not ours".to_string())];
        assert_eq!(
            window_text(nodes.iter(), &values, 10),
            vec!["72".to_string(), "typed".to_string()]
        );
    }

    #[test]
    fn fallback_requires_center_inside_element_and_owner() {
        let node = element((10, 10, 30, 30), (20, 20));
        assert!(validate_fallback(&node, (0, 0, 100, 100)).is_ok());
        assert_eq!(
            validate_fallback(&node, (21, 21, 100, 100)).unwrap_err(),
            "Element center is outside the current owner window"
        );
    }

    #[test]
    fn combo_changes_only_report_new_lines() {
        let old = Some(vec!["Model".to_string()]);
        assert_eq!(combo_change(old.clone(), old.clone()), "");
        let message = combo_change(
            old,
            Some(vec!["Model".into(), "Launch another editor".into()]),
        );
        assert!(message.contains("Launch another editor") && !message.contains("Model"));
    }

    #[test]
    fn an_enabled_control_in_another_window_does_not_hide_new_text() {
        let known = ElementNode {
            owner_handle: 1,
            control_type: "button".into(),
            name: "Done".into(),
            ..Default::default()
        };
        let shown = ElementNode {
            owner_handle: 2,
            ..known.clone()
        };
        let before = state::DesktopState {
            interactive_nodes: vec![known.clone()],
            ..Default::default()
        };
        assert!(was_usable(&before, &known));
        assert!(!was_usable(&before, &shown));
    }

    #[test]
    fn new_controls_are_those_the_window_did_not_have_listed_once() {
        let control = |owner: isize, name: &str, center: (i32, i32)| ElementNode {
            owner_handle: owner,
            control_type: "menuitem".into(),
            name: name.into(),
            center,
            ..Default::default()
        };
        let before = state::DesktopState {
            interactive_nodes: vec![control(1, "File", (10, 10))],
            ..Default::default()
        };
        let now = [
            control(1, "File", (10, 10)),
            control(1, "Save", (20, 40)),
            // The menu's own window lists the same item again.
            control(2, "Save", (20, 40)),
            control(2, "Open", (20, 20)),
            // Named like a known control, but in another window.
            control(2, "File", (20, 60)),
            control(2, "", (20, 80)),
            ElementNode {
                automation_id: "Pin".into(),
                ..control(2, "", (20, 100))
            },
        ];
        let names: Vec<_> = new_controls(now.iter(), Some(&before))
            .into_iter()
            .map(|control| (control.owner_handle, control.name))
            .collect();
        assert_eq!(
            names,
            [
                (1, "Save".into()),
                (2, "Open".into()),
                (2, "File".into()),
                (2, "".into())
            ]
        );
    }

    #[test]
    fn controls_of_a_window_read_in_part_before_are_not_new() {
        let control = |owner: isize, name: &str| ElementNode {
            owner_handle: owner,
            control_type: "button".into(),
            name: name.into(),
            ..Default::default()
        };
        let before = state::DesktopState {
            windows: vec![1],
            partly_read: vec![1],
            interactive_nodes: vec![control(1, "OK")],
            ..Default::default()
        };
        let now = [control(1, "OK"), control(1, "Insert"), control(2, "Close")];
        let names: Vec<_> = new_controls(now.iter(), Some(&before))
            .into_iter()
            .map(|control| control.name)
            .collect();
        assert_eq!(names, ["Close"]);
    }

    #[test]
    fn a_control_read_through_window_messages_is_found_by_its_place() {
        let read_by_uia = ElementNode {
            owner_handle: 1,
            control_type: "combobox".into(),
            automation_id: "filter".into(),
            bounding_box: (10, 10, 50, 20),
            ..Default::default()
        };
        let before = state::DesktopState {
            interactive_nodes: vec![read_by_uia],
            ..Default::default()
        };
        // Read through window messages: no automation id, and the label
        // beside it as its name.
        let message_read = |bounding_box| ElementNode {
            owner_handle: 1,
            control_type: "combobox".into(),
            name: "Filter".into(),
            runtime_id: vec![0x5732_3332, 7],
            bounding_box,
            ..Default::default()
        };
        let now = [
            message_read((10, 10, 50, 20)),
            message_read((10, 40, 50, 20)),
        ];
        let places: Vec<_> = new_controls(now.iter(), Some(&before))
            .into_iter()
            .map(|control| control.bounding_box)
            .collect();
        assert_eq!(places, [(10, 40, 50, 20)]);
    }

    #[test]
    fn find_prefers_the_control_it_names_whole_and_lists_one_control_once() {
        let control = |id: u64, owner: isize, kind: &str, name: &str, y: i32| ElementNode {
            element_id: id,
            owner_handle: owner,
            control_type: kind.into(),
            name: name.into(),
            center: (10, y),
            ..Default::default()
        };
        let nodes = [
            control(1, 1, "menuitem", "保存", 10),
            control(2, 1, "menuitem", "名前を付けて保存", 20),
            // The same item, listed again under the menu's own window.
            control(3, 2, "menuitem", "保存", 10),
            control(4, 1, "button", "保存", 30),
        ];
        let ids = |find: Option<&str>, role: Option<&str>| -> Vec<u64> {
            fitting(nodes.iter(), find, role)
                .iter()
                .map(|node| node.element_id)
                .collect()
        };
        assert_eq!(ids(Some("保存"), Some("MenuItem")), [1]);
        assert_eq!(ids(Some("保存"), None), [1, 4]);
        assert_eq!(ids(Some("名前"), None), [2]);
        assert_eq!(ids(None, Some("button")), [4]);
        assert!(ids(Some("印刷"), None).is_empty());
    }

    #[test]
    fn find_fits_a_name_as_a_snapshot_prints_it() {
        let node = |id: u64, name: &str| ElementNode {
            element_id: id,
            control_type: "treeitem".into(),
            name: name.into(),
            ..Default::default()
        };
        // Spaces run together and line breaks become one space in print.
        let nodes = [node(1, "[0]  KV-1"), node(2, " Line one\r\nline two")];
        let ids = |find: &str| -> Vec<u64> {
            fitting(nodes.iter(), Some(find), None)
                .iter()
                .map(|node| node.element_id)
                .collect()
        };
        assert_eq!(ids("[0] KV-1"), [1]);
        assert_eq!(ids("one line two"), [2]);
        assert_eq!(ids("Line one line two"), [2]);
    }

    #[test]
    fn a_window_read_only_in_part_chooses_nothing_but_lists_what_fits() {
        let node = |id: u64, name: &str| ElementNode {
            element_id: id,
            control_type: "button".into(),
            name: name.into(),
            ..Default::default()
        };
        let save_as = node(7, "Save As");
        assert_eq!(choose(&[&save_as], true, "element_id"), Ok(7));
        let error = choose(&[&save_as], false, "label").unwrap_err();
        assert!(error.contains("ran out of time"), "{error}");
        assert!(error.contains("Pass the label of the one meant"), "{error}");
        assert!(error.contains("id=7 button \"Save As\""), "{error}");
        assert!(
            choose(&[], false, "element_id")
                .unwrap_err()
                .contains("timeout_ms")
        );
        let many: Vec<ElementNode> = (0..12).map(|id| node(id, "Item")).collect();
        let refs: Vec<&ElementNode> = many.iter().collect();
        let error = choose(&refs, true, "element_id").unwrap_err();
        assert!(error.starts_with("12 controls fit"), "{error}");
        assert!(
            error.contains("pass the element_id of the one meant"),
            "{error}"
        );
        assert!(
            error.ends_with("(and 2 more; narrow find or role)"),
            "{error}"
        );
        let error = choose(&refs, true, "label").unwrap_err();
        assert!(error.contains("pass the label of the one meant"), "{error}");
    }

    #[test]
    fn an_empty_find_or_ids_with_find_are_refused_before_reading_any_window() {
        let refused = |params: InvokeElementParams| match act(params) {
            Err(outcome) => outcome.message,
            Ok(_) => panic!("acted"),
        };
        let blank = refused(InvokeElementParams {
            find: Some("  ".into()),
            ..Default::default()
        });
        assert_eq!(blank, "find is empty");
        let both = refused(InvokeElementParams {
            element_id: Some(1),
            role: Some("button".into()),
            ..Default::default()
        });
        assert_eq!(both, "Pass element ids or find/role, not both");
        let window = refused(InvokeElementParams {
            window: Some("Notepad".into()),
            ..Default::default()
        });
        assert!(window.starts_with("window picks where"), "{window}");
    }
}
