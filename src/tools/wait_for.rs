//! `WaitFor` checks the desktop until a condition is satisfied or its timeout
//! elapses (docs/SPEC.md §14).

use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::Deserialize;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AutomationElementMode_None, PropertyConditionFlags, PropertyConditionFlags_IgnoreCase,
    PropertyConditionFlags_MatchSubstring, TreeScope_Descendants, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_IsOffscreenPropertyId, UIA_NamePropertyId,
    UIA_TextControlTypeId, UIA_WindowControlTypeId, UIA_WindowIsModalPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

use crate::params::{BoolOrString, opt_bool};
use crate::tools::snapshot::{self, SnapshotParams};
use crate::uia::changes::Watch;

const MIN_TIMEOUT: f64 = 0.0;
const MAX_TIMEOUT: f64 = 120.0;
const DEFAULT_TIMEOUT: f64 = 10.0;
const MIN_INTERVAL: f64 = 0.0;
const MAX_INTERVAL: f64 = 5.0;
const DEFAULT_INTERVAL: f64 = 0.1;
const QUIET_ELEMENT_INTERVAL: Duration = Duration::from_millis(400);
const MIN_SNAPSHOT_BUDGET: Duration = Duration::from_millis(100);
const FINAL_PROBE_MARGIN: Duration = Duration::from_millis(10);

/// Parameters for the `WaitFor` tool (docs/SPEC.md §14).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct WaitForParams {
    #[schemars(
        description = "Condition to wait for: text_exists, text_gone, active_window (in front), window_open (in front or not), window_closed, element_exists (shown, also when greyed out), element_enabled (can be used), or focused_element (aliases: text, gone, window, open, closed, element, enabled, focused)."
    )]
    pub condition: String,
    #[schemars(
        description = "Text to match (casefold substring): for the element conditions, the name shown. Required for text_exists/text_gone, and for element_exists/element_enabled unless automation_id is given; optional for the others."
    )]
    pub text: Option<String>,
    /// For the element conditions, the whole automation id (Snapshot shows it
    /// as #id), which does not change with the language of the application.
    pub automation_id: Option<String>,
    #[schemars(
        description = "For the window conditions, the title, or a part of it (`pid:<id> <title>` for one process); in a Sequence, window_closed takes @opened. For the other conditions, the window to look in (fuzzy title), which need not be in front; without it they look at the foreground window."
    )]
    pub window_name: Option<String>,
    /// For the window conditions, match the whole title only, as when a
    /// dialog's title is the beginning of its main window's.
    pub exact: Option<bool>,
    /// Look only in the window window_name names, not in its dialogs and the
    /// other windows of its application: for a button that a dialog over the
    /// window has as well, such as Cancel. Defaults to false; the answer names
    /// the window either way.
    pub this_window_only: Option<bool>,
    #[schemars(description = "Maximum seconds to wait (0 < timeout <= 120). Defaults to 10.")]
    pub timeout: Option<f64>,
    #[schemars(
        description = "Seconds between polling attempts (0 < interval <= 5). Defaults to 0.1. UI Automation notifications can wake element waits sooner. With the default interval, quiet element waits can recheck up to 0.4 seconds apart."
    )]
    pub interval: Option<f64>,
    #[schemars(description = "Use browser DOM content while polling text and element conditions.")]
    pub use_dom: Option<BoolOrString>,
}

/// The normalized condition kind, after alias resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    TextExists,
    TextGone,
    ActiveWindow,
    /// A window with the title is open, in front or not.
    WindowOpen,
    WindowClosed,
    ElementExists,
    ElementEnabled,
    FocusedElement,
}

impl Condition {
    /// Whether it is about a window itself rather than what one shows.
    fn is_of_window(self) -> bool {
        matches!(
            self,
            Self::ActiveWindow | Self::WindowOpen | Self::WindowClosed
        )
    }

    fn is_of_element(self) -> bool {
        matches!(
            self,
            Self::ElementExists | Self::ElementEnabled | Self::FocusedElement
        )
    }
}

/// Normalizes `raw` (lowercased, `-` -> `_`, aliases resolved) into a
/// [`Condition`]. Unknown conditions are a caller-facing error.
fn normalize_condition(raw: &str) -> Result<Condition, String> {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "text_exists" | "text" => Ok(Condition::TextExists),
        "text_gone" | "gone" => Ok(Condition::TextGone),
        "active_window" | "window" => Ok(Condition::ActiveWindow),
        "window_open" | "open" => Ok(Condition::WindowOpen),
        "window_closed" | "closed" => Ok(Condition::WindowClosed),
        "element_exists" | "element" => Ok(Condition::ElementExists),
        "element_enabled" | "enabled" => Ok(Condition::ElementEnabled),
        "focused_element" | "focused" => Ok(Condition::FocusedElement),
        other => Err(format!(
            "Unknown condition '{other}'. Expected one of: text_exists, text_gone, active_window, window_open, window_closed, element_exists, element_enabled, focused_element."
        )),
    }
}

// Match names as Snapshot prints them. Keep field values and titles literal.
fn name_contains(name: &str, query: &str) -> bool {
    let query = snapshot::display_name(query);
    !query.is_empty() && casefold_contains(&snapshot::display_name(name), &query)
}

fn casefold_contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Where a captured window shows `needle`: in an element's name or a field's
/// value.
fn shown_text(result: &snapshot::SnapshotResult, needle: &str) -> Option<String> {
    let name = result
        .interactive_nodes
        .iter()
        .chain(&result.scrollable_nodes)
        .chain(&result.informative_nodes)
        .find(|node| name_contains(&node.name, needle))
        .map(|node| format!("text '{needle}' found in element '{}'", node.name));
    name.or_else(|| {
        result
            .value_text
            .iter()
            .any(|(_, value)| casefold_contains(value, needle))
            .then(|| format!("text '{needle}' found in a field"))
    })
}

/// A wait that ended well.
pub(crate) struct Met {
    pub message: String,
    /// A complete capture with action identities for the requested report.
    pub read: Option<snapshot::SnapshotResult>,
}

/// Confirms a visible label in the window acted on. An empty or ambiguous
/// result is inconclusive: dialogs, field values and other windows are checked
/// by the full capture. No UI state or element ids are published by this probe.
fn visible_label(owner: isize, text: &str, budget: Duration) -> windows::core::Result<bool> {
    use crate::window;

    let hwnd = HWND(owner as *mut _);
    let Some((x, y, width, height)) = window::get_window_rect(owner) else {
        return Ok(false);
    };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || !window::is_enabled(owner)
        || !crate::vdm::is_window_on_current_desktop(owner)
    {
        return Ok(false);
    }
    let automation = crate::uia::create_automation()?;
    crate::uia::set_transaction_timeout(&automation, budget)?;
    unsafe {
        let root = automation.ElementFromHandle(hwnd)?;
        let is_label = automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_TextControlTypeId.0),
        )?;
        let matches = automation.CreatePropertyConditionEx(
            UIA_NamePropertyId,
            &VARIANT::from(text),
            PropertyConditionFlags(
                PropertyConditionFlags_IgnoreCase.0 | PropertyConditionFlags_MatchSubstring.0,
            ),
        )?;
        let label = automation.CreateAndCondition(&is_label, &matches)?;
        // A modal window can obscure the label even when the host is enabled.
        // Ordinary child windows also occur in the tree of packaged apps.
        let nested_window = automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_WindowControlTypeId.0),
        )?;
        let is_modal = automation.CreatePropertyCondition(
            UIA_WindowIsModalPropertyId,
            &crate::uia::variant_bool(true),
        )?;
        let modal = automation.CreateAndCondition(&nested_window, &is_modal)?;
        let condition = automation.CreateOrCondition(&label, &modal)?;
        let cache = automation.CreateCacheRequest()?;
        cache.SetAutomationElementMode(AutomationElementMode_None)?;
        for property in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_BoundingRectanglePropertyId,
        ] {
            cache.AddProperty(property)?;
        }
        let found = root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache)?;
        let mut matched = false;
        for index in 0..found.Length()? {
            let element = found.GetElement(index)?;
            if element.CachedControlType()? == UIA_WindowControlTypeId {
                return Ok(false);
            }
            let bounds = element.CachedBoundingRectangle()?;
            matched |= !element.CachedIsOffscreen()?.as_bool()
                && bounds.right.min(x + width) > bounds.left.max(x)
                && bounds.bottom.min(y + height) > bounds.top.max(y)
                && name_contains(&element.CachedName()?.to_string(), text);
        }
        Ok(matched && window::is_enabled(owner))
    }
}

/// Why a wait for an application's text ended without it.
pub(crate) enum Unmet {
    TimedOut(String),
    /// A dialog the action brought up asks something first.
    Question(String),
}

/// How long a dialog that asks something is up before it ends a wait: the
/// text waited for can be its own, or come with it.
const QUESTION_PATIENCE: Duration = Duration::from_millis(500);

/// Waits for an application to show `text`, or with `gone` to stop showing it,
/// after a tool acted on its window `owner`. `owner_showed` says that `owner`
/// itself showed the text when it was acted on. `question` gives what a dialog
/// that came up since asks: nothing more happens until it is answered, so the
/// wait ends then.
#[allow(clippy::too_many_arguments)]
pub(crate) fn application_text(
    owner: isize,
    pid: u32,
    text: &str,
    gone: bool,
    owner_showed: bool,
    deadline: Instant,
    report_target: Option<isize>,
    question: &dyn Fn() -> Option<String>,
) -> Result<Met, Unmet> {
    let started = Instant::now();
    let probe_budget = Duration::from_millis(150);
    if !gone
        && report_target.is_none()
        && deadline.saturating_duration_since(started) >= probe_budget
        && !crate::state::last_used_dom(owner)
        && text
            .chars()
            .any(|c| !c.is_whitespace() && !('\u{E000}'..='\u{F8FF}').contains(&c))
        && crate::window::process_id(owner) == pid
    {
        crate::foreground::FrontGuard::keep_watching(pid);
        if visible_label(owner, text, probe_budget).unwrap_or(false)
            && crate::window::process_id(owner) == pid
        {
            return Ok(Met {
                message: format!(
                    "{text:?} appeared after {:.2}s.",
                    started.elapsed().as_secs_f64()
                ),
                read: None,
            });
        }
    }
    // For `gone`: what the latest read said, of which window: the text shown
    // (true), or not known (false). An earlier read, or one of a window that
    // has closed since, says nothing about now. A window busy with the work
    // the action started often cannot be read through; that is not the text
    // being shown.
    let mut last_read: Option<(isize, bool)> = None;
    let mut asking_since: Option<Instant> = None;
    // One process has the frames of all packaged apps: a frame showing
    // another process is another application's.
    let framed = crate::window::framed_process(owner);
    loop {
        crate::foreground::FrontGuard::keep_watching(pid);
        // The window acted on may have closed and left the result in another.
        // Many are hidden then rather than destroyed, and a hidden window
        // never reads through.
        let owner_open = crate::window::is_shown(owner);
        // What a closed window showed is gone with it; another window of the
        // application may show the same words (a menu item naming the
        // dialog), which says nothing about this one. A closed dialog is
        // often hidden rather than destroyed, and a hidden window still reads
        // back its text. No element of a window repeats its title, so the
        // titles are looked at apart from what is read of the window.
        let titled = gone
            .then(|| {
                crate::window::titled_windows_of(pid)
                    .into_iter()
                    .find(|window| {
                        casefold_contains(&window.title, text)
                            && (window.handle == owner
                                || crate::window::framed_process(window.handle) == framed)
                    })
            })
            .flatten();
        if gone && owner_showed && !owner_open && titled.is_none() {
            return Ok(Met {
                message: format!(
                    "{text:?} was gone after {:.2}s (its window closed).",
                    started.elapsed().as_secs_f64()
                ),
                read: None,
            });
        }
        let target = if owner_open {
            Some(owner)
        } else {
            crate::window::titled_windows_of(pid)
                .first()
                .map(|window| window.handle)
        };
        let for_report = report_target == Some(owner)
            && target == Some(owner)
            && crate::window::process_id(owner) == pid;
        let capture = target.map(|target| snapshot::capture_window_for_polling(target, for_report));
        if gone && let Some(window) = target {
            match &capture {
                Some(Ok(result)) if shown_text(result, text).is_some() => {
                    last_read = Some((window, true));
                }
                Some(Ok(result)) if !result.complete => last_read = Some((window, false)),
                Some(Err(_)) => last_read = Some((window, false)),
                _ => {}
            }
            if let Some(titled) = &titled {
                last_read = Some((titled.handle, true));
            }
        }
        let (satisfied, read) = match capture {
            None => (gone && titled.is_none(), None),
            Some(Err(_)) => (false, None),
            Some(Ok(result)) if gone => (
                result.complete && titled.is_none() && shown_text(&result, text).is_none(),
                Some(result),
            ),
            Some(Ok(result)) if shown_text(&result, text).is_some() => (true, Some(result)),
            // Another window's title says nothing about when this one is done.
            Some(Ok(_)) => (
                crate::window::titled_windows_of(pid)
                    .iter()
                    .any(|window| casefold_contains(&window.title, text)),
                None,
            ),
        };
        let elapsed = started.elapsed().as_secs_f64();
        if satisfied {
            return Ok(Met {
                message: if gone {
                    format!("{text:?} was gone after {elapsed:.2}s.")
                } else {
                    format!("{text:?} appeared after {elapsed:.2}s.")
                },
                read: read.filter(|read| {
                    for_report && read.complete && crate::window::process_id(owner) == pid
                }),
            });
        }
        match question() {
            Some(asked)
                if asking_since.get_or_insert_with(Instant::now).elapsed() >= QUESTION_PATIENCE =>
            {
                let state = if gone {
                    "was not seen to go"
                } else {
                    "did not appear"
                };
                return Err(Unmet::Question(format!(
                    "{text:?} {state}, and the wait ended after {elapsed:.1}s because a dialog \
                     asks something first. {asked}"
                )));
            }
            Some(_) => {}
            None => asking_since = None,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Unmet::TimedOut(
                if gone && let Some((window, false)) = last_read {
                    format!(
                        "Whether {text:?} is gone is not known after {elapsed:.1}s: the window \
                         {:?} could not be read whole at the last look (it may be busy).",
                        crate::window::window_title(windows::Win32::Foundation::HWND(
                            window as *mut _
                        ))
                    )
                } else if let Some(titled) = titled {
                    format!(
                        "{text:?} was still in the title of the open window {:?} after \
                         {elapsed:.1}s.",
                        titled.title
                    )
                } else if gone {
                    format!("{text:?} was still shown after {elapsed:.1}s.")
                } else {
                    format!("{text:?} did not appear within {elapsed:.1}s.")
                },
            ));
        }
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
}

/// The longest wait asked for, or the default.
pub(crate) fn validate_timeout(timeout: Option<f64>) -> Result<Duration, String> {
    let timeout = timeout.unwrap_or(DEFAULT_TIMEOUT);
    if !(timeout > MIN_TIMEOUT && timeout <= MAX_TIMEOUT) {
        return Err(format!(
            "timeout must be between {MIN_TIMEOUT} (exclusive) and {MAX_TIMEOUT} seconds, got {timeout}"
        ));
    }
    Ok(Duration::from_secs_f64(timeout))
}

/// Evaluates `condition` against one poll of `snapshot`. Returns `Some(detail)`
/// on success (the text to report in the success message).
fn evaluate_condition(
    condition: Condition,
    params: &WaitForParams,
    result: &snapshot::SnapshotResult,
) -> Option<String> {
    match condition {
        Condition::TextExists => {
            let needle = params.text.as_deref().unwrap_or("");
            // With a window named, the others' titles are not what is waited for.
            let titles = if params.window_name.is_some() {
                &[]
            } else {
                result.window_titles.as_slice()
            };
            if let Some(title) = result.focused_window_title.as_deref()
                && params.window_name.is_none()
                && casefold_contains(title, needle)
            {
                return Some(format!("text '{needle}' found in focused window '{title}'"));
            }
            titles
                .iter()
                .find(|title| casefold_contains(title, needle))
                .map(|title| format!("text '{needle}' found in window '{title}'"))
                .or_else(|| shown_text(result, needle))
        }
        // Text that was not read may still be there.
        Condition::TextGone => {
            let needle = params.text.as_deref().unwrap_or("");
            (result.complete && shown_text(result, needle).is_none())
                .then(|| format!("text '{needle}' is no longer shown"))
        }
        Condition::ActiveWindow => {
            let needle = params
                .window_name
                .as_deref()
                .or(params.text.as_deref())
                .unwrap_or("");
            let title = result.focused_window_title.as_deref()?;
            if casefold_contains(title, needle) {
                Some(format!("active window '{title}' matches '{needle}'"))
            } else {
                None
            }
        }
        // Answered from the window list, never from a capture.
        Condition::WindowOpen | Condition::WindowClosed => None,
        Condition::ElementExists => result
            .interactive_nodes
            .iter()
            .chain(result.scrollable_nodes.iter())
            .find(|n| is_meant(params, n))
            .map(|n| format!("element {} found{}", n.called(), place(result, n)))
            // One that takes no input now is there all the same.
            .or_else(|| {
                result
                    .informative_nodes
                    .iter()
                    .find(|n| is_control(n) && is_meant(params, n))
                    .map(|n| {
                        format!(
                            "element {} found{}, which cannot be used now",
                            n.called(),
                            place(result, n)
                        )
                    })
            }),
        Condition::ElementEnabled => {
            // interactive_nodes only ever contains IsEnabled elements
            // (docs/SPEC.md §6 item 4), so membership implies "enabled".
            result
                .interactive_nodes
                .iter()
                .find(|n| is_meant(params, n))
                .map(|n| format!("enabled element {} found{}", n.called(), place(result, n)))
        }
        Condition::FocusedElement => result
            .interactive_nodes
            .iter()
            .chain(result.scrollable_nodes.iter())
            .find(|n| n.has_focus && is_meant(params, n))
            .map(|n| format!("focused element {} found{}", n.called(), place(result, n))),
    }
}

/// Names the window `node` is in, for a message. A dialog's controls are
/// listed in the window behind it as well, and they are the dialog's.
fn place(result: &snapshot::SnapshotResult, node: &crate::state::ElementNode) -> String {
    let owner = result
        .interactive_nodes
        .iter()
        .chain(&result.scrollable_nodes)
        .chain(&result.informative_nodes)
        .find(|other| {
            other.owner_handle != node.owner_handle
                && other.name == node.name
                && other.bounding_box == node.bounding_box
                && crate::window::owned_by(other.owner_handle, node.owner_handle)
        })
        .map_or(node.owner_handle, |other| other.owner_handle);
    format!(" in {:?}", crate::window::shown_name(owner))
}

/// Says which windows the last look could not read, of what application they
/// are and how often that was so: what is not listed then can still be there.
fn unread_note(unread: &[snapshot::UnreadWindow], looks: u32, attempts: u32) -> String {
    let Some(first) = unread.first() else {
        return String::new();
    };
    let names: Vec<_> = unread.iter().map(|window| window.describe()).collect();
    let others: Vec<_> = crate::window::titled_windows_of(crate::window::process_id(first.handle))
        .into_iter()
        .filter(|window| unread.iter().all(|unread| unread.handle != window.handle))
        .map(|window| format!("{:?}", window.title))
        .collect();
    format!(
        " Whether it is there is not known: at the last look {}, and {looks} of {attempts} looks \
         left a window unread.{}",
        names.join("; "),
        if others.is_empty() {
            String::new()
        } else {
            format!(" Other windows of that application: {}.", others.join(", "))
        }
    )
}

/// Whether `node` is one the element conditions ask for: its name contains
/// `text` and its automation id is `automation_id`, as far as they are given.
fn is_meant(params: &WaitForParams, node: &crate::state::ElementNode) -> bool {
    params
        .text
        .as_deref()
        .is_none_or(|text| name_contains(&node.name, text))
        && params.automation_id.as_deref().is_none_or(|id| {
            node.automation_id.trim().to_lowercase()
                == id.trim_start_matches('#').trim().to_lowercase()
        })
}

/// Whether a node listed for its text is a control, which is listed so while
/// it is greyed out or a dialog holds its window, rather than a text.
fn is_control(node: &crate::state::ElementNode) -> bool {
    !matches!(
        node.control_type.as_str(),
        "text" | "statusbar" | "progressbar"
    )
}

/// What the element conditions look for, for a message.
fn element_meant(params: &WaitForParams) -> String {
    let text = params.text.as_deref().map(|text| format!("'{text}'"));
    let id = params
        .automation_id
        .as_deref()
        .map(|id| format!("#{}", id.trim_start_matches('#').trim()));
    text.into_iter().chain(id).collect::<Vec<_>>().join(" ")
}

fn timeout_hint(condition: Condition, params: &WaitForParams) -> String {
    let hint = unmet(condition, params);
    if !condition.is_of_window()
        && params.window_name.is_none()
        && crate::background::reason().is_some()
    {
        return format!("{hint} in the foreground window; pass window_name to look in another one");
    }
    hint
}

fn unmet(condition: Condition, params: &WaitForParams) -> String {
    match condition {
        Condition::TextGone => format!(
            "text '{}' is still shown, or the window could not be read completely",
            params.text.as_deref().unwrap_or("")
        ),
        Condition::TextExists => {
            format!("text '{}' not found", params.text.as_deref().unwrap_or(""))
        }
        Condition::ActiveWindow => {
            let needle = params
                .window_name
                .as_deref()
                .or(params.text.as_deref())
                .unwrap_or("");
            format!("active window matching '{needle}' not found")
        }
        Condition::WindowOpen => {
            format!("no open window matching '{}'", window_needle(params))
        }
        Condition::WindowClosed => {
            format!(
                "a window matching '{}' is still open",
                window_needle(params)
            )
        }
        Condition::ElementExists | Condition::ElementEnabled => {
            let kind = if condition == Condition::ElementEnabled {
                "enabled element"
            } else {
                "element"
            };
            let hint = if params.automation_id.is_none() {
                " by that name (an automation id, shown as #id, goes in automation_id)"
            } else {
                ""
            };
            format!("{kind} {} not found{hint}", element_meant(params))
        }
        Condition::FocusedElement => match element_meant(params) {
            none if none.is_empty() => "no focused element found".to_string(),
            meant => format!("focused element matching {meant} not found"),
        },
    }
}

/// The title a window condition looks for: `window_name`, or else `text`.
fn window_needle(params: &WaitForParams) -> &str {
    params
        .window_name
        .as_deref()
        .or(params.text.as_deref())
        .unwrap_or("")
}

fn active_window_match(params: &WaitForParams, title: &str) -> Option<String> {
    let needle = window_needle(params);
    titled(params, title).then(|| format!("active window '{title}' matches '{needle}'"))
}

/// Whether `title` is one the window conditions ask for.
fn titled(params: &WaitForParams, title: &str) -> bool {
    let needle = window_needle(params);
    if params.exact == Some(true) {
        title.trim().to_lowercase() == needle.trim().to_lowercase()
    } else {
        casefold_contains(title, needle)
    }
}

/// The first open window whose title contains the needle, among `titles`.
fn open_window_match<'a>(
    params: &WaitForParams,
    titles: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    titles
        .into_iter()
        .find(|title| !title.is_empty() && titled(params, title))
        .map(|title| format!("window '{title}' is open"))
}

fn snapshot_timeout_ms(remaining: Duration) -> Option<u64> {
    (remaining >= MIN_SNAPSHOT_BUDGET).then(|| remaining.as_millis().clamp(100, 30_000) as u64)
}

/// Waits until the windows that match now are closed. Each is followed by its
/// handle, so another window that opens with the same title meanwhile, or one
/// that was never meant, is not taken for one still open.
fn wait_until_closed(
    params: &WaitForParams,
    pid: Option<u32>,
    timeout: f64,
    interval: f64,
) -> Result<String, String> {
    use crate::tools::opened;
    let started = Instant::now();
    let timeout = Duration::from_secs_f64(timeout);
    let by_reference = opened::is_reference(Some(window_needle(params)));
    let mut open: Vec<(isize, u32, String)> = if by_reference {
        match opened::resolve() {
            Ok(handle) => vec![(
                handle,
                crate::window::process_id(handle),
                crate::window::window_title(HWND(handle as *mut _)),
            )],
            Err(error) if error.starts_with(opened::CLOSED) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        crate::window::list_snapshot_windows()
            .into_iter()
            .filter(|window| pid.is_none_or(|id| id == window.pid))
            .filter(|window| !window.title.is_empty() && titled(params, &window.title))
            .map(|window| (window.handle, window.pid, window.title))
            .collect()
    };
    let found = open.len();
    loop {
        // A handle can be given to another window once its own is gone.
        open.retain(|(handle, pid, _)| {
            crate::window::is_shown(*handle) && crate::window::process_id(*handle) == *pid
        });
        let elapsed = started.elapsed();
        if open.is_empty() {
            let detail = match found {
                0 if by_reference => "the opened window is closed".to_string(),
                0 => format!(
                    "no open window matches '{}' (none did when the wait began)",
                    window_needle(params)
                ),
                1 => "the window is closed".to_string(),
                count => format!("all {count} matching windows are closed"),
            };
            return Ok(format!(
                "WaitFor condition '{}' satisfied after {:.2}s: {detail}.",
                params.condition,
                elapsed.as_secs_f64()
            ));
        }
        let abandoned = crate::deadline::current().is_some_and(|call| call.is_abandoned());
        if elapsed >= timeout || abandoned {
            let still: Vec<String> = open
                .iter()
                .map(|(_, pid, title)| format!("\"pid:{pid} {title}\""))
                .collect();
            let narrow = if by_reference {
                ""
            } else {
                " To wait for one of them, give its whole title with exact=true."
            };
            return Err(format!(
                "Timed out after {:.2}s waiting for '{}': still open: {}.{narrow}",
                elapsed.as_secs_f64(),
                params.condition,
                still.join(", ")
            ));
        }
        std::thread::sleep(Duration::from_secs_f64(interval).min(timeout - elapsed));
    }
}

fn wait_for_window(
    mut params: WaitForParams,
    condition: Condition,
    timeout: f64,
    interval: f64,
) -> Result<String, String> {
    let pid = if let Some((id, title)) = crate::window::pid_query(window_needle(&params))? {
        params.window_name = Some(title.to_string());
        Some(id)
    } else {
        None
    };
    let params = &params;
    if condition == Condition::WindowClosed {
        return wait_until_closed(params, pid, timeout, interval);
    }
    let scope = pid.map(|id| format!(" in pid:{id}")).unwrap_or_default();
    let started = Instant::now();
    let timeout_duration = Duration::from_secs_f64(timeout);
    let interval_duration = Duration::from_secs_f64(interval);
    let mut attempt: u32 = 0;

    loop {
        attempt += 1;
        let found = if condition == Condition::WindowOpen {
            let windows = crate::window::list_snapshot_windows();
            open_window_match(
                params,
                windows
                    .iter()
                    .filter(|w| pid.is_none_or(|id| id == w.pid))
                    .map(|window| window.title.as_str()),
            )
        } else {
            crate::window::foreground_window()
                .filter(|w| pid.is_none_or(|id| id == w.pid))
                .and_then(|window| active_window_match(params, &window.title))
        };
        if let Some(detail) = found {
            let elapsed = started.elapsed().as_secs_f64();
            return Ok(format!(
                "WaitFor condition '{}' satisfied after {elapsed:.2}s and {attempt} attempt(s): {detail}{scope}.",
                params.condition
            ));
        }

        let elapsed = started.elapsed();
        if elapsed >= timeout_duration {
            return Err(format!(
                "Timed out after {:.2}s waiting for '{}'{}: {}.",
                elapsed.as_secs_f64(),
                params.condition,
                scope,
                timeout_hint(condition, params)
            ));
        }
        std::thread::sleep(interval_duration.min(timeout_duration - elapsed));
    }
}

/// Element waits can recheck on UIA notifications. Polling remains available
/// for providers that omit notifications and for changes to the target window.
pub fn wait_for(params: WaitForParams) -> Result<String, String> {
    let use_dom = opt_bool(&params.use_dom, false)?;

    let condition = normalize_condition(&params.condition)?;

    let timeout = validate_timeout(params.timeout)?.as_secs_f64();
    crate::deadline::allow_progress();
    let interval = params.interval.unwrap_or(DEFAULT_INTERVAL);
    if !(interval > MIN_INTERVAL && interval <= MAX_INTERVAL) {
        return Err(format!(
            "interval must be between {MIN_INTERVAL} (exclusive) and {MAX_INTERVAL} seconds, got {interval}"
        ));
    }

    let given = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
    if params.automation_id.is_some()
        && (!condition.is_of_element() || !given(&params.automation_id))
    {
        return Err(
            "automation_id goes with element_exists, element_enabled and focused_element, and \
             cannot be blank"
                .to_string(),
        );
    }
    let text_required = !condition.is_of_window() && condition != Condition::FocusedElement;
    if text_required
        && params.text.as_deref().unwrap_or("").is_empty()
        && params.automation_id.is_none()
    {
        return Err(format!(
            "text is required for condition '{}'{}",
            params.condition,
            if condition.is_of_element() {
                ", or automation_id"
            } else {
                ""
            }
        ));
    }
    if params.exact.is_some() && !condition.is_of_window() {
        return Err("exact goes with active_window, window_open and window_closed".to_string());
    }
    let this_window_only = params.this_window_only == Some(true);
    if this_window_only && (condition.is_of_window() || !given(&params.window_name)) {
        return Err(
            "this_window_only goes with the text and element conditions and a window_name"
                .to_string(),
        );
    }
    if condition.is_of_window() {
        if window_needle(&params).is_empty() {
            return Err(format!(
                "window_name or text is required for condition '{}'",
                params.condition
            ));
        }
        return wait_for_window(params, condition, timeout, interval);
    }

    // The quick read for element waits leaves automation ids out.
    let watch_elements = !use_dom
        && params.automation_id.is_none()
        && matches!(
            condition,
            Condition::ElementExists | Condition::ElementEnabled
        );
    let window_name = params.window_name.as_ref();
    let mut snapshot_params = SnapshotParams {
        full_value: None,
        find_value: None,
        scope: None,
        window: window_name.filter(|name| !name.is_empty()).cloned(),
        root_id: None,
        timeout_ms: Some(100),
        use_vision: Some(BoolOrString::Bool(false)),
        use_dom: Some(BoolOrString::Bool(use_dom)),
        use_annotation: Some(BoolOrString::Bool(false)),
        use_ui_tree: Some(BoolOrString::Bool(true)),
        width_reference_line: None,
        height_reference_line: None,
        display: None,
        find: None,
        role: None,
        max_elements: None,
        summary: None,
        alone: this_window_only,
    };

    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(timeout);
    let interval = Duration::from_secs_f64(interval);
    let max_interval = params.interval.map_or(QUIET_ELEMENT_INTERVAL, |_| interval);
    let mut fallback = interval;
    let mut watch: Option<Watch> = None;
    let mut attempts = 0;
    let mut failures = 0;
    let mut last_error = None;
    // The windows the last look could not read, and how many looks had some.
    let mut unread = Vec::new();
    let mut unread_looks = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(snapshot_timeout_ms) = snapshot_timeout_ms(remaining) else {
            let elapsed = started.elapsed().as_secs_f64();
            let detail = capture_summary(attempts, failures, last_error.as_deref());
            let hint = if attempts == failures {
                "Could not check the condition".to_string()
            } else {
                timeout_hint(condition, &params)
            };
            let unread = unread_note(&unread, unread_looks, attempts);
            return Err(format!(
                "Timed out after {elapsed:.2}s waiting for '{}': {hint}. {detail}{unread}",
                params.condition
            ));
        };
        attempts += 1;
        snapshot_params.timeout_ms = Some(snapshot_timeout_ms);
        let mut roots = Vec::new();
        let captured = if watch_elements {
            snapshot::capture_for_element_polling(&snapshot_params, &mut roots)
        } else {
            snapshot::capture_for_polling(&snapshot_params)
        };
        if let Ok(result) = &captured {
            unread.clone_from(&result.unread);
            unread_looks += u32::from(!unread.is_empty());
        }
        let matched = match captured {
            Ok(result) => evaluate_condition(condition, &params, &result).or_else(|| {
                if !watch_elements || Instant::now() >= deadline {
                    return None;
                }
                crate::list_view::matching_row(&result.scanned_windows, params.text.as_deref()?)
                    .map(|name| format!("enabled list item {name:?} found (may be offscreen)"))
            }),
            // Nothing is shown by a window that closed.
            Err(error)
                if condition == Condition::TextGone
                    && (error.starts_with("Window not found")
                        || error.starts_with(crate::tools::opened::CLOSED)) =>
            {
                Some("the window is closed".to_string())
            }
            Err(error) => {
                failures += 1;
                last_error = Some(error);
                None
            }
        };
        if let Some(detail) = matched {
            let elapsed = started.elapsed().as_secs_f64();
            return Ok(format!(
                "WaitFor condition '{}' satisfied after {elapsed:.2}s and {attempts} attempt(s): {detail}.",
                params.condition
            ));
        }
        if Instant::now() >= deadline {
            continue;
        }
        if watch_elements && !watch.as_ref().is_some_and(|watch| watch.covers(&roots)) {
            watch = if roots.is_empty() {
                None
            } else {
                Watch::start(roots, deadline)
            };
            fallback = interval;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(watch) = &watch {
            // Leave time for one last capture if backoff would skip it.
            let delay = if fallback > interval {
                fallback_wait(fallback, remaining)
            } else {
                fallback.min(remaining)
            };
            let changed = watch.wait(delay);
            fallback = if changed || !watch.ready() {
                interval
            } else {
                fallback.saturating_mul(2).min(max_interval)
            };
        } else {
            std::thread::sleep(interval.min(remaining));
        }
    }
}

fn capture_summary(attempts: u32, failures: u32, last_error: Option<&str>) -> String {
    if attempts == 0 {
        return "Too little time for a snapshot (minimum 100 ms).".into();
    }
    let Some(error) = last_error else {
        return format!("Condition not met in {attempts} snapshot(s).");
    };
    let error: String = error.chars().take(300).collect();
    if attempts == failures {
        format!("All {attempts} snapshots failed. Last error: {error}")
    } else {
        format!(
            "Condition not met in {} snapshot(s); {failures} failed. Last error: {error}",
            attempts - failures
        )
    }
}

fn fallback_wait(delay: Duration, remaining: Duration) -> Duration {
    let last_probe = MIN_SNAPSHOT_BUDGET + FINAL_PROBE_MARGIN;
    if remaining > last_probe {
        delay.min(remaining - last_probe)
    } else {
        delay.min(remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names_match_with_collapsed_spaces_but_values_stay_literal() {
        assert!(name_contains("[3]  KV-XD02", "[3] kv-xd02"));
        assert!(name_contains("[3] KV-XD02", "[3]\n  KV-XD02"));
        assert!(!name_contains("anything", "   "));
        assert!(!casefold_contains("a  b", "a b"));
    }

    #[test]
    fn capture_summary_distinguishes_unreadable_from_unmet() {
        assert!(capture_summary(0, 0, None).contains("100 ms"));
        assert!(
            capture_summary(2, 2, Some("busy"))
                .contains("All 2 snapshots failed. Last error: busy")
        );
        assert!(capture_summary(3, 1, Some("busy")).contains("2 snapshot(s); 1 failed"));
        assert!(capture_summary(3, 0, None).contains("not met in 3"));
    }

    #[test]
    fn normalizes_canonical_and_alias_names() {
        assert_eq!(
            normalize_condition("text_exists").unwrap(),
            Condition::TextExists
        );
        assert_eq!(normalize_condition("text").unwrap(), Condition::TextExists);
        assert_eq!(
            normalize_condition("Active-Window").unwrap(),
            Condition::ActiveWindow
        );
        assert_eq!(
            normalize_condition("window").unwrap(),
            Condition::ActiveWindow
        );
        assert_eq!(
            normalize_condition("ELEMENT").unwrap(),
            Condition::ElementExists
        );
        assert_eq!(
            normalize_condition("enabled").unwrap(),
            Condition::ElementEnabled
        );
        assert_eq!(
            normalize_condition("focused").unwrap(),
            Condition::FocusedElement
        );
    }

    #[test]
    fn rejects_unknown_condition() {
        assert!(normalize_condition("bogus").is_err());
    }

    fn base_params(condition: &str) -> WaitForParams {
        WaitForParams {
            condition: condition.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn rejects_timeout_out_of_range() {
        let mut params = base_params("text_exists");
        params.text = Some("x".to_string());
        params.timeout = Some(0.0);
        assert!(wait_for(params).unwrap_err().contains("timeout"));

        let mut params = base_params("text_exists");
        params.text = Some("x".to_string());
        params.timeout = Some(121.0);
        assert!(wait_for(params).unwrap_err().contains("timeout"));
    }

    #[test]
    fn rejects_interval_out_of_range() {
        let mut params = base_params("text_exists");
        params.text = Some("x".to_string());
        params.interval = Some(5.5);
        assert!(wait_for(params).unwrap_err().contains("interval"));
    }

    #[test]
    fn rejects_missing_text_for_text_exists() {
        let params = base_params("text_exists");
        assert!(wait_for(params).unwrap_err().contains("text is required"));
    }

    #[test]
    fn rejects_missing_target_for_active_window() {
        let params = base_params("active_window");
        assert!(
            wait_for(params)
                .unwrap_err()
                .contains("window_name or text")
        );
    }

    #[test]
    fn a_whole_title_tells_a_dialog_from_its_main_window() {
        let mut params = base_params("window_closed");
        params.window_name = Some("editor".to_string());
        assert!(titled(&params, "Editor - [Main]"));
        params.exact = Some(true);
        assert!(titled(&params, "Editor"));
        assert!(!titled(&params, "Editor - [Main]"));
        params.condition = "text_exists".to_string();
        params.text = Some("x".to_string());
        assert!(wait_for(params).unwrap_err().contains("exact goes with"));
    }

    fn captured(
        usable: Vec<crate::state::ElementNode>,
        shown: Vec<crate::state::ElementNode>,
    ) -> snapshot::SnapshotResult {
        snapshot::SnapshotResult {
            generation: 1,
            text: String::new(),
            png_bytes: None,
            interactive_nodes: usable,
            scrollable_nodes: Vec::new(),
            informative_nodes: shown,
            containers: vec![],
            scanned_windows: Vec::new(),
            whole_desktop: false,
            value_text: Vec::new(),
            use_dom: false,
            dom_found: false,
            dom_scroll_percent: 0.0,
            focused_window_title: None,
            window_titles: Vec::new(),
            complete: true,
            unread: Vec::new(),
            actionable_complete: true,
        }
    }

    #[test]
    fn a_greyed_out_control_exists_but_is_not_enabled() {
        let node = |name: &str, id: &str, kind: &str| crate::state::ElementNode {
            name: name.to_string(),
            automation_id: id.to_string(),
            control_type: kind.to_string(),
            informative: true,
            ..Default::default()
        };
        let result = captured(
            vec![node("Search", "_find", "combobox")],
            vec![node("Flow", "", "checkbox"), node("Label", "", "text")],
        );
        let holds = |condition, params: &WaitForParams| {
            evaluate_condition(condition, params, &result).is_some()
        };
        let mut params = base_params("element_exists");
        params.text = Some("flow".to_string());
        assert!(holds(Condition::ElementExists, &params));
        assert!(!holds(Condition::ElementEnabled, &params));
        params.text = Some("label".to_string());
        assert!(!holds(Condition::ElementExists, &params));
        params.text = None;
        params.automation_id = Some("_FIND".to_string());
        assert!(holds(Condition::ElementExists, &params));
        assert!(holds(Condition::ElementEnabled, &params));
        // The whole id, unlike a name.
        params.automation_id = Some("_fin".to_string());
        assert!(!holds(Condition::ElementExists, &params));
    }

    #[test]
    fn an_open_window_is_found_in_front_or_not() {
        assert_eq!(normalize_condition("open").unwrap(), Condition::WindowOpen);
        assert_eq!(
            normalize_condition("Window-Open").unwrap(),
            Condition::WindowOpen
        );
        let mut params = base_params("window_open");
        params.window_name = Some("save as".to_string());
        let titles = ["", "notes.txt - Notepad", "Save As"];
        assert_eq!(
            open_window_match(&params, titles),
            Some("window 'Save As' is open".to_string())
        );
        assert_eq!(open_window_match(&params, ["notes.txt - Notepad"]), None);
        params.window_name = None;
        let error = wait_for(params).unwrap_err();
        assert!(error.contains("window_name or text is required"), "{error}");
    }

    #[test]
    fn active_window_matching_does_not_require_a_snapshot() {
        let mut params = base_params("active_window");
        params.window_name = Some("SETTINGS".to_string());
        assert_eq!(
            active_window_match(&params, "Windows Settings"),
            Some("active window 'Windows Settings' matches 'SETTINGS'".to_string())
        );
        assert_eq!(active_window_match(&params, "File Explorer"), None);
    }
    #[test]
    fn snapshot_poll_budget_never_exceeds_remaining_timeout() {
        assert_eq!(snapshot_timeout_ms(Duration::from_millis(99)), None);
        assert_eq!(snapshot_timeout_ms(Duration::from_millis(100)), Some(100));
        assert_eq!(snapshot_timeout_ms(Duration::from_secs(45)), Some(30_000));
    }

    #[test]
    fn quiet_backoff_leaves_time_for_a_final_capture() {
        let delay = Duration::from_millis(400);
        assert_eq!(fallback_wait(delay, Duration::from_secs(2)), delay);
        assert_eq!(
            fallback_wait(delay, Duration::from_millis(270)),
            Duration::from_millis(160)
        );
        assert_eq!(
            fallback_wait(delay, Duration::from_millis(95)),
            Duration::from_millis(95)
        );
    }
}
