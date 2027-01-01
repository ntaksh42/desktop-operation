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
    /// as "Loading", in the title of an open window either.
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

/// Which window each of several candidates is in, when they are not all in
/// one, and whether another window covers it there.
fn candidate_place(node: &ElementNode, candidates: &[&ElementNode]) -> String {
    if candidates
        .iter()
        .all(|other| other.owner_handle == node.owner_handle)
    {
        return String::new();
    }
    let popup = window::is_captionless_popup(node.owner_handle);
    let (x, y) = node.center;
    format!(
        " in {}{:?}{}",
        if popup { "the open list or popup " } else { "" },
        window::shown_name(node.owner_handle),
        if window::is_point_occluded(x, y, node.owner_handle) {
            " [covered]"
        } else {
            ""
        }
    )
}

/// The one among `candidates` that is an item of an open drop-down list, when
/// every other is the same item again: listed by the window the list belongs
/// to, at the same place under the list.
fn in_open_list<'a>(candidates: &[&'a ElementNode]) -> Option<&'a ElementNode> {
    let mut in_popup = candidates
        .iter()
        .copied()
        .filter(|node| window::is_captionless_popup(node.owner_handle));
    let item = in_popup.next().filter(|_| in_popup.next().is_none())?;
    let (left, top, right, bottom) = item.bounding_box;
    candidates
        .iter()
        .filter(|node| node.element_id != item.element_id)
        .all(|node| {
            let (x, y) = node.center;
            node.control_type == "listitem"
                && item.control_type == "listitem"
                && node.name == item.name
                && window::process_id(node.owner_handle) == window::process_id(item.owner_handle)
                && (left..right).contains(&x)
                && (top..bottom).contains(&y)
        })
        .then_some(item)
}

/// The controls of a capture that tell where in a tree another one is.
fn all_nodes(capture: &snapshot::SnapshotResult) -> Vec<&ElementNode> {
    capture
        .interactive_nodes
        .iter()
        .chain(&capture.scrollable_nodes)
        .chain(&capture.informative_nodes)
        .collect()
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
    /// Fuzzy window title for find or role, or the window loc is in (for
    /// background input on custom-drawn surfaces without a Snapshot). Defaults
    /// to the window of the latest Snapshot.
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
        if self.window.is_some() && !by_name && (!has_location || label.is_some()) {
            return Err(
                "window picks where find and role look, or which window loc is in; pass find/role or loc with it"
                    .to_string(),
            );
        }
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
                let result = choose(&matches, &[], fresh.actionable_complete, id_parameter)
                    .and_then(|id| {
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
            .and_then(|()| {
                choose(
                    &fit,
                    &all_nodes(&capture),
                    capture.actionable_complete,
                    id_parameter,
                )
            })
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
            choose(
                &fit,
                &all_nodes(&capture),
                capture.actionable_complete,
                id_parameter,
            )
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
        choose(
            &fit,
            &all_nodes(&capture),
            capture.actionable_complete,
            id_parameter,
        )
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
/// the one whose whole name is `find`, so then none is. Tree items of one name
/// are listed with the branch each is in, found among the window's `nodes`.
fn choose(
    fit: &[&ElementNode],
    nodes: &[&ElementNode],
    complete: bool,
    id_parameter: &str,
) -> Result<u64, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    match fit {
        // A window not read to the end can hold another control that fits,
        // or the one whose whole name is `find`.
        [only] if complete => Ok(only.element_id),
        _ if complete && let Some(item) = in_open_list(fit) => Ok(item.element_id),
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
                message += &candidate_place(node, candidates);
                message += &snapshot::branch_note(node, candidates, nodes);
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
    /// When a click was posted that nothing was seen of yet.
    #[serde(skip)]
    posted: Option<Instant>,
}

impl Step {
    fn not_sent(element: &ElementNode) -> Self {
        Self {
            element_id: element.element_id,
            sent: Delivery::No,
            confirmed: false,
            action: None,
            state: None,
            posted: None,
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

/// The popups of the process `pid` shown now, the topmost first.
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

/// The windows of process `pid` on screen, in an order that does not change
/// with the one in front.
fn shown_windows(pid: u32) -> Vec<isize> {
    let mut shown: Vec<isize> = window::all_top_level()
        .into_iter()
        .filter(|&handle| window::is_shown(handle) && window::process_id(handle) == pid)
        .collect();
    shown.sort_unstable();
    shown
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
/// opened none of its own, or the item is not the only one of that name; an
/// error when the item is there but greyed out.
fn popup_item(
    name: &str,
    expected: &str,
    parent: &ElementNode,
    shown_before: &[isize],
    pid: u32,
) -> Option<Result<ElementNode, String>> {
    shown_popups(pid)
        .into_iter()
        .filter(|&handle| is_popup_of(handle, parent, shown_before))
        .find_map(|handle| {
            let capture = snapshot::capture_popup_with_ids(handle).ok()?;
            let named = |nodes: &[ElementNode]| -> Vec<ElementNode> {
                fitting(nodes.iter(), Some(name), Some("menuitem"))
                    .into_iter()
                    .filter(|node| snapshot::display_name(&node.name).to_lowercase() == expected)
                    .cloned()
                    .collect()
            };
            match &named(&capture.interactive_nodes)[..] {
                [only] if capture.actionable_complete => Some(Ok(only.clone())),
                [] => named(&capture.informative_nodes)
                    .iter()
                    .any(|node| node.disabled)
                    .then(|| Err(disabled_item(name, Some(parent)))),
                _ => None,
            }
        })
}

/// Normalizes a menu item name by removing Windows access-key markers (`&`
/// prefixes and trailing `(&X)` / `（&X）`) while keeping doubled `&&`.
fn strip_access_key(name: &str) -> String {
    let trimmed = name.trim_end();
    let without_suffix = [("(&", ')'), ("（&", '）')]
        .into_iter()
        .find_map(|(open, close)| {
            let body = trimmed.strip_suffix(close)?;
            let (head, marker) = body.rsplit_once(open)?;
            let mut chars = marker.chars();
            let key = chars.next()?;
            (key.is_ascii_alphanumeric() && chars.next().is_none()).then_some(head.trim_end())
        })
        .unwrap_or(trimmed);
    let mut out = String::with_capacity(without_suffix.len());
    let mut chars = without_suffix.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
            continue;
        }
        out.push(ch);
    }
    snapshot::display_name(&out).to_lowercase()
}

/// Interactive menu items that belong to the level currently being searched.
fn menu_level_items<'a>(
    nodes: &'a [ElementNode],
    in_opened: bool,
    root: Option<(isize, u32)>,
    parent: Option<(&ElementNode, &[isize])>,
) -> Vec<&'a ElementNode> {
    let found: Vec<_> = nodes
        .iter()
        .filter(|node| {
            node.control_type == "menuitem"
                && (!in_opened || opened::includes(node.owner_handle))
                && root.is_none_or(|(_, pid)| window::process_id(node.owner_handle) == pid)
                && parent.is_none_or(|(parent, shown_before)| {
                    in_submenu(node, parent, shown_before, nodes)
                })
        })
        .collect();
    match parent {
        Some((parent, _)) => in_opened_level(found, parent),
        None => found,
    }
}

/// Explains a missing menu item with the items read at that level, leading
/// with a unique access-key-only match when there is one, without choosing it.
fn missing_menu_item_error(
    name: &str,
    items: &[&ElementNode],
    complete: bool,
    has_parent: bool,
) -> String {
    let normalized = strip_access_key(name);
    let access_key_matches: Vec<_> = if !normalized.is_empty() {
        items
            .iter()
            .copied()
            .filter(|node| strip_access_key(&node.name) == normalized)
            .collect()
    } else {
        Vec::new()
    };
    let mut message = if complete {
        format!("Menu item {name:?} was not found at this level.")
    } else {
        format!("Menu item {name:?} was not found among the items read at this level.")
    };
    if let [only] = access_key_matches.as_slice() {
        message.push_str(&format!(
            " Closest match (differs only by access key):\n  {}",
            snapshot::control_line(only)
        ));
    }
    if !items.is_empty() {
        let shown: Vec<_> = items
            .iter()
            .take(MAX_REPORTED_CONTROLS)
            .map(|node| format!("\n  {}", snapshot::control_line(node)))
            .collect();
        message.push_str(" Available items:");
        message.push_str(&shown.concat());
        if items.len() > MAX_REPORTED_CONTROLS {
            message.push_str(&format!(
                "\n  ... ({} more items omitted)",
                items.len() - MAX_REPORTED_CONTROLS
            ));
        }
    }
    if has_parent {
        message.push_str(
            " The opened menu stays open; invoke an item id above or press Escape to close it.",
        );
    }
    format!("{message} {NOT_SENT}")
}

/// Says that a menu item is there but greyed out, and what was left open on
/// the way to it.
fn disabled_item(name: &str, parent: Option<&ElementNode>) -> String {
    let open = parent.map_or_else(String::new, |parent| {
        format!(
            " The menu {:?} above it was opened for it and is still open.",
            snapshot::display_name(&parent.name)
        )
    });
    format!(
        "The menu item {name:?} is there but disabled (greyed out), so it was not chosen; \
         something else, such as a selection, has to enable it first.{open} {NOT_SENT}"
    )
}

/// The candidates that can be meant among items of one name below `parent`:
/// those in the popup it opened, when it opened one. The window it belongs to
/// can list the same item again, under the popup and covered by it.
fn in_opened_level<'a>(
    candidates: Vec<&'a ElementNode>,
    parent: &ElementNode,
) -> Vec<&'a ElementNode> {
    let in_popup: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|node| node.owner_handle != parent.owner_handle)
        .collect();
    if in_popup.is_empty() {
        candidates
    } else {
        in_popup
    }
}

/// How long after expanding a parent menu item `menu_item` polls popup windows
/// before falling back to scanning the whole parent window.
const POPUP_LOOKUP_WAIT: Duration = Duration::from_millis(250);

/// The level-1 menu item `name` from the recent kept read of `window`, when
/// that read is fresh, complete, and names exactly one matching item.
fn menu_item_from_recent_read(window: &str, name: &str) -> Option<ElementNode> {
    let expected = snapshot::display_name(name).to_lowercase();
    let in_opened = opened::is_reference(Some(window));
    let kept = snapshot::recent_read_of(Some(window))?;
    let found: Vec<_> = fitting(kept.interactive_nodes.iter(), Some(name), Some("menuitem"))
        .into_iter()
        .filter(|node| {
            snapshot::display_name(&node.name).to_lowercase() == expected
                && (!in_opened || opened::includes(node.owner_handle))
        })
        .collect();
    match found.as_slice() {
        [only] if window::exists(only.owner_handle) => Some((*only).clone()),
        _ => None,
    }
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
    let started = Instant::now();
    let popup_deadline = started + POPUP_LOOKUP_WAIT;
    let deadline = started + Duration::from_millis(650);
    loop {
        if !in_opened
            && let Some(((parent, shown_before), (handle, pid))) = parent.zip(root)
            && window::process_id(handle) == pid
        {
            if let Some(item) = popup_item(name, &expected, parent, shown_before, pid) {
                return item;
            }
            let has_popup = shown_popups(pid)
                .into_iter()
                .any(|popup| is_popup_of(popup, parent, shown_before));
            if !has_popup && Instant::now() < popup_deadline {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
        }
        let capture = snapshot::capture_named_window_with_ids(Some(window))
            .map_err(|e| format!("{e}. {NOT_SENT}"))?;
        if let Some((handle, pid)) = root
            && (!capture.scanned_windows.contains(&handle) || window::process_id(handle) != pid)
        {
            return Err(format!("The original menu window changed. {NOT_SENT}"));
        }
        let named = |nodes: &'_ [ElementNode]| -> Vec<usize> {
            let found = fitting(nodes.iter(), Some(name), Some("menuitem"));
            let found: Vec<_> = found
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
            let found = match parent {
                Some((parent, _)) => in_opened_level(found, parent),
                None => found,
            };
            found
                .iter()
                .filter_map(|node| nodes.iter().position(|other| std::ptr::eq(other, *node)))
                .collect()
        };
        let exact: Vec<_> = named(&capture.interactive_nodes)
            .into_iter()
            .map(|index| &capture.interactive_nodes[index])
            .collect();
        if exact.is_empty()
            && named(&capture.informative_nodes)
                .into_iter()
                .any(|index| capture.informative_nodes[index].disabled)
        {
            return Err(disabled_item(name, parent.map(|(parent, _)| parent)));
        }
        if !exact.is_empty() || parent.is_none() || Instant::now() >= deadline {
            if exact.is_empty() {
                let level_items =
                    menu_level_items(&capture.interactive_nodes, in_opened, root, parent);
                if level_items.is_empty()
                    && let Some(((parent_item, shown_before), (_, pid))) = parent.zip(root)
                    && let Some(popup_capture) = shown_popups(pid)
                        .into_iter()
                        .find(|&handle| is_popup_of(handle, parent_item, shown_before))
                        .and_then(|handle| snapshot::capture_popup_with_ids(handle).ok())
                {
                    let popup_items: Vec<_> = popup_capture
                        .interactive_nodes
                        .iter()
                        .filter(|node| node.control_type == "menuitem")
                        .collect();
                    let error = missing_menu_item_error(
                        name,
                        &popup_items,
                        popup_capture.actionable_complete,
                        true,
                    );
                    snapshot::retain_popup_observation(popup_capture);
                    return Err(error);
                }
                let error = missing_menu_item_error(
                    name,
                    &level_items,
                    capture.actionable_complete,
                    parent.is_some(),
                );
                snapshot::retain_observation(capture);
                return Err(error);
            }
            let id = choose(&exact, &[], capture.actionable_complete, "element_id");
            snapshot::retain_observation(capture);
            return state::resolve_element(id?).map_err(|e| format!("{e}. {NOT_SENT}"));
        }
        std::thread::sleep(Duration::from_millis(35));
    }
}

/// Reads the popup menu that expanding `item` opened, when it exposes menu
/// items. Menu items wait briefly for the popup to appear; other controls are
/// checked immediately so expanding a tree item adds no wait.
fn popup_menu_capture(
    item: &ElementNode,
    shown_before: &[isize],
    patience: Duration,
) -> Option<snapshot::SnapshotResult> {
    let pid = window::process_id(item.owner_handle);
    let mut popup = None;
    let wait = if item.control_type == "menuitem" {
        patience.min(SUBMENU_PATIENCE)
    } else {
        Duration::ZERO
    };
    let mut find = || {
        popup = shown_popups(pid)
            .into_iter()
            .find(|&handle| is_popup_of(handle, item, shown_before));
        popup.is_some()
    };
    if !find() && !wait.is_zero() {
        poll_until(wait, find);
    }
    let capture = snapshot::capture_popup_with_ids(popup?).ok()?;
    let has_menu_items = capture
        .interactive_nodes
        .iter()
        .chain(&capture.informative_nodes)
        .any(|node| node.control_type == "menuitem");
    has_menu_items.then_some(capture)
}

/// How long the last item of a menu path gets to open a menu of its own.
const SUBMENU_PATIENCE: Duration = Duration::from_millis(600);

/// The items of the menu that choosing `item` opened, when it opened one
/// rather than carry out a command. Choosing one is left to the caller.
fn opened_submenu(item: &ElementNode, shown_before: &[isize]) -> Option<String> {
    let pid = window::process_id(item.owner_handle);
    let mut popup = None;
    poll_until(SUBMENU_PATIENCE, || {
        popup = shown_popups(pid)
            .into_iter()
            .find(|&handle| is_popup_of(handle, item, shown_before));
        // The menu closes when the item was a command.
        popup.is_some() || !window::is_shown(item.owner_handle)
    });
    let capture = snapshot::capture_popup_with_ids(popup?).ok()?;
    let items: Vec<_> = capture
        .interactive_nodes
        .iter()
        .filter(|node| node.control_type == "menuitem")
        .take(MAX_REPORTED_CONTROLS)
        .map(|node| format!("\n  {}", snapshot::control_line(node)))
        .collect();
    snapshot::retain_observation(capture);
    if items.is_empty() {
        return None;
    }
    crate::delivery::seen_after_all();
    Some(format!(
        " {:?} is a menu of its own and is now open; none of its items was chosen. Choose one by \
         id, or with its name at the end of the path:{}",
        snapshot::display_name(&item.name),
        items.concat()
    ))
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
        let act = |item: ElementNode| -> Result<(ElementNode, Vec<isize>, String), String> {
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
            let mut message = invoke_element(InvokeElementParams {
                node: Some(Box::new(item.clone())),
                action: Some(action),
                report_text: Some(BoolOrString::Bool(false)),
                ..Default::default()
            })?;
            if level + 1 == path.len()
                && item
                    .supported_actions
                    .contains(&SupportedAction::ExpandCollapse)
                && let Some(items) = opened_submenu(&item, &shown_before)
            {
                message += &items;
            }
            Ok((item, shown_before, message))
        };
        let recent = (level == 0)
            .then(|| menu_item_from_recent_read(window, name))
            .flatten();
        let result = match recent {
            Some(item) => match act(item) {
                Err(error) if Delivery::of_error(&error) == Delivery::No => {
                    menu_item(window, name, root, opened_by).and_then(act)
                }
                other => other,
            },
            None => menu_item(window, name, root, opened_by).and_then(act),
        }
        .map(|(item, shown_before, message)| {
            if root.is_none() {
                root = Some((item.owner_handle, window::process_id(item.owner_handle)));
            }
            parent = Some((item, shown_before));
            message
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
    /// Open drop-down lists an item was chosen in, each with its combo box.
    drop_downs: Vec<(isize, Option<ElementNode>)>,
    /// The application's window behind the menu the last item was chosen in.
    menu_app: Option<MenuApp>,
    /// Last expanded element and the popups shown before expanding it.
    expand_popup: Option<(ElementNode, Vec<isize>)>,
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
    started: Instant,
    /// The window after a press, and when that was posted.
    picture_after: Option<(Instant, Picture)>,
    /// Whether that picture was seen to change by more than a little.
    picture_changed: bool,
    /// Other visible windows of the same process before the action, checked
    /// only when the acted-on window itself showed no change.
    other_windows_before: Vec<(isize, String, Picture)>,
    /// The row or item double-clicked, when that was the action.
    double_clicked: Option<ElementNode>,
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

/// The combo box whose open list the popup `list` is, among the controls read
/// last: the one the list is attached to, or else the only open one.
fn combo_of_list(list: isize) -> Option<ElementNode> {
    const NEAR: i32 = 8;
    let (left, top, _, height) = window::get_window_rect(list)?;
    let pid = window::process_id(list);
    let state = state::combined_state()?;
    let combos: Vec<_> = state
        .interactive_nodes
        .iter()
        .filter(|node| {
            node.control_type == "combobox" && window::process_id(node.owner_handle) == pid
        })
        .collect();
    let attached = combos.iter().find(|combo| {
        let (box_left, box_top, _, box_bottom) = combo.bounding_box;
        (box_left - left).abs() <= NEAR
            && ((top - box_bottom).abs() <= NEAR || (top + height - box_top).abs() <= NEAR)
    });
    let mut open = combos
        .iter()
        .filter(|combo| combo.states.contains(&"expanded"));
    let only_open = open.next().filter(|_| open.next().is_none());
    attached.or(only_open).map(|combo| (*combo).clone())
}

/// The application's window behind an open menu, as it was before one of the
/// menu's items was chosen.
struct MenuApp {
    window: isize,
    title: String,
    picture: Option<Picture>,
    /// Its latest Snapshot, when that read it whole.
    kept: Option<state::DesktopState>,
}

impl MenuApp {
    fn behind(menu: isize) -> Option<Self> {
        let mut window = menu;
        // A submenu belongs to the menu it opened from.
        for _ in 0..8 {
            if !window::is_captionless_popup(window) {
                break;
            }
            match window::owner_of(window) {
                Some(owner) => window = owner,
                None => break,
            }
        }
        if window == menu || !window::is_shown(window) {
            window = window::titled_windows_of(window::process_id(menu))
                .iter()
                .map(|shown| shown.handle)
                .find(|&shown| shown != menu && window::is_enabled(shown))?;
        }
        Some(Self {
            window,
            title: window::window_title(HWND(window as *mut _)),
            picture: Picture::of(window, None),
            kept: state::kept_state_of(window).filter(|kept| !kept.partly_read.contains(&window)),
        })
    }

    fn changed(&self) -> bool {
        window::window_title(HWND(self.window as *mut _)) != self.title
            || self.picture.as_ref().is_some_and(|before| {
                Picture::of(self.window, None)
                    .is_some_and(|now| now.changed_since(before) >= PICTURE_CHANGE_SHARE)
            })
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
    let mut drop_downs = Vec::new();
    let mut menu_app = None;
    let mut expand_popup = None;
    let mut watches: Vec<OpenedWindows> = Vec::new();
    let mut titles_before = Vec::new();
    let mut stopped = None;
    let mut failed = None;
    let mut closure = None;
    let mut picture_before = None;
    let mut other_windows_before = Vec::new();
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
        if element.control_type == "listitem"
            && window::is_captionless_popup(owner)
            && !drop_downs.iter().any(|(known, _)| *known == owner)
        {
            drop_downs.push((owner, combo_of_list(owner)));
        }
        if text_poll_budget.is_some()
            && waits.is_empty()
            && window_title.is_none()
            && index + 1 == elements.len()
            && matches!(closure_before, Some(ClosureWatch::Menu))
        {
            menu_app = MenuApp::behind(owner);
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
            other_windows_before = sibling_pictures(owner);
        }
        // What a lone press does is watched for while the window is read, by
        // its picture (see `report_press`).
        let watches_on =
            elements.len() == 1 && action != ElementAction::DoubleClick && picture_before.is_some();
        let how = How {
            action,
            fallback_to_click,
            watches_on,
        };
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
        let expand_shown_before = (action == ElementAction::Expand
            && text_poll_budget.is_some()
            && waits.is_empty()
            && window_title.is_none()
            && index + 1 == elements.len())
        .then(|| shown_popups(window::process_id(owner)));
        let mut outcome = invoke_reported(&element, how, &mut before_post);
        if quick
            && let Err(error) = &outcome
            && Delivery::of_error(error) == Delivery::No
        {
            quick = false;
            elements = resolve(&[named()?])?;
            element = elements[0].clone();
            outcome = invoke_reported(&element, how, &mut before_post);
        }
        let element = &element;
        match outcome {
            Ok((message, mut step)) => {
                closure = closure_before.filter(|_| step.sent == Delivery::Yes);
                if step.sent == Delivery::Yes
                    && let Some(shown_before) = expand_shown_before
                {
                    expand_popup = Some((element.clone(), shown_before));
                }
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
                // The next element is acted on with nothing looked at between.
                if index + 1 < elements.len()
                    && let Some(watch) = watches.last()
                {
                    await_late_window(step.posted, owner, || !watch.titles().is_empty());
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
        drop_downs,
        menu_app,
        expand_popup,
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
        started,
        picture_after: None,
        picture_changed: false,
        other_windows_before,
        double_clicked: elements
            .pop()
            .filter(|_| action == ElementAction::DoubleClick),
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
            let question = || self.question();
            let waited = wait_for::application_text(
                owner,
                pid,
                &text,
                gone,
                owner_showed,
                deadline,
                report_target,
                &question,
            );
            match waited {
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
                Err(wait_for::Unmet::Question(error)) => {
                    self.messages.push(format!(
                        "{error} The action above was carried out; do not repeat it, answer the \
                         dialog."
                    ));
                    if self.text_poll_budget.is_some() {
                        self.read_opened_windows();
                    }
                    return self.failed("dialog_opened");
                }
                Err(wait_for::Unmet::TimedOut(error)) => {
                    self.messages.push(format!(
                        "{error} The action above was carried out; do not repeat it, look at the \
                         window with Snapshot."
                    ));
                    // The window acted on going away is an answer all the same.
                    if !window::is_shown(owner) {
                        let message = self.closed_message(owner);
                        self.messages.push(message);
                        if let Some(last) = self.steps.last_mut() {
                            last.confirmed |= last.sent == Delivery::Yes;
                        }
                    }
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
                if *window == owner
                    && let Some((item, shown_before)) = self.expand_popup.take()
                    && let Some(capture) = popup_menu_capture(&item, &shown_before, patience)
                {
                    let controls = new_controls(
                        capture
                            .interactive_nodes
                            .iter()
                            .chain(&capture.scrollable_nodes),
                        None,
                    );
                    snapshot::retain_popup_observation(capture);
                    if !controls.is_empty()
                        && let Some(last) = self.steps.last_mut()
                    {
                        last.confirmed |= last.sent == Delivery::Yes;
                    }
                    self.controls.extend(controls);
                    self.messages
                        .push("Popup menu opened; parent window was not re-scanned.".to_string());
                    continue;
                }
                let read = read.take_if(|_| *window == owner && window::process_id(owner) == pid);
                let pressed = self
                    .steps
                    .last()
                    .and_then(|step| step.posted)
                    .filter(|_| *window == owner && self.double_clicked.is_none());
                let mut report = match pressed {
                    Some(posted) => self.report_press((owner, pid), posted, patience),
                    None => text_change_report(*window, self.before.as_ref(), patience, read),
                };
                // The window can close while it is being read.
                if report.text == WINDOW_CLOSED {
                    report.text = self.closed_message(*window);
                }
                self.messages.push(report.text);
                let acted: Vec<_> = self.steps.iter().map(|step| step.element_id).collect();
                let changes: Vec<_> = report
                    .changes
                    .into_iter()
                    .filter(|change| !acted.contains(&change.known_as))
                    .map(|change| change.line)
                    .collect();
                if *window == owner
                    && !changes.is_empty()
                    && let Some(last) = self.steps.last_mut()
                {
                    last.confirmed |= last.sent == Delivery::Yes;
                }
                self.messages.extend(describe_changes(&changes));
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
                self.await_menu_result();
            }
        }
        // Many applications open a window after the action returned.
        if let Some(last) = self.steps.last()
            && (!last.confirmed || self.double_clicked.is_none())
        {
            await_late_window(last.posted, owner, || !self.opened().is_empty());
        }
        let opened = self.opened();
        // A row that is selected now says nothing of what was to open.
        if let Some(row) = &self.double_clicked
            && opened.is_empty()
            && self
                .steps
                .last()
                .is_some_and(|step| step.sent == Delivery::Yes && !step.confirmed)
        {
            if semantic::is_selected(row) == Some(false) {
                self.messages.push(format!(
                    "Element {} ({}) was selected for the double-click and is not selected now.",
                    row.element_id,
                    row.called()
                ));
            }
            if !self.picture_changed {
                self.messages.push(
                    "Nothing was seen to open or change for the double-click itself; the row \
                     being selected does not show that it did. Look at what it was to open \
                     before sending it again."
                        .to_string(),
                );
            }
        }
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
        if opened.is_empty()
            && !self.picture_changed
            && !self.other_windows_before.is_empty()
            && self
                .steps
                .last()
                .is_some_and(|step| step.sent == Delivery::Yes && !step.confirmed)
        {
            self.check_other_windows();
        }
        self.finish("completed", &opened)
    }

    /// Checks sibling windows of the same process captured before the action
    /// when the acted-on window itself showed no change.
    fn check_other_windows(&mut self) {
        let others = std::mem::take(&mut self.other_windows_before);
        let until = Instant::now() + OTHER_WINDOW_PATIENCE;
        let mut reported = false;
        loop {
            for (handle, title_before, before) in &others {
                if !window::is_shown(*handle) {
                    continue;
                }
                let Some(after) = Picture::of(*handle, None) else {
                    continue;
                };
                let changed = after.changed_since(before);
                let rect = after.small_change(before);
                if changed < PICTURE_CHANGE_SHARE && rect.is_none() {
                    continue;
                }
                let title = window::window_title(HWND(*handle as *mut _));
                let title = if title.trim().is_empty() {
                    title_before.as_str()
                } else {
                    title.as_str()
                };
                let (left, top, right, bottom) = rect.unwrap_or(after.screen);
                let mut note = if changed >= PICTURE_CHANGE_SHARE {
                    format!(
                        "Other window {title:?} in the same process changed ({:.0}% of it, within ({left},{top})-({right},{bottom}) on the screen).",
                        (changed * 100.0).max(1.0)
                    )
                } else {
                    format!(
                        "Other window {title:?} in the same process showed a small change within ({left},{top})-({right},{bottom}) on the screen."
                    )
                };
                if let Some(kept) = snapshot::recent_read_of(Some(title)) {
                    let report =
                        text_change_report(*handle, Some(&kept), DEFAULT_TEXT_TIMEOUT, None);
                    let changes: Vec<_> = report
                        .changes
                        .into_iter()
                        .map(|change| change.line)
                        .collect();
                    if let Some(text) = describe_changes(&changes) {
                        note.push(' ');
                        note.push_str(&text);
                    }
                }
                self.messages.push(note);
                reported = true;
            }
            if reported || Instant::now() >= until {
                break;
            }
            std::thread::sleep(PICTURE_INTERVAL);
        }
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
        if let Some((_, combo)) = self.drop_downs.iter().find(|(list, _)| *list == window) {
            let behind = combo.as_ref().map_or_else(
                || window::owner_of(window),
                |combo| Some(window::root_window(combo.owner_handle)),
            );
            let mut message = "The drop-down list closed".to_string();
            if let Some(behind) = behind.filter(|&behind| window::is_shown(behind)) {
                message += &format!("; {:?} is still open", window::shown_name(behind));
            }
            message += ".";
            if let Some(combo) = combo
                && let semantic::FullValue::Text(value) = semantic::full_value(combo)
            {
                message += &format!(
                    " combobox {} now holds \"{}\".",
                    combo.called(),
                    snapshot::one_line(&value)
                );
            }
            message
        } else if !title.is_empty() {
            format!("The window {title:?} closed.")
        } else if self.menu_owners.contains(&window) {
            "The menu closed.".to_string()
        } else {
            WINDOW_CLOSED.to_string()
        }
    }

    /// Waits for what choosing a menu's item did: a window that opens, or a
    /// change of the window behind the menu, which is then reported.
    fn await_menu_result(&mut self) {
        let Some(menu) = self.menu_app.take() else {
            poll_until(OPEN_PATIENCE, || !self.opened().is_empty());
            return;
        };
        let started = Instant::now();
        let mut changed_at = None;
        loop {
            if !self.opened().is_empty() {
                return;
            }
            if !window::is_shown(menu.window) {
                self.messages
                    .push(format!("The window {:?} closed.", menu.title));
                break;
            }
            if changed_at.is_none() && menu.changed() {
                changed_at = Some(started.elapsed());
            }
            let patience = changed_at.map_or(OPEN_PATIENCE, |at| at + OPEN_AFTER_CHANGE);
            if started.elapsed() >= patience.min(OPEN_PATIENCE) {
                break;
            }
            std::thread::sleep(PICTURE_INTERVAL);
        }
        let exists = window::is_shown(menu.window);
        if (changed_at.is_some() || !exists)
            && let Some(last) = self.steps.last_mut()
        {
            last.confirmed |= last.sent == Delivery::Yes;
        }
        if !exists {
            return;
        }
        let title = window::window_title(HWND(menu.window as *mut _));
        self.messages.push(if title != menu.title {
            format!("The window behind the menu is now titled {title:?}.")
        } else if changed_at.is_some() {
            format!("What {title:?} shows changed.")
        } else {
            format!(
                "{title:?} shows no change and opened no window within {} s; look at it before \
                 choosing the item again.",
                OPEN_PATIENCE.as_secs_f64()
            )
        });
        // Compared with nothing, everything there would look new.
        if changed_at.is_some()
            && let Some(kept) = &menu.kept
        {
            let report = text_change_report(menu.window, Some(kept), DEFAULT_TEXT_TIMEOUT, None);
            if report.text != NO_TEXT_CHANGE {
                self.messages.push(report.text);
            }
            let changes: Vec<_> = report
                .changes
                .into_iter()
                .map(|change| change.line)
                .collect();
            self.messages.extend(describe_changes(&changes));
            self.controls.extend(report.controls);
        }
    }

    /// What the window `owner` of process `pid` shows after a press posted at
    /// `posted`.
    ///
    /// The window is read as soon as it looks different, or once the press had
    /// its time to show anything. What it shows or opens from then until that
    /// time is up is told by its picture and the application's windows; the
    /// window is then read once more, as the read says nothing of it.
    fn report_press(
        &mut self,
        (owner, pid): (isize, u32),
        posted: Instant,
        patience: Duration,
    ) -> WindowReport {
        let left = || semantic::POSTED_CLICK_SETTLE.saturating_sub(posted.elapsed());
        let moved_on =
            || !window::is_shown(owner) || !window::is_enabled(owner) || !self.opened().is_empty();
        // A window busy for a moment gives no picture of itself.
        let picture = || {
            let mut picture = None;
            poll_until(PICTURE_PATIENCE, || {
                picture = Picture::of(owner, None);
                picture.is_some() || !window::is_shown(owner)
            });
            picture
        };
        let before = self.picture_before.as_ref().map(|(_, picture, _)| picture);
        let windows_before = shown_windows(pid);
        let mut seen;
        loop {
            seen = (Picture::of(owner, None), shown_windows(pid));
            let changed = seen
                .0
                .as_ref()
                .zip(before)
                .is_some_and(|(now, before)| now.small_change(before).is_some());
            if changed || seen.1 != windows_before || moved_on() || left().is_zero() {
                break;
            }
            std::thread::sleep(PICTURE_INTERVAL.min(left()));
        }
        if seen.0.is_none() {
            seen = (picture(), shown_windows(pid));
        }
        let reading = Instant::now();
        let mut report = text_change_report(owner, self.before.as_ref(), patience, None);
        let read_time = reading.elapsed();
        poll_until(left(), moved_on);
        if window::is_shown(owner) && !window::is_enabled(owner) && self.opened().is_empty() {
            // A window disabled for a dialog shows the dialog a moment later.
            let patience = PRESS_READ_LIMIT.saturating_sub(self.started.elapsed());
            let settled = poll_until(patience.min(semantic::DIALOG_SETTLE), || {
                window::is_enabled(owner) || !self.opened().is_empty()
            });
            if !settled {
                let dialog = window::owned_dialog_of(owner).map(|dialog| dialog.title);
                self.messages
                    .push(semantic::describe_blocked(dialog.as_deref()));
                if let Some(last) = self.steps.last_mut() {
                    last.confirmed = true;
                }
            }
        }
        // One that hid itself may open the next window in its place.
        if !window::is_shown(owner) {
            return WindowReport::text(WINDOW_CLOSED);
        }
        // The time for a window to open is up, so nothing else waits for one.
        if let Some(last) = self.steps.last_mut() {
            last.posted = None;
        }
        // Told without reading it.
        if !window::is_enabled(owner) {
            return text_change_report(owner, self.before.as_ref(), patience, None);
        }
        let after = picture();
        let same = shown_windows(pid) == seen.1
            && after
                .as_ref()
                .zip(seen.0.as_ref())
                .is_some_and(|(now, then)| now.small_change(then).is_none());
        if same {
            self.picture_after = after.map(|picture| (posted, picture));
        } else if self.started.elapsed() + read_time < PRESS_READ_LIMIT {
            report = text_change_report(owner, self.before.as_ref(), patience, None);
        } else {
            report.text += " The window may have changed while it was read; Snapshot it for what \
                            it shows now.";
        }
        report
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
        // An application can draw its answer some time after it took the
        // action: nothing at all having changed yet says nothing. One busy
        // with that gives no picture for a moment either. The time a press
        // was watched for while the window was read counts.
        let started = Instant::now();
        let (mut after, until) = match self.picture_after.take() {
            Some((posted, picture)) => (
                Some(picture),
                posted + semantic::POSTED_CLICK_SETTLE + PICTURE_PATIENCE,
            ),
            None => (Picture::of(owner, own_area), started + PICTURE_PATIENCE),
        };
        while after
            .as_ref()
            .is_none_or(|after| after.small_change(&before).is_none())
            && Instant::now() < until
        {
            std::thread::sleep(PICTURE_INTERVAL);
            after = Picture::of(owner, own_area).or(after);
        }
        let Some(after) = after else {
            self.messages.push(
                "The window gave no picture of itself to compare, so whether anything changed is \
                 not known; Screenshot it to see."
                    .to_string(),
            );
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
            // A window also repaints for a focus that moved or a selection
            // that lost it: a change of the picture alone confirms nothing.
            self.picture_changed = true;
            let (left, top, right, bottom) = after.small_change(&before).unwrap_or(after.screen);
            self.messages.push(format!(
                "The window's picture changed ({:.0}% of it, within ({left},{top})-({right},\
                 {bottom}) on the screen). A window also repaints when the focus or a selection \
                 moves, so this does not show that the action took effect; Screenshot the window \
                 to see.",
                (elsewhere * 100.0).max(1.0)
            ));
        } else if let Some((left, top, right, bottom)) = after.small_change(&before) {
            self.messages.push(format!(
                "A small part of the window's picture changed, within ({left},{top})-({right},\
                 {bottom}) on the screen: too little to tell the action's effect from a blinking \
                 caret. Screenshot the window to see."
            ));
        } else {
            self.messages
                .push("The window's picture did not change either.".to_string());
        }
    }

    /// Reads the windows the action opened, keeping each read as that
    /// window's Snapshot so the ids of its controls work at once.
    /// What a dialog the action brought up asks, if one does.
    fn question(&self) -> Option<String> {
        self.watches
            .iter()
            .flat_map(OpenedWindows::windows)
            .filter_map(|window| crate::win32_tree::dialog_at(window.handle))
            .find(crate::win32_tree::Dialog::asks)
            .map(|dialog| describe_dialog(&dialog))
    }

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
        self.opened_controls.extend(read_controls_of(handle));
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
        let known = state::combined_state();
        let text = match describe_new_controls(&controls, &titles, known.as_ref()) {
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
                if let Some(above) = twin_branch(control, &controls, known.as_ref()) {
                    entry["under"] = json!(above);
                }
                if !control.states.is_empty() {
                    entry["state"] = json!(control.states.join("+"));
                }
                let value = control.value.trim();
                if !control.states.contains(&"protected")
                    && !value.is_empty()
                    && snapshot::display_name(value) != snapshot::display_name(&control.name)
                {
                    entry["value"] = json!(value);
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
pub(super) fn describe_dialog(dialog: &crate::win32_tree::Dialog) -> String {
    let mut line = format!("Dialog {:?}", dialog.title);
    if !dialog.text.is_empty() {
        let text: String = dialog.text.chars().take(MAX_DIALOG_TEXT).collect();
        let cut = if text.len() < dialog.text.len() {
            "..."
        } else {
            ""
        };
        line += &format!(
            " says \"{}\"",
            crate::tools::snapshot::one_line(&format!("{text}{cut}"))
        );
    }
    let buttons: Vec<String> = dialog
        .buttons
        .iter()
        .map(|button| format!("{button:?}"))
        .collect();
    line += &format!(", with buttons {}.", buttons.join(", "));
    if !dialog.choices.is_empty() {
        line += &format!(" It also has {}.", dialog.choices.join(", "));
    }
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
/// The same once the window behind the menu changed: a command that changes
/// what the application shows has usually run, and one that opens a window
/// opens it soon after the menu's traces are gone.
const OPEN_AFTER_CHANGE: Duration = Duration::from_millis(300);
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
    changes: Vec<StateChange>,
}

/// A control the window showed before and shows now, set differently.
struct StateChange {
    /// The id it had before, by which the element acted on is told.
    known_as: u64,
    line: String,
}

/// Most changed controls to report.
const MAX_REPORTED_CHANGES: usize = 12;

fn describe_changes(changes: &[String]) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let more = changes.len().saturating_sub(MAX_REPORTED_CHANGES);
    let shown = &changes[..changes.len() - more];
    let mut line = format!("Other controls changed: {}", shown.join("; "));
    if more > 0 {
        line += &format!(" (and {more} more)");
    }
    Some(line + ".")
}

/// The controls that both `before` and `after` show whose state or
/// availability differs. One that is in only one of them is left out: that it
/// is gone, or was not read, is no change of its state.
fn state_changes(before: &state::DesktopState, after: &[&ElementNode]) -> Vec<StateChange> {
    type Key<'a> = (isize, &'a str, &'a [i32]);
    fn key(node: &ElementNode) -> Option<Key<'_>> {
        (!node.runtime_id.is_empty()).then(|| {
            (
                window::root_window(node.owner_handle),
                node.control_type.as_str(),
                node.runtime_id.as_slice(),
            )
        })
    }
    let is_control = |node: &&ElementNode| !node.informative || node.disabled;
    let known: std::collections::HashMap<_, _> = before
        .nodes()
        .chain(&before.informative_nodes)
        .filter(is_control)
        .filter_map(|node| Some((key(node)?, node)))
        .collect();
    after
        .iter()
        .copied()
        .filter(is_control)
        .filter_map(|now| {
            let then = known.get(&key(now)?)?;
            // A list that reuses its rows gives one id to another item.
            if then.name != now.name || then.automation_id != now.automation_id {
                return None;
            }
            let mut parts = Vec::new();
            if then.states != now.states && !(then.states.is_empty() && now.states.is_empty()) {
                let show = |states: &[&'static str]| match states {
                    [] => "none".to_string(),
                    states => states.join("+"),
                };
                parts.push(format!("{} -> {}", show(&then.states), show(&now.states)));
            }
            if then.disabled != now.disabled {
                parts.push(
                    if now.disabled {
                        "now disabled"
                    } else {
                        "now enabled"
                    }
                    .to_string(),
                );
            }
            (!parts.is_empty()).then(|| StateChange {
                known_as: then.element_id,
                line: format!("{} {} {}", now.control_type, now.called(), parts.join(", ")),
            })
        })
        .collect()
}

impl WindowReport {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            controls: Vec::new(),
            changes: Vec::new(),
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
/// How long a read of a window goes on after a dialog came up over it. One
/// that only just began to show still answers; an application that is putting
/// the dialog together does not until it is done.
const BLOCKED_READ_PATIENCE: Duration = Duration::from_millis(150);
const HELD_UP: &str = "a dialog came up during the read";

/// What `read` gives, or `None` when `blocked` holds for a while before it is
/// done: it is then left to end by itself, and its answer is dropped.
fn read_unless<R: Send + 'static>(
    blocked: &impl Fn() -> bool,
    read: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read());
    });
    let mut blocked_since: Option<Instant> = None;
    loop {
        match receiver.recv_timeout(Duration::from_millis(20)) {
            Ok(result) => return Some(result),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !blocked() {
            blocked_since = None;
        } else if blocked_since.get_or_insert_with(Instant::now).elapsed() > BLOCKED_READ_PATIENCE {
            return None;
        }
    }
}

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
    // `None` when a dialog came up during the read and holds it up.
    let capture_with_ids = || {
        read_unless(&blocked, move || snapshot::capture_window_with_ids(target))
            .unwrap_or_else(|| Err(HELD_UP.to_string()))
    };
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
            Err(_) if blocked() => break None,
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
            changes: Vec::new(),
        };
    }
    let mut changes = Vec::new();
    let controls = match with_ids.map_or_else(capture_with_ids, Ok) {
        Ok(capture) if window::exists(owner) => {
            let nodes = capture
                .interactive_nodes
                .iter()
                .chain(&capture.scrollable_nodes);
            let controls = observed_controls.unwrap_or_else(|| new_controls(nodes, before));
            if let Some(before) = before {
                changes = state_changes(before, &all_nodes(&capture));
            }
            snapshot::retain_observation(capture);
            controls
        }
        _ => Vec::new(),
    };
    let text = match new_text {
        None => BLOCKED.to_string(),
        Some(new_text) => describe_new_text(&new_text),
    };
    WindowReport {
        text,
        controls,
        changes,
    }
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

/// Gives the application the rest of the time it has to show a window for a
/// click posted at `posted` to the window `owner`, also when that hid itself.
/// Whatever else was looked at since counts towards it.
fn await_late_window(posted: Option<Instant>, owner: isize, opened: impl Fn() -> bool) {
    let Some(posted) = posted else {
        return;
    };
    let left = semantic::POSTED_CLICK_SETTLE.saturating_sub(posted.elapsed());
    let gone_on = || opened() || !window::exists(owner) || !window::is_enabled(owner);
    // A window disabled for a dialog shows the dialog a moment later.
    if poll_until(left, gone_on) && window::exists(owner) && !opened() {
        poll_until(semantic::DIALOG_SETTLE, || {
            opened() || window::is_enabled(owner)
        });
    }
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
/// How long an unchanged picture is watched for a late repaint.
const PICTURE_PATIENCE: Duration = Duration::from_millis(250);
const PICTURE_INTERVAL: Duration = Duration::from_millis(50);
/// How long into a call that presses its window is still waited for and read
/// again: the call has to answer within `deadline::BASE_LIMIT`.
const PRESS_READ_LIMIT: Duration = Duration::from_millis(1700);
/// Most colour difference within a cell that is taken for no change.
const PICTURE_TOLERANCE: u32 = 6;

/// Most sibling windows of the same process sampled before an action.
const MAX_OTHER_WINDOWS: usize = 4;

/// How long sibling windows are watched when the acted-on window showed no change.
const OTHER_WINDOW_PATIENCE: Duration = Duration::from_millis(150);

/// Captures pictures of other visible titled top-level windows of `owner`'s
/// process, preferring `owner`'s owning window first.
fn sibling_pictures(owner: isize) -> Vec<(isize, String, Picture)> {
    let root = window::root_window(owner);
    let pid = window::process_id(root);
    let direct_owner = window::owner_of(root);
    let mut handles: Vec<isize> = window::all_top_level()
        .into_iter()
        .filter(|&handle| {
            handle != root
                && window::is_shown(handle)
                && window::process_id(handle) == pid
                && !window::is_captionless_popup(handle)
                && !window::window_title(HWND(handle as *mut _))
                    .trim()
                    .is_empty()
        })
        .collect();
    handles.sort_by_key(|&handle| if Some(handle) == direct_owner { 0 } else { 1 });
    handles
        .into_iter()
        .take(MAX_OTHER_WINDOWS)
        .filter_map(|handle| {
            let title = window::window_title(HWND(handle as *mut _));
            let picture = Picture::of(handle, None)?;
            Some((handle, title, picture))
        })
        .collect()
}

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
    /// A hash of each cell's pixels outside the area left out, which tells
    /// any change at all where the mean colour does not.
    marks: Vec<u64>,
    /// The screen area shown.
    screen: ScreenRect,
}

/// Runs `act` and reports any window, dialog, popup menu, or picture change
/// that followed on `host`. Returns `(confirmed, note)`. A picture change or
/// no change stays unconfirmed.
pub(super) fn observe_posted_click(
    host: isize,
    point: (i32, i32),
    act: impl FnOnce() -> Result<(), String>,
) -> Result<(bool, String), String> {
    let root = window::root_window(host);
    let pid = window::process_id(root);
    let watch = semantic::OpenedWindows::since_now(root);
    let popups_before = shown_popups(pid);
    let picture_before = Picture::of(root, None);
    act()?;

    let mut new_popups: Vec<isize>;
    let mut after_picture = None;
    let deadline = Instant::now() + semantic::POSTED_CLICK_SETTLE;
    loop {
        new_popups = shown_popups(pid)
            .into_iter()
            .filter(|handle| !popups_before.contains(handle))
            .collect();
        let opened = !watch.titles().is_empty()
            || !new_popups.is_empty()
            || !window::is_shown(root)
            || !window::is_enabled(root);
        let picture = Picture::of(root, None);
        if picture.is_some() {
            after_picture = picture;
        }
        if opened || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(
            PICTURE_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
        );
    }

    let mut notes = Vec::new();
    let mut confirmed = false;
    if !new_popups.is_empty() {
        let mut controls = Vec::new();
        for popup in new_popups.into_iter().take(MAX_OPENED_READS) {
            if let Ok(capture) = snapshot::capture_popup_with_ids(popup) {
                let nodes = capture
                    .interactive_nodes
                    .iter()
                    .chain(&capture.scrollable_nodes);
                controls.extend(new_controls(nodes, None));
                snapshot::retain_popup_observation(capture);
            }
        }
        if !controls.is_empty() {
            confirmed = true;
            let known = state::combined_state();
            if let Some(listed) =
                describe_new_controls(&controls, &WindowTitles::of(&controls), known.as_ref())
            {
                notes.push(format!("\n{listed}"));
            }
        }
    }
    if let Some(answer) = describe_answer(&watch) {
        if !watch.titles().is_empty() {
            confirmed = true;
        }
        notes.push(answer);
    }
    if notes.is_empty() {
        match (picture_before, after_picture) {
            (Some(before), Some(after)) => {
                let changed = after.changed_since(&before);
                let far = !after.has_changed_near(&before, point, CHANGE_NEAR_MARGIN);
                if changed >= PICTURE_CHANGE_SHARE {
                    let (left, top, right, bottom) =
                        after.small_change(&before).unwrap_or(after.screen);
                    if far {
                        notes.push(format!(
                            " The window's picture changed ({:.0}% of it, within ({left},{top})-({right},{bottom}) on the screen), with no visible change near the clicked point ({},{}). This control may read the real mouse cursor instead of the posted click; ask the user before passing headed=true.",
                            (changed * 100.0).max(1.0),
                            point.0,
                            point.1,
                        ));
                    } else {
                        notes.push(format!(
                            " The window's picture changed ({:.0}% of it, within ({left},{top})-({right},{bottom}) on the screen). A window also repaints when the focus or a selection moves, so this does not show that the action took effect; Screenshot the window to see.",
                            (changed * 100.0).max(1.0)
                        ));
                    }
                } else if let Some((left, top, right, bottom)) = after.small_change(&before) {
                    if far {
                        notes.push(format!(
                            " A small part of the window's picture changed within ({left},{top})-({right},{bottom}) on the screen, with no visible change near the clicked point ({},{}). This control may read the real mouse cursor instead of the posted click; ask the user before passing headed=true.",
                            point.0,
                            point.1,
                        ));
                    } else {
                        notes.push(format!(
                            " A small part of the window's picture changed, within ({left},{top})-({right},{bottom}) on the screen. Screenshot the window to see."
                        ));
                    }
                } else {
                    notes.push(
                        " No window, menu, or visible change was seen after the click.".to_string(),
                    );
                }
            }
            _ => {
                notes.push(" No window or menu opened, and the window gave no picture to compare; Screenshot the window to see.".to_string());
            }
        }
    }
    Ok((confirmed, notes.concat()))
}

const CHANGE_NEAR_MARGIN: i32 = 24;

/// Whether the screen region `rect` is farther than `margin` pixels from `point`.
fn point_far_from_rect(
    (x, y): (i32, i32),
    (left, top, right, bottom): ScreenRect,
    margin: i32,
) -> bool {
    !(left - margin..=right + margin).contains(&x) || !(top - margin..=bottom + margin).contains(&y)
}

/// Runs `act`, and tells whether the picture of `window` changed after it:
/// `None` when no picture could be taken.
pub(super) fn picture_changes(
    window: isize,
    act: impl FnOnce() -> Result<(), String>,
) -> Result<Option<bool>, String> {
    let before = Picture::of(window, None);
    act()?;
    let Some(before) = before else {
        return Ok(None);
    };
    let mut seen = false;
    let changed = poll_until(PICTURE_PATIENCE, || {
        Picture::of(window, None).is_some_and(|now| {
            seen = true;
            now.changed_since(&before) >= PICTURE_CHANGE_SHARE
        })
    });
    Ok(seen.then_some(changed))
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
        let mut marks = vec![0u64; (columns * rows) as usize];
        for (x, y, pixel) in image.enumerate_pixels() {
            let index = ((y / PICTURE_CELL) * columns + x / PICTURE_CELL) as usize;
            let add = |cell: &mut [u64; 4]| {
                for channel in 0..3 {
                    cell[channel] += u64::from(pixel[channel]);
                }
                cell[3] += 1;
            };
            add(&mut sums[index]);
            let mut counted = true;
            if let (Some(outside), Some((left, top, right, bottom))) = (&mut outside_sums, left_out)
            {
                let (x, y) = (i64::from(x), i64::from(y));
                counted = !(left..right).contains(&x) || !(top..bottom).contains(&y);
                if counted {
                    add(&mut outside[index]);
                }
            }
            if counted {
                let colour = u64::from(u32::from_le_bytes([pixel[0], pixel[1], pixel[2], 1]));
                marks[index] = (marks[index] ^ colour)
                    .wrapping_mul(0x0000_0100_0000_01B3)
                    .rotate_left(5);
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
            marks,
            screen,
        }
    }

    /// Whether any changed cell since `before` lies within `margin` screen
    /// pixels of `point`. Treated as near when the window changed size.
    fn has_changed_near(&self, before: &Self, point: (i32, i32), margin: i32) -> bool {
        if self.size != before.size || self.marks.len() != before.marks.len() {
            return true;
        }
        let columns = self.size.0.div_ceil(PICTURE_CELL) as usize;
        let screen = self.screen;
        let to_x = |x: u32| {
            screen.0
                + (f64::from(x.min(self.size.0)) * f64::from(screen.2 - screen.0)
                    / f64::from(self.size.0.max(1))) as i32
        };
        let to_y = |y: u32| {
            screen.1
                + (f64::from(y.min(self.size.1)) * f64::from(screen.3 - screen.1)
                    / f64::from(self.size.1.max(1))) as i32
        };
        self.marks
            .iter()
            .zip(&before.marks)
            .enumerate()
            .filter(|(_, (now, then))| now != then)
            .any(|(index, _)| {
                let column = (index % columns) as u32;
                let row = (index / columns) as u32;
                let rect = (
                    to_x(column * PICTURE_CELL),
                    to_y(row * PICTURE_CELL),
                    to_x((column + 1) * PICTURE_CELL),
                    to_y((row + 1) * PICTURE_CELL),
                );
                !point_far_from_rect(point, rect, margin)
            })
    }

    /// The screen area around every change from `before`, however slight,
    /// outside what both left out. `None` when there is none.
    fn small_change(&self, before: &Self) -> Option<ScreenRect> {
        if self.size != before.size || self.marks.len() != before.marks.len() {
            return Some(self.screen);
        }
        let columns = self.size.0.div_ceil(PICTURE_CELL) as usize;
        let cells = self
            .marks
            .iter()
            .zip(&before.marks)
            .enumerate()
            .filter(|(_, (now, then))| now != then)
            .map(|(index, _)| ((index % columns) as u32, (index / columns) as u32));
        let (left, top, right, bottom) = cells.fold(None, |area, (column, row)| {
            let (left, top, right, bottom) = area.unwrap_or((column, row, column, row));
            Some((
                left.min(column),
                top.min(row),
                right.max(column),
                bottom.max(row),
            ))
        })?;
        let screen = self.screen;
        let to_x = |x: u32| {
            screen.0
                + (f64::from(x.min(self.size.0)) * f64::from(screen.2 - screen.0)
                    / f64::from(self.size.0.max(1))) as i32
        };
        let to_y = |y: u32| {
            screen.1
                + (f64::from(y.min(self.size.1)) * f64::from(screen.3 - screen.1)
                    / f64::from(self.size.1.max(1))) as i32
        };
        Some((
            to_x(left * PICTURE_CELL),
            to_y(top * PICTURE_CELL),
            to_x((right + 1) * PICTURE_CELL),
            to_y((bottom + 1) * PICTURE_CELL),
        ))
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

impl WindowTitles {
    fn of(controls: &[ElementNode]) -> Self {
        let mut titles: Vec<(isize, String)> = Vec::new();
        for control in controls {
            let root = window::root_window(control.owner_handle);
            if !titles.iter().any(|(handle, _)| *handle == root) {
                let mut title = window::window_title(HWND(root as *mut _));
                // A popup (an open menu) has no title of its own.
                if title.trim().is_empty()
                    && let Some(popup) = window::popup_name(root)
                {
                    title = popup;
                }
                titles.push((root, title));
            }
        }
        Self(titles)
    }

    /// The window's title, or [`window::POPUP_OVER`] and its owner's for a popup.
    fn of_control(&self, control: &ElementNode) -> &str {
        let root = window::root_window(control.owner_handle);
        self.0
            .iter()
            .find(|(handle, _)| *handle == root)
            .map_or("", |(_, title)| title.as_str())
    }
}

/// Says which windows the application opened in answer to what a tool posted
/// to the window `watch` was begun for, what they say and the ids of their
/// controls, kept for acting on them. `None` when it opened none.
pub(super) fn describe_answer(watch: &OpenedWindows) -> Option<String> {
    let (windows, blocked) = watch.answered();
    if windows.is_empty() {
        return blocked.then(|| {
            " The window stopped taking input, but no dialog of it was found; the application \
             may be busy."
                .to_string()
        });
    }
    let titles: Vec<_> = windows.iter().map(|window| window.title.clone()).collect();
    let mut report = format!("\n{}", semantic::describe_opened(&titles));
    let mut controls = Vec::new();
    for window in windows.iter().take(MAX_OPENED_READS) {
        if let Some(dialog) = crate::win32_tree::dialog_at(window.handle) {
            report += &format!(" {}", describe_dialog(&dialog));
        }
        controls.extend(read_controls_of(window.handle));
    }
    let known = state::combined_state();
    if let Some(listed) =
        describe_new_controls(&controls, &WindowTitles::of(&controls), known.as_ref())
    {
        report += &format!("\n{listed}");
    }
    Some(report)
}

/// The controls of the window `handle` that can be told by a name or an id,
/// from a read kept as its Snapshot so that their ids work at once.
fn read_controls_of(handle: isize) -> Vec<ElementNode> {
    let Ok(capture) = snapshot::capture_window_with_ids(handle) else {
        return Vec::new();
    };
    let controls = capture
        .interactive_nodes
        .iter()
        .filter(|node| window::root_window(node.owner_handle) == handle)
        .filter(|node| !node.name.trim().is_empty() || !node.automation_id.trim().is_empty())
        .cloned()
        .collect();
    snapshot::retain_observation(capture);
    controls
}

/// What tells the new control `control` from others of its name: the controls
/// of its window, and those with what they can be inside of.
fn beside<'a>(
    control: &ElementNode,
    controls: &'a [ElementNode],
    known: Option<&'a state::DesktopState>,
) -> (Vec<&'a ElementNode>, Vec<&'a ElementNode>) {
    if control.control_type != "treeitem" {
        return (Vec::new(), Vec::new());
    }
    let listed: Vec<_> = controls
        .iter()
        .chain(known.into_iter().flat_map(|known| known.nodes()))
        .filter(|node| node.owner_handle == control.owner_handle)
        .collect();
    let mut nodes = listed.clone();
    nodes.extend(known.into_iter().flat_map(|known| &known.containers));
    (listed, nodes)
}

/// The tree items `control` is below, when its window has another tree item of
/// the same name.
fn twin_branch(
    control: &ElementNode,
    controls: &[ElementNode],
    known: Option<&state::DesktopState>,
) -> Option<Vec<String>> {
    let (listed, nodes) = beside(control, controls, known);
    (!snapshot::branch_note(control, &listed, &nodes).is_empty())
        .then(|| snapshot::branch(control, &nodes))
}

/// Lists the controls that came up, for acting on them without a Snapshot,
/// under the window each belongs to.
fn describe_new_controls(
    controls: &[ElementNode],
    titles: &WindowTitles,
    known: Option<&state::DesktopState>,
) -> Option<String> {
    if controls.is_empty() {
        return None;
    }
    let mut report = String::from("New controls, ready for InvokeElement:");
    let mut window = None;
    for control in controls.iter().take(MAX_REPORTED_CONTROLS) {
        let title = titles.of_control(control);
        if window != Some(title) {
            report += &if title.starts_with(window::POPUP_OVER) {
                format!("\n in {title}:")
            } else {
                format!("\n in window {title:?}:")
            };
            window = Some(title);
        }
        report += "\n  ";
        report += &snapshot::control_line(control);
        let (listed, nodes) = beside(control, controls, known);
        report += &snapshot::branch_note(control, &listed, &nodes);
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
            format!("\"{}\"", text.chars().take(120).collect::<String>())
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
    how: How,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<(String, Step), String> {
    if !crate::deadline::may_send() {
        return Err(format!(
            "The call was answered before element {} was acted on. {NOT_SENT}",
            element.element_id
        ));
    }
    let outcome = invoke_one(element, how, before_post);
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

/// How to act on an element.
#[derive(Clone, Copy)]
struct How {
    action: ElementAction,
    /// Whether a click may stand in for the action.
    fallback_to_click: bool,
    /// Whether the caller watches on for what a press does.
    watches_on: bool,
}

/// Acts on one element.
fn invoke_one(
    element: &ElementNode,
    How {
        action,
        fallback_to_click,
        watches_on,
    }: How,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<(String, Step), String> {
    let has_action = SupportedAction::highest_priority(&element.supported_actions).is_some();
    if has_action || action != ElementAction::Auto || !fallback_to_click {
        let performed = semantic::perform_measured(element, action, watches_on, before_post)?;
        crate::delivery::performed(&performed);
        return Ok((
            format!(
                "{} element {} ({}).{}",
                performed.action,
                element.element_id,
                element.called(),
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
                posted: performed.posted,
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
        window: None,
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
    fn strip_access_key_ignores_only_access_key_markers() {
        assert_eq!(strip_access_key("保存(&S)"), strip_access_key("保存"));
        assert_eq!(strip_access_key("保存（&S）"), strip_access_key("保存"));
        assert_eq!(
            strip_access_key("Save &As..."),
            strip_access_key("Save As...")
        );
        assert_eq!(strip_access_key("&Open"), strip_access_key("Open"));
        assert_eq!(strip_access_key("A && B"), "a & b");
        assert_eq!(strip_access_key("Export (PDF)"), "export (pdf)");
    }

    #[test]
    fn missing_menu_item_error_leads_with_unique_access_key_match() {
        let save = ElementNode {
            element_id: 10,
            control_type: "menuitem".to_string(),
            name: "保存(&S)".to_string(),
            ..ElementNode::default()
        };
        let close = ElementNode {
            element_id: 11,
            control_type: "menuitem".to_string(),
            name: "閉じる(&C)".to_string(),
            ..ElementNode::default()
        };
        let message = missing_menu_item_error("保存", &[&save, &close], true, true);
        let closest_at = message
            .find("Closest match (differs only by access key):")
            .unwrap();
        let available_at = message.find("Available items:").unwrap();
        assert!(closest_at < available_at, "{message}");
        assert!(message.contains("id=10 menuitem \"保存(&S)\""), "{message}");
        assert!(
            message.contains("id=11 menuitem \"閉じる(&C)\""),
            "{message}"
        );
        assert!(message.contains("stays open"), "{message}");
        assert!(message.ends_with(NOT_SENT), "{message}");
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
    fn an_item_listed_again_under_the_parent_is_not_a_second_candidate() {
        let item = |id: u64, owner: isize| ElementNode {
            element_id: id,
            owner_handle: owner,
            name: "Axis".into(),
            control_type: "menuitem".into(),
            ..Default::default()
        };
        let parent = item(1, 10);
        let (popup, again, other) = (item(2, 20), item(3, 10), item(4, 20));
        let ids = |nodes: Vec<&ElementNode>| -> Vec<u64> {
            in_opened_level(nodes, &parent)
                .iter()
                .map(|node| node.element_id)
                .collect()
        };
        assert_eq!(ids(vec![&popup, &again]), [2]);
        assert_eq!(ids(vec![&again]), [3]);
        assert_eq!(ids(vec![&popup, &again, &other]), [2, 4]);
    }

    #[test]
    fn items_of_one_name_are_told_apart_by_their_branch() {
        let item = |id: u64, parent: Option<u64>, name: &str| ElementNode {
            element_id: id,
            parent_id: parent,
            name: name.into(),
            control_type: "treeitem".into(),
            ..Default::default()
        };
        let nodes = [
            item(1, None, "Program"),
            item(2, Some(1), "Other"),
            item(3, None, "System"),
            item(4, Some(3), "Other"),
        ];
        let all: Vec<&ElementNode> = nodes.iter().collect();
        let error = choose(&[&nodes[1], &nodes[3]], &all, true, "element_id").unwrap_err();
        assert!(error.contains("under \"Program\""), "{error}");
        assert!(error.contains("under \"System\""), "{error}");
    }

    #[test]
    fn controls_set_differently_are_reported_and_missing_ones_are_not() {
        let check = |id: u64, name: &str, states: Vec<&'static str>, disabled: bool| ElementNode {
            element_id: id,
            runtime_id: vec![name.len() as i32],
            name: name.into(),
            control_type: "checkbox".into(),
            states,
            disabled,
            informative: disabled,
            ..Default::default()
        };
        let before = state::DesktopState {
            interactive_nodes: vec![
                check(1, "a", vec!["checked"], false),
                check(2, "bb", vec!["checked"], false),
                check(3, "ccc", vec!["checked"], false),
            ],
            ..Default::default()
        };
        let after = [
            check(11, "a", vec!["unchecked"], true),
            check(12, "bb", vec!["checked"], false),
        ];
        let after: Vec<&ElementNode> = after.iter().collect();
        let changes = state_changes(&before, &after);
        let lines: Vec<_> = changes.iter().map(|change| change.line.as_str()).collect();
        assert_eq!(lines, ["checkbox \"a\" checked -> unchecked, now disabled"]);
        assert_eq!(changes[0].known_as, 1);
    }

    #[test]
    fn a_change_below_the_share_is_told_from_none() {
        let before = picture(320, 240, |_, _| 255);
        let dot = picture(320, 240, |x, y| if (x, y) == (40, 20) { 250 } else { 255 });
        assert!(dot.changed_since(&before) < PICTURE_CHANGE_SHARE);
        assert_eq!(dot.small_change(&before), Some((32, 16, 48, 32)));
        assert_eq!(before.small_change(&before), None);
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
    fn has_changed_near_detects_disjoint_distant_repaints() {
        let before = image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 255, 255, 255]));
        let mut after = before.clone();
        // Change a top strip and a bottom strip while leaving the middle untouched.
        for x in 0..256 {
            for y in 0..32 {
                after.put_pixel(x, y, image::Rgba([0, 0, 128, 255]));
            }
            for y in 224..256 {
                after.put_pixel(x, y, image::Rgba([0, 0, 128, 255]));
            }
        }
        let pic_before = Picture::from_image(&before);
        let pic_after = Picture::from_image(&after);
        assert!(pic_after.has_changed_near(&pic_before, (128, 16), CHANGE_NEAR_MARGIN));
        assert!(pic_after.has_changed_near(&pic_before, (128, 240), CHANGE_NEAR_MARGIN));
        // Middle lies inside the bounding box of the two strips, yet no cell near it changed.
        assert!(!pic_after.has_changed_near(&pic_before, (128, 128), CHANGE_NEAR_MARGIN));
        assert!(pic_after.has_changed_near(&pic_before, (128, 50), CHANGE_NEAR_MARGIN));
        assert!(!point_far_from_rect(
            (140, 100),
            (80, 80, 120, 120),
            CHANGE_NEAR_MARGIN
        ));
        assert!(point_far_from_rect(
            (100, 300),
            (80, 80, 120, 120),
            CHANGE_NEAR_MARGIN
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
            choices: Vec::new(),
            progress: false,
            unread: false,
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
        assert_eq!(choose(&[&save_as], &[], true, "element_id"), Ok(7));
        let error = choose(&[&save_as], &[], false, "label").unwrap_err();
        assert!(error.contains("ran out of time"), "{error}");
        assert!(error.contains("Pass the label of the one meant"), "{error}");
        assert!(error.contains("id=7 button \"Save As\""), "{error}");
        assert!(
            choose(&[], &[], false, "element_id")
                .unwrap_err()
                .contains("timeout_ms")
        );
        let many: Vec<ElementNode> = (0..12).map(|id| node(id, "Item")).collect();
        let refs: Vec<&ElementNode> = many.iter().collect();
        let error = choose(&refs, &[], true, "element_id").unwrap_err();
        assert!(error.starts_with("12 controls fit"), "{error}");
        assert!(
            error.contains("pass the element_id of the one meant"),
            "{error}"
        );
        assert!(
            error.ends_with("(and 2 more; narrow find or role)"),
            "{error}"
        );
        let error = choose(&refs, &[], true, "label").unwrap_err();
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
