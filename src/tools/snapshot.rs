//! `Snapshot` tool: accessibility-tree-aware desktop capture.
//!
//! The performance-critical piece is `uia::walk_window`, which fetches an
//! entire window's interactive/scrollable subtree via a single
//! `FindAllBuildCache` call (see `src/uia.rs`) instead of walking the tree
//! element-by-element over COM. This module owns the response-text
//! formatting, the window bookkeeping (focused/opened windows, retry,
//! ordering), and the optional annotated-screenshot rendering; `state.rs`
//! is where the resulting `interactive_nodes`/`scrollable_nodes` end up so
//! Click/Type/Scroll/Move/MultiSelect/MultiEdit can resolve a `label`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::Deserialize;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::UIA_E_TIMEOUT;

use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::tools::opened;
use crate::tools::screenshot;
use crate::{capture, display, ia2, state, uia, vdm, window};

const DEFAULT_UIA_TIMEOUT_MS: u64 = 2_000;
/// A whole-desktop sweep walks every window rather than one, so the same
/// budget truncates it. Measured on a desktop of 22 windows: the sweep
/// completes in about 1.8s, which the 2s default clipped almost every time —
/// the caller got a partial tree and a "truncated" note for a scan that was
/// essentially done. The larger default is for the work, not for slack.
const DEFAULT_ALL_SCOPE_TIMEOUT_MS: u64 = 8_000;
const MIN_UIA_TIMEOUT_MS: u64 = 100;
const MAX_UIA_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotScope {
    Foreground,
    All,
}

#[derive(Debug)]
struct ScanOptions {
    scope: SnapshotScope,
    window: Option<String>,
    /// A window already known by handle, from a tool acting on it. Takes
    /// precedence over `window` and `scope`.
    handle: Option<isize>,
    /// Only the window `handle`, without the rest of its application.
    alone: bool,
    timeout: Duration,
}

/// The UI Automation scan budget a Snapshot with `params` runs with.
pub fn scan_budget_ms(params: &SnapshotParams) -> u64 {
    params.timeout_ms.unwrap_or(match params.scope {
        Some(SnapshotScope::All) => DEFAULT_ALL_SCOPE_TIMEOUT_MS,
        _ => DEFAULT_UIA_TIMEOUT_MS,
    })
}

impl ScanOptions {
    fn resolve(
        scope: Option<SnapshotScope>,
        window: Option<String>,
        timeout_ms: Option<u64>,
    ) -> Result<Self, String> {
        let scope = scope.unwrap_or(SnapshotScope::Foreground);
        if scope == SnapshotScope::All && window.is_some() {
            return Err("window cannot be combined with scope=all".to_string());
        }
        let timeout_ms = timeout_ms.unwrap_or(match scope {
            SnapshotScope::All => DEFAULT_ALL_SCOPE_TIMEOUT_MS,
            SnapshotScope::Foreground => DEFAULT_UIA_TIMEOUT_MS,
        });
        if !(MIN_UIA_TIMEOUT_MS..=MAX_UIA_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(format!(
                "timeout_ms must be between {MIN_UIA_TIMEOUT_MS} and {MAX_UIA_TIMEOUT_MS}"
            ));
        }
        Ok(Self {
            scope,
            window,
            handle: None,
            alone: false,
            timeout: Duration::from_millis(timeout_ms),
        })
    }
}

/// Whether two same-titled windows are two views of one application rather
/// than two applications.
///
/// The same process is the simple case, unless the two are windows of one
/// kind with titles of their own that differ: Windows 11 Notepad and File
/// Explorer show each document or folder in its own window of one process,
/// and naming one of them means that one. A popup or a dialog is of another
/// kind and still belongs to its window.
///
/// The other case is a packaged (UWP) app:
/// Windows shows it through an `ApplicationFrameWindow` owned by
/// `ApplicationFrameHost.exe` with the app's own `CoreWindow` hosted inside,
/// so the pair carries one title across two processes.
fn same_application(a: &window::SnapshotWindow, b: &window::SnapshotWindow) -> bool {
    if a.pid == b.pid {
        // ApplicationFrameHost frames every packaged app in one process.
        if a.class_name == "ApplicationFrameWindow" && b.class_name == "ApplicationFrameWindow" {
            return a.title == b.title;
        }
        let separate_documents = a.class_name == b.class_name
            && !a.title.is_empty()
            && !b.title.is_empty()
            && a.title != b.title;
        return !separate_documents;
    }
    let frame_and_core = |x: &window::SnapshotWindow, y: &window::SnapshotWindow| {
        x.class_name == "ApplicationFrameWindow" && y.class_name.starts_with("Windows.UI.Core")
    };
    !a.title.is_empty() && a.title == b.title && (frame_and_core(a, b) || frame_and_core(b, a))
}

/// Whether `candidate` is read along with the window a caller named.
///
/// The window that owns the named one is left out: naming a tool window or a
/// dialog asks for it, not for the application window behind it, and the
/// owner's controls would only take the scan's time. One application answers
/// UI Automation one request at a time, so reading the owner as well can
/// leave the named window unread when the time is up.
fn related(named: &window::SnapshotWindow, candidate: &window::SnapshotWindow) -> bool {
    same_application(named, candidate) && !window::owned_by(named.handle, candidate.handle)
}

/// Most window titles a failed lookup suggests.
const MAX_SUGGESTED_TITLES: usize = 5;

/// Finds the one window whose title best matches `query`, or else the menu
/// popup Snapshot showed under that name. Within a Sequence, `@opened` is the
/// window an earlier step opened.
pub(crate) fn find_window<'a>(
    query: &str,
    windows: &'a [window::SnapshotWindow],
) -> Result<&'a window::SnapshotWindow, String> {
    if opened::is_reference(Some(query)) {
        let handle = opened::resolve()?;
        let found = windows
            .iter()
            .find(|candidate| candidate.handle == handle)
            .ok_or_else(|| format!("The window that {} names is not listed", opened::REFERENCE))?;
        crate::deadline::involve(found.pid);
        return Ok(found);
    }
    if let Some((pid, title)) = window::pid_query(query)? {
        let target = window::pid_target(
            pid,
            title,
            windows.iter().map(|w| (w, w.pid, w.title.as_str())),
        )?
        .ok_or_else(|| format!("Window not found: {query}"))?;
        crate::deadline::involve(pid);
        return Ok(target);
    }
    find_titled_window(query, windows).or_else(|error| {
        find_menu_popup(query, windows, |handle| {
            window::is_captionless_popup(handle)
                .then(|| crate::uia::window_root_name(handle))
                .flatten()
        })
        .ok_or(error)
    })
}

/// A menu's popup has no title; Snapshot names it by what UI Automation calls
/// it, the name of its menu ("File"), so a caller passes that name back.
/// `name_of` gives that name, or `None` for a window that is not a popup.
fn find_menu_popup<'a>(
    query: &str,
    windows: &'a [window::SnapshotWindow],
    name_of: impl Fn(isize) -> Option<String>,
) -> Option<&'a window::SnapshotWindow> {
    let query = query.to_lowercase();
    windows
        .iter()
        .filter(|candidate| candidate.title.is_empty())
        .find(|candidate| {
            name_of(candidate.handle).is_some_and(|name| {
                let name = name.to_lowercase();
                name == query || crate::fuzzy::ratio(&query, &name) >= 90.0
            })
        })
}

fn find_titled_window<'a>(
    query: &str,
    windows: &'a [window::SnapshotWindow],
) -> Result<&'a window::SnapshotWindow, String> {
    let query = query.to_lowercase();
    // Window titles carry document names, counts, and the application
    // name ("repo and 6 more pages - Personal - Microsoft Edge"), so a
    // caller names the part they know. Whole-string `ratio` scores such a
    // query by how much of the title it fails to cover, which put even a
    // verbatim prefix of a long title under the cutoff. Score by the best
    // matching window of the title instead, keeping `ratio` so a query
    // that does span the whole title still wins over a partial hit.
    let mut scored: Vec<_> = windows
        .iter()
        .map(|candidate| {
            let title = candidate.title.to_lowercase();
            let mut score = crate::fuzzy::ratio(&query, &title);
            // `partial_ratio` slides the shorter string across the longer
            // one, so a title shorter than the query scores 100 whenever
            // the title appears anywhere in it — "Claude" would beat
            // "Claude Settings" for the query "Claude Settings". Trust it
            // only when the query is the shorter side, which is the case
            // it exists for: naming part of a long title.
            if query.chars().count() <= title.chars().count() {
                score = score.max(crate::fuzzy::partial_ratio(&query, &title));
            }
            (candidate, score)
        })
        .collect();
    let (mut scored, mut misses): (Vec<_>, Vec<_>) =
        scored.drain(..).partition(|(_, score)| *score >= 70.0);
    // Partial matching scores every title containing the query at 100, so
    // ties are now common ("GitHub" against two open tabs). Prefer the
    // shortest title among equals: it is the one the query covers most of,
    // and therefore the closest thing to what was asked for. Only a tie on
    // both score and length is genuinely ambiguous.
    scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.title.chars().count().cmp(&b.0.title.chars().count()))
    });
    let Some((best, best_score)) = scored.first() else {
        // A title changes with what the window shows ("*draft - Notepad"
        // once edited), so name the windows that are there.
        misses.retain(|(candidate, _)| !candidate.title.trim().is_empty());
        misses.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut titles: Vec<String> = Vec::new();
        for (candidate, _) in misses {
            let title = format!("{:?}", candidate.title);
            if !titles.contains(&title) {
                titles.push(title);
            }
        }
        if titles.is_empty() {
            return Err(format!("Window not found: {query}"));
        }
        titles.truncate(MAX_SUGGESTED_TITLES);
        return Err(format!(
            "Window not found: {query}. Closest open windows: {}",
            titles.join(", ")
        ));
    };
    let best_len = best.title.chars().count();
    // Two equally good matches are not always two answers. A packaged
    // (UWP) app is shown through a pair: `ApplicationFrameHost.exe` owns
    // the `ApplicationFrameWindow` that carries the title, and the app's
    // own process owns the `CoreWindow` inside it. They share a title and
    // have *different* pids, so treating that as ambiguous made every
    // packaged app unreachable by name. Only a rival that is neither half
    // of such a pair is a real choice for the caller.
    if scored.iter().skip(1).any(|(candidate, score)| {
        (*score - *best_score).abs() < f64::EPSILON
            && candidate.title.chars().count() == best_len
            && !same_application(best, candidate)
    }) {
        return Err(format!("Window query is ambiguous: {query}"));
    }
    // Known from here on, so that a dialog of the application ends a wait
    // that stops anywhere in reading it.
    crate::deadline::involve(best.pid);
    Ok(best)
}

fn select_scan_targets<'a>(
    options: &ScanOptions,
    foreground: Option<&window::WindowInfo>,
    windows: &'a [window::SnapshotWindow],
) -> Result<Vec<&'a window::SnapshotWindow>, String> {
    if let Some(handle) = options.handle {
        let target = windows
            .iter()
            .find(|candidate| candidate.handle == handle)
            .ok_or_else(|| "The window is no longer open".to_string())?;
        crate::deadline::involve(target.pid);
        let mut application_windows = vec![target];
        if options.alone {
            return Ok(application_windows);
        }
        application_windows.extend(
            windows
                .iter()
                .filter(|candidate| candidate.handle != handle && related(target, candidate)),
        );
        return Ok(application_windows);
    }
    if let Some(query) = options.window.as_deref() {
        let best = find_window(query, windows)?;
        let scoped = window::pid_query(query)?.is_some();
        // Scan the matched window plus everything belonging to the same
        // application: its other windows, and — for a packaged app — the other
        // half of the frame/core pair, which lives in a different process and
        // is where the controls actually are.
        let mut application_windows = vec![best];
        application_windows.extend(windows.iter().filter(|candidate| {
            candidate.handle != best.handle
                && (!scoped || candidate.pid == best.pid)
                && related(best, candidate)
        }));
        return Ok(application_windows);
    }

    let foreground_handle = foreground.map(|window| window.handle);
    let foreground_window = foreground_handle
        .and_then(|handle| windows.iter().find(|candidate| candidate.handle == handle));
    match options.scope {
        SnapshotScope::Foreground => {
            let foreground_window = foreground_window.ok_or_else(|| {
                "No foreground window is available for UI tree scanning".to_string()
            })?;
            let mut application_windows = vec![foreground_window];
            application_windows.extend(windows.iter().filter(|candidate| {
                candidate.handle != foreground_window.handle
                    && same_application(foreground_window, candidate)
            }));
            Ok(application_windows)
        }
        SnapshotScope::All => {
            let mut ordered = Vec::with_capacity(windows.len());
            if let Some(window) = foreground_window {
                ordered.push(window);
            }
            ordered.extend(
                windows
                    .iter()
                    .filter(|candidate| Some(candidate.handle) != foreground_handle),
            );
            Ok(ordered)
        }
    }
}

/// Parameters for the `Snapshot` tool (docs/SPEC.md §6).
///
/// Every field is optional, so `Default` is the "no arguments given" call the
/// MCP client makes when it sends `{}`.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct SnapshotParams {
    #[schemars(description = "UI tree scan scope. Defaults to foreground.")]
    pub scope: Option<SnapshotScope>,
    #[schemars(
        description = "Window title or pid:<id> followed by an optional title. A PID restricts the search to that process."
    )]
    pub window: Option<String>,
    #[schemars(
        description = "Total UIA scan deadline in milliseconds (100-30000). Defaults to 2000 for a single window, 8000 for scope=all."
    )]
    pub timeout_ms: Option<u64>,
    #[schemars(
        description = "Include a PNG screenshot. With window and no display selection, capture that window only. Defaults to false."
    )]
    pub use_vision: Option<BoolOrString>,
    #[schemars(
        description = "Extract browser page content through UI Automation. Requires use_ui_tree=true."
    )]
    pub use_dom: Option<BoolOrString>,
    #[schemars(
        description = "Draw numbered bounding boxes for interactive elements on the screenshot (only applies when use_vision=true). Defaults to true."
    )]
    pub use_annotation: Option<BoolOrString>,
    #[schemars(
        description = "Walk the UIA accessibility tree and include interactive/scrollable elements plus the UI Tree text. Defaults to true."
    )]
    pub use_ui_tree: Option<BoolOrString>,
    #[schemars(
        description = "Number of vertical grid divisions to overlay; only takes effect when height_reference_line is also set."
    )]
    pub width_reference_line: Option<i64>,
    #[schemars(
        description = "Number of horizontal grid divisions to overlay; only takes effect when width_reference_line is also set."
    )]
    pub height_reference_line: Option<i64>,
    #[schemars(
        description = "Zero-based active display indices to restrict the capture to; omit for the full virtual desktop."
    )]
    pub display: Option<ListOrString<i32>>,
    #[schemars(
        description = "Return only elements whose name or automation id contains this text (case-insensitive), instead of the full report. Offscreen Windows list rows are included by name without ids. Use InvokeElement with their exact names."
    )]
    pub find: Option<String>,
    /// Read one matched edit in full. Requires find or role, without summary. Passwords stay hidden.
    pub full_value: Option<bool>,
    /// Include list item values (descriptions) in find, including offscreen native rows.
    pub find_value: Option<bool>,
    #[schemars(
        description = "Return only elements of this control type, such as button or edit (case-insensitive), instead of the full report. Combines with find."
    )]
    pub role: Option<String>,
    #[schemars(
        description = "Maximum number of element lines in the UI tree, after find and role filters. Reports omitted elements. Summary counts still cover all matches."
    )]
    pub max_elements: Option<usize>,
    #[schemars(
        description = "Return only element counts per window and control type, as a cheap first look before narrowing with find or role. Defaults to false."
    )]
    pub summary: Option<BoolOrString>,
    /// From this server only: reads the window known by handle without the
    /// rest of its application.
    #[serde(skip)]
    #[doc(hidden)]
    pub alone: bool,
}

/// Text + optional PNG bytes making up a successful `Snapshot` response.
pub struct SnapshotOutput {
    pub text: String,
    pub png_bytes: Option<Vec<u8>>,
}

/// Internal capture result: the public [`SnapshotOutput`] plus the raw
/// element lists WaitFor polls and Snapshot writes into `state.rs`.
pub struct SnapshotResult {
    pub generation: u32,
    pub text: String,
    pub png_bytes: Option<Vec<u8>>,
    pub interactive_nodes: Vec<state::ElementNode>,
    pub scrollable_nodes: Vec<state::ElementNode>,
    pub informative_nodes: Vec<state::ElementNode>,
    /// Top-level windows targeted by the UI tree scan.
    pub scanned_windows: Vec<isize>,
    /// Whether the scan swept the whole desktop (`scope=all`).
    pub whole_desktop: bool,
    /// Non-empty `ValuePattern` values, as `(owner window, value)` in document
    /// order: what input fields hold, for reporting what an action changed.
    pub value_text: Vec<(isize, String)>,
    pub use_dom: bool,
    pub dom_found: bool,
    pub dom_scroll_percent: f64,
    pub focused_window_title: Option<String>,
    pub window_titles: Vec<String>,
    /// Every window that was to be scanned was read to the end, so what is not
    /// listed is not there.
    pub complete: bool,
    /// Every window was read to the end, except for controls of kinds that
    /// window messages cannot read in a window read through them. Those have
    /// no id to act on, so every control that can be acted on is listed.
    pub actionable_complete: bool,
}

/// Executes the `Snapshot` tool. Any capture failure is wrapped as
/// `"Error capturing desktop state: {e}. Please try again."`.
/// On success, the accessibility-tree state is written to `state.rs` so
/// subsequent Click/Type/Scroll/Move calls can resolve `label`s.
pub fn snapshot(params: &SnapshotParams) -> Result<SnapshotOutput, String> {
    // While locked the foreground window is the lock screen and the desktop
    // cannot be captured; one named window is still reachable.
    if params.window.is_none()
        && params.scope.unwrap_or(SnapshotScope::Foreground) == SnapshotScope::Foreground
    {
        crate::background::ensure_desktop_visible("A Snapshot of the foreground window")?;
    }
    if opt_bool(&params.use_vision, false)? {
        crate::background::ensure_desktop_visible(
            "use_vision=true (use Screenshot with window for an image)",
        )?;
    }
    let mut output = publish(capture(params))?;
    if let Some(note) = crate::background::locked_note() {
        output.text = format!("{note}\n{}", output.text);
    }
    Ok(output)
}

/// A Snapshot of the application owning the top-level window `handle`, for a
/// tool that already knows which window it brought up.
pub(crate) fn snapshot_window(handle: isize) -> Result<SnapshotOutput, String> {
    publish(capture_inner(
        &SnapshotParams::default(),
        uia::ReadMode::Snapshot,
        Some(handle),
        None,
        Duration::ZERO,
        true,
    ))
}

/// A Snapshot's text from its `UI Tree:` section on, leaving out the cursor,
/// displays, desktops and window tables before it: when a tool has just acted
/// on one window and named it, those say nothing about that window and cost
/// the caller more to read than the tree itself.
pub(crate) fn tree_section(text: &str) -> &str {
    text.find("UI Tree:").map_or(text, |start| &text[start..])
}

/// Publishes a capture's element ids as the current desktop state.
fn publish(result: Result<SnapshotResult, String>) -> Result<SnapshotOutput, String> {
    let result =
        result.map_err(|e| format!("Error capturing desktop state: {e}. Please try again."))?;
    Ok(retain(result, state::set_state))
}

/// Begins the note naming the windows read through their window messages.
pub(crate) const READ_BY_MESSAGES: &str = "Read through window messages";

/// How long an action may scan a window, so that the scan, the action and
/// reading its effect fit in the call's limit (`deadline::BASE_LIMIT`).
const ACTION_SCAN_BUDGET_MS: u64 = 1200;

/// A capture of the application owning `handle` that gives its controls ids,
/// for an action reporting the controls it brought up. Only the counts are
/// rendered: the caller reads the node lists.
pub(crate) fn capture_window_with_ids(handle: isize) -> Result<SnapshotResult, String> {
    let params = SnapshotParams {
        use_dom: Some(BoolOrString::Bool(state::last_used_dom(handle))),
        summary: Some(BoolOrString::Bool(true)),
        timeout_ms: Some(ACTION_SCAN_BUDGET_MS),
        ..Default::default()
    };
    capture_inner(
        &params,
        uia::ReadMode::Snapshot,
        Some(handle),
        None,
        Duration::ZERO,
        true,
    )
}

/// [`capture_window_with_ids`] of the popup `handle` alone, without the
/// windows of the application it belongs to.
pub(crate) fn capture_popup_with_ids(handle: isize) -> Result<SnapshotResult, String> {
    let params = SnapshotParams {
        summary: Some(BoolOrString::Bool(true)),
        timeout_ms: Some(ACTION_SCAN_BUDGET_MS),
        alone: true,
        ..Default::default()
    };
    capture_inner(
        &params,
        uia::ReadMode::Snapshot,
        Some(handle),
        None,
        Duration::ZERO,
        true,
    )
}

/// How old a kept read of a window may be for an action to name its control
/// from it rather than read the window again.
const RECENT_READ: Duration = Duration::from_secs(3);

/// The kept read of the window whose title fuzzily matches `query`, or of the
/// latest Snapshot's window, when it is recent, read to the end, and nothing
/// has come up since that it would leave out: no window of the application
/// opened, and no dialog blocks it.
pub(crate) fn recent_read_of(query: Option<&str>) -> Option<state::DesktopState> {
    let handle = match query {
        Some(query) => {
            find_window(query, &window::list_snapshot_windows())
                .ok()?
                .handle
        }
        None => state::latest_target()?,
    };
    let kept = state::kept_state_of(handle)?;
    let fresh = kept
        .taken_at
        .is_some_and(|taken| taken.elapsed() < RECENT_READ);
    if !fresh || !kept.partly_read.is_empty() || !window::is_enabled(handle) {
        return None;
    }
    let shown_since = window::titled_windows_of(window::process_id(handle))
        .iter()
        .any(|shown| !kept.windows.contains(&shown.handle));
    (!shown_since).then_some(kept)
}

/// Like [`capture_window_with_ids`], for the window whose title fuzzily
/// matches `query`, or else the window of the latest Snapshot.
pub(crate) fn capture_named_window_with_ids(query: Option<&str>) -> Result<SnapshotResult, String> {
    let handle = match query {
        Some(_) => None,
        None => {
            let target = state::latest_target()
                .ok_or("No Snapshot names a window yet; pass window with the window's title")?;
            if !crate::window::exists(target) {
                return Err(
                    "The window of the latest Snapshot is closed; pass window with the title of \
                     the one to look in"
                        .to_string(),
                );
            }
            Some(target)
        }
    };
    let use_dom = handle.is_some_and(state::last_used_dom);
    let params = SnapshotParams {
        window: query.map(str::to_string),
        use_dom: Some(BoolOrString::Bool(use_dom)),
        summary: Some(BoolOrString::Bool(true)),
        timeout_ms: Some(ACTION_SCAN_BUDGET_MS),
        ..Default::default()
    };
    capture_inner(
        &params,
        uia::ReadMode::Snapshot,
        handle,
        None,
        Duration::ZERO,
        true,
    )
}

/// A rectangle as `(left, top, right, bottom)`.
type Bounds = (i32, i32, i32, i32);

/// What [`disabled_window_note`] says of such a window.
pub(crate) const TAKES_NO_INPUT: &str = "takes no input now";

/// Why a window's controls are listed without ids: it takes no input while
/// another window of its application (a dialog) is open. Names the windows
/// of the application that do take input.
pub(crate) fn disabled_window_note(label: &str, pid: u32) -> String {
    let open: Vec<String> = window::titled_windows_of(pid)
        .into_iter()
        .filter(|other| {
            window::is_enabled(other.handle)
                && window::is_shown(other.handle)
                && !other.title.trim().is_empty()
                && other.title != label
        })
        .map(|other| format!("{:?}", other.title))
        .collect();
    let mut note = format!(
        "\nWindow {label:?} {TAKES_NO_INPUT}, so its controls have no ids and clicks on it \
         are dropped"
    );
    if open.is_empty() {
        note += ": the application has disabled it (a dialog of it is open, or it is busy).";
    } else {
        note += &format!(
            ": the application has another window open in front of it ({}); answer or close \
             that first.",
            open.join(", ")
        );
    }
    note
}

/// Updates the current capture and keeps its IDs in the observation history.
pub(crate) fn retain_observation(result: SnapshotResult) {
    retain(result, state::set_observed_state);
}

fn retain(result: SnapshotResult, publish_state: fn(state::DesktopState)) -> SnapshotOutput {
    // Controls of kinds window messages cannot read have no id in any read,
    // so they make no window partly read.
    let partly_read = if result.actionable_complete {
        Vec::new()
    } else {
        result.scanned_windows.clone()
    };
    publish_state(state::DesktopState {
        generation: result.generation,
        partly_read,
        taken_at: Some(Instant::now()),
        windows: result.scanned_windows,
        whole_desktop: result.whole_desktop,
        interactive_nodes: result.interactive_nodes,
        scrollable_nodes: result.scrollable_nodes,
        informative_nodes: result.informative_nodes,
        value_text: result.value_text,
        use_dom: result.use_dom,
    });
    SnapshotOutput {
        text: result.text,
        png_bytes: result.png_bytes,
    }
}

/// One window's UI-tree children, pre-formatted for the `UI Tree:` section.
struct WindowTree {
    name: String,
    children: Vec<String>,
}

/// The element Chromium puts around a page. It stays when the page is hidden.
const CHROMIUM_PAGE_HOST: &str = "Chrome Legacy Window";

/// What became of one window's walk.
#[allow(clippy::large_enum_variant)] // short-lived result; avoid an allocation on each window walk
enum WalkWindowResult {
    Success((uia::RawElement, Vec<uia::RawElement>)),
    /// UI Automation read the window until the scan's time ran out.
    Partial((uia::RawElement, Vec<uia::RawElement>)),
    /// UI Automation could not read the window, and its standard controls
    /// were read through their window messages instead.
    Win32(crate::win32_tree::Win32Read),
    /// The provider answered with an error, every time it was asked.
    Failed(String),
    /// The window's thread is not taking messages. A walk would only wait for
    /// its timeout.
    Unresponsive,
    DeadlineExceeded,
}

/// Least time one window's walk is allowed when a capture is about a single
/// application. A slow provider's complete tree a little late beats none: it
/// is reported as an overrun instead of being cut off. A provider that takes
/// longer than this is stuck, and the window is read through its window
/// messages instead.
const SINGLE_WINDOW_GRACE: Duration = Duration::from_millis(2500);

/// Maximum time a window gets to answer the responsiveness probe.
const MAX_RESPONSE_WAIT: Duration = Duration::from_millis(500);
const STALLED_RESPONSE_WAIT: Duration = Duration::from_millis(300);

/// How long a dialog, or a window one blocks, gets to answer UI Automation
/// before its controls are read through their window messages instead.
const MODAL_PROBE_WAIT: Duration = Duration::from_millis(600);

/// The share of what is left of the scan that UI Automation gets for such a
/// window once it answered the probe; the rest is for its window messages.
const MODAL_UIA_SHARE: f32 = 0.6;

/// The share of what is left of the scan that UI Automation gets for any
/// other window; the rest is for its window messages when it takes longer.
const UIA_SHARE: f32 = 0.9;

/// Most time a walk may run past the scan's deadline when the capture is
/// about one application (see [`SINGLE_WINDOW_GRACE`]), so that the call
/// still answers within three seconds.
const GRACE_PAST_DEADLINE: Duration = Duration::from_millis(400);

/// The share of a walk's wait after which a window read one level at a time
/// stops asking, so that what it read arrives before the wait ends.
const LEVEL_WALK_SHARE: f32 = 0.9;

/// How long an application whose walk did not come back gets to answer
/// another request, before its windows are read through their messages.
const UNANSWERED_PROBE: Duration = Duration::from_millis(300);

/// How long to keep re-enumerating while the foreground window is missing
/// from the scan list, and how long to wait between attempts.
const ENUMERATION_SETTLE_TIMEOUT: Duration = Duration::from_millis(500);
const ENUMERATION_SETTLE_INTERVAL: Duration = Duration::from_millis(50);

/// Enumerates the windows Snapshot walks, waiting briefly for a just-created
/// foreground window to show up.
///
/// `GetForegroundWindow` reports a new window as soon as it is activated, but
/// `EnumWindows` and the virtual-desktop manager only include it a moment
/// later — measured at roughly 200ms. Enumerating in that gap yields a list
/// without the very window the caller is trying to scan, and a `foreground`
/// scan then fails with "No foreground window is available for UI tree
/// scanning". That gap is exactly the `App(launch)` -> `Snapshot` sequence,
/// so wait it out instead of reporting a missing window.
fn enumerate_scan_windows(
    foreground: Option<&window::WindowInfo>,
    mut windows: Vec<window::SnapshotWindow>,
) -> Vec<window::SnapshotWindow> {
    let deadline = Instant::now() + ENUMERATION_SETTLE_TIMEOUT;
    loop {
        let Some(foreground) = foreground else {
            return windows;
        };
        if windows
            .iter()
            .any(|candidate| candidate.handle == foreground.handle)
            || Instant::now() >= deadline
        {
            return windows;
        }
        std::thread::sleep(ENUMERATION_SETTLE_INTERVAL);
        windows = window::list_snapshot_windows();
    }
}

/// How a capture walks its windows. Each walk builds its own UIA objects on a
/// thread of its own (see [`walk_window_with_retry`]).
struct Walker {
    mode: uia::ReadMode,
    allow_native_fallback: bool,
    collect_text: bool,
    /// Whether a browser's window is walked through its whole DOM subtree.
    use_dom: bool,
}

impl Walker {
    fn new(
        use_dom: bool,
        collect_text: bool,
        (mode, allow_native_fallback): (uia::ReadMode, bool),
    ) -> Self {
        Self {
            mode,
            allow_native_fallback: allow_native_fallback
                && collect_text
                && mode == uia::ReadMode::Snapshot,
            collect_text,
            use_dom,
        }
    }

    /// Walks the window `handle` — through the DOM condition when `browser`
    /// and the capture asked for it — and says whether the walk finished past
    /// `deadline`.
    fn walk(
        &self,
        (handle, browser): (isize, bool),
        deadline: Instant,
        grace: Duration,
        max_retries: u32,
    ) -> (WalkWindowResult, bool) {
        let result = walk_window_with_retry(
            self,
            self.use_dom && browser,
            HWND(handle as *mut _),
            deadline,
            grace,
            max_retries,
        );
        (result, Instant::now() > deadline)
    }
}

/// Most threads a capture walks windows on.
const MAX_WALK_THREADS: usize = 8;

/// Walks every window in `ordered`, returning the results in the same order.
///
/// Each window's walk is one cross-process cache build answered by that
/// window's own UI thread, so walking them one after another left every other
/// provider idle: a foreground application's three windows took three
/// providers' time back to back, and a `scope=all` sweep the sum of every
/// window on the desktop. The windows are walked on several threads instead,
/// each with its own UIA objects in its own apartment.
fn walk_scan_targets(
    ordered: &[&window::SnapshotWindow],
    use_dom: bool,
    collect_text: bool,
    deadline: Instant,
    grace: Duration,
    max_retries: u32,
    read: (uia::ReadMode, bool),
) -> Result<Vec<(WalkWindowResult, bool)>, String> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, MAX_WALK_THREADS)
        .min(ordered.len());
    let targets: Vec<(isize, bool)> = ordered
        .iter()
        .map(|win| {
            // The watchdog's call context is on this thread, even when UIA
            // walks the window on a scoped worker thread.
            crate::deadline::involve(win.pid);
            (win.handle, win.is_browser())
        })
        .collect();
    let walker = Walker::new(use_dom, collect_text, read);
    if threads <= 1 {
        return Ok(targets
            .into_iter()
            .map(|target| walker.walk(target, deadline, grace, max_retries))
            .collect());
    }

    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<(WalkWindowResult, bool)>>> =
        targets.iter().map(|_| Mutex::new(None)).collect();
    let errors: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<(), String> {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&target) = targets.get(index) else {
                            return Ok(());
                        };
                        let walked = walker.walk(target, deadline, grace, max_retries);
                        *results[index]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = Some(walked);
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("a window walk panicked".to_string()),
            })
            .collect()
    });
    // A worker that could not set up UIA leaves its windows to the others; only
    // a capture where no worker could is an error.
    if errors.len() == threads {
        return Err(errors.into_iter().next().unwrap_or_default());
    }
    Ok(results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .unwrap_or_else(|| {
                    let error = "its reader stopped".to_string();
                    (WalkWindowResult::Failed(error), false)
                })
        })
        .collect())
}

fn bounded_retry_delay(now: Instant, deadline: Instant, requested: Duration) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.min(requested))
}

/// Runs `uia::walk_window` with up to `max_retries` retries and exponential
/// backoff (0.5s, 1s, 2s — docs/SPEC.md "Snapshot 性能設計").
fn walk_window_with_retry(
    walker: &Walker,
    dom: bool,
    hwnd: HWND,
    deadline: Instant,
    grace: Duration,
    max_retries: u32,
) -> WalkWindowResult {
    let mut attempt = 0;
    let mut last_error = None;
    // A UI Automation request would wait for the call before it, which is
    // waiting for a dialog to be answered. That call can be another
    // program's, so a dialog, and a window one blocks, is asked first.
    let handle = hwnd.0 as isize;
    let modal = !window::is_enabled(handle) || crate::win32_tree::is_dialog(hwnd);
    // While a dialog of the application is up, its other windows (a
    // drop-down's list, a shadow) wait on the same request.
    let pid = window::process_id(handle);
    let in_dialog = modal
        || window::titled_windows_of(pid)
            .iter()
            .any(|other| !window::is_enabled(other.handle));
    if crate::semantic::has_unfinished_call(pid)
        || in_dialog
            && deadline
                .checked_duration_since(Instant::now())
                .is_some_and(|remaining| {
                    !crate::semantic::answers_ui_automation(handle, remaining.min(MODAL_PROBE_WAIT))
                })
    {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return WalkWindowResult::DeadlineExceeded;
        };
        if !window::is_responding(hwnd.0 as isize, remaining.min(STALLED_RESPONSE_WAIT)) {
            return WalkWindowResult::Unresponsive;
        }
        // A window the dialog blocks has nothing to act on, so one without
        // standard controls is read in full when it is read as empty.
        let blocked = !window::is_enabled(hwnd.0 as isize);
        return crate::win32_tree::walk_window(hwnd, blocked).map_or_else(
            || {
                WalkWindowResult::Failed(
                    "it is still carrying out an earlier action, and answers no UI Automation \
                     request until that ends"
                        .to_string(),
                )
            },
            WalkWindowResult::Win32,
        );
    }
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return last_error.map_or(WalkWindowResult::DeadlineExceeded, WalkWindowResult::Failed);
        };
        if !window::is_responding(hwnd.0 as isize, remaining.min(MAX_RESPONSE_WAIT)) {
            return WalkWindowResult::Unresponsive;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return last_error.map_or(WalkWindowResult::DeadlineExceeded, WalkWindowResult::Failed);
        };
        // UI Automation's own timeouts bound each request to the window, not
        // a walk made of many: a provider can take every one of them in time
        // and still spend many seconds on a large window, and a request of
        // another program, or of an earlier run of this one, can hold the
        // application past them. The walk goes out on a thread of its own,
        // and the window is read through its window messages when it does
        // not come back in time.
        let (mode, collect_text) = (walker.mode, walker.collect_text);
        let wait = remaining.mul_f32(if modal { MODAL_UIA_SHARE } else { UIA_SHARE })
            + grace.min(GRACE_PAST_DEADLINE);
        let progress = std::sync::Arc::new(uia::LevelWalk::default());
        let shared = std::sync::Arc::clone(&progress);
        // A window read one level at a time can be held up by one element
        // whose provider runs in this process; the application still answers
        // other requests then, and is asked whether it does (below).
        let walked = crate::semantic::ask_within_counting(
            handle,
            wait,
            dom || modal,
            move |automation| -> windows::core::Result<_> {
                uia::set_scan_timeouts(automation, wait, Duration::ZERO)?;
                let window = HWND(handle as *mut core::ffi::c_void);
                if !dom {
                    // Stops early enough for the answer to arrive in time.
                    let stop = Instant::now() + wait.mul_f32(LEVEL_WALK_SHARE);
                    let complete = uia::walk_window_by_level(
                        automation,
                        window,
                        mode,
                        collect_text,
                        stop,
                        &shared,
                    )?;
                    return Ok(shared.read().map(|read| (read, complete)));
                }
                // A page's DOM is many small nodes a browser answers quickly
                // in one piece, and slowly one request at a time.
                let cache_request = uia::build_cache_request(automation, mode)?;
                uia::walk_window(automation, &cache_request, window, mode)
                    .map(|read| Some((read, true)))
            },
        );
        let error = match walked {
            Some(Ok(Some((read, true)))) => {
                // Inspect the raw tree before any caller-supplied name/role filter.
                // Some modal providers return only empty layout containers.
                if !dom
                    && in_dialog
                    && window::is_enabled(handle)
                    && read.1.iter().all(|e| {
                        e.is_offscreen
                            || (e.name.trim().is_empty()
                                && e.value.is_empty()
                                && e.supported_actions.is_empty())
                    })
                {
                    return match crate::win32_tree::walk_window(hwnd, false) {
                        Some(native) if !native.elements.is_empty() => WalkWindowResult::Win32(native),
                        _ => WalkWindowResult::Failed("UI Automation returned no visible controls and window messages found no readable standard controls".into()),
                    };
                }
                return WalkWindowResult::Success(read);
            }
            Some(Ok(Some((read, false)))) => return WalkWindowResult::Partial(read),
            Some(Ok(None)) => return WalkWindowResult::DeadlineExceeded,
            Some(Err(error)) => error,
            None => {
                let pid = window::process_id(handle);
                if let Some(element) = progress.asking() {
                    uia::mark_unanswered(pid, element);
                }
                let left = deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or_default()
                    + grace.min(GRACE_PAST_DEADLINE);
                // The walk did not come back: when the application still
                // answers, what was read is kept; otherwise its controls are
                // read through their window messages.
                if !dom
                    && !modal
                    && crate::semantic::answers_ui_automation(handle, left.min(UNANSWERED_PROBE))
                    && let Some(read) = progress.read()
                {
                    return WalkWindowResult::Partial(read);
                }
                if walker.allow_native_fallback || modal {
                    return crate::win32_tree::walk_window(hwnd, !window::is_enabled(handle))
                        .map_or_else(
                            || {
                                WalkWindowResult::Failed(
                                    "it does not answer UI Automation".to_string(),
                                )
                            },
                            WalkWindowResult::Win32,
                        );
                }
                return WalkWindowResult::DeadlineExceeded;
            }
        };
        if error.code().0 as u32 == UIA_E_TIMEOUT {
            return if walker.allow_native_fallback
                && (!grace.is_zero() || Instant::now() < deadline)
            {
                crate::win32_tree::walk_window(hwnd, false).map_or_else(
                    || WalkWindowResult::Failed("it does not answer UI Automation".to_string()),
                    WalkWindowResult::Win32,
                )
            } else {
                WalkWindowResult::DeadlineExceeded
            };
        }
        let delay = bounded_retry_delay(
            Instant::now(),
            deadline,
            Duration::from_millis(500 * (1u64 << attempt)),
        );
        match delay {
            Some(delay) if attempt < max_retries => std::thread::sleep(delay),
            _ => return WalkWindowResult::Failed(error.message()),
        }
        last_error = Some(error.message());
        attempt += 1;
    }
}

/// The action verb for a control behind another window: InvokeElement's
/// patterns still reach it, a coordinate click would hit the window in front.
const COVERED_ACTION: &str = "covered by another window";

/// What to print as an element's action. Being covered only matters to a tool
/// that clicks, which background mode does not.
fn action_verb(covered: bool, verb: &'static str, clicks_land: bool) -> &'static str {
    if covered && clicks_land {
        COVERED_ACTION
    } else {
        verb
    }
}

/// Whether a click at `node`'s center would land on a different window.
///
/// UI Automation reports a control behind another window as though it were
/// visible. The two halves of a packaged app's frame/core pair are one
/// surface, so neither covers the other.
fn is_covered(
    node: &state::ElementNode,
    owner: &window::SnapshotWindow,
    owner_root: isize,
    windows: &[window::SnapshotWindow],
) -> bool {
    let Some(hit) = window::root_window_at(node.center.0, node.center.1) else {
        return false;
    };
    if hit == owner.handle || hit == owner_root {
        return false;
    }
    !windows.iter().any(|candidate| {
        candidate.handle == hit && candidate.pid != owner.pid && same_application(owner, candidate)
    })
}

/// Whether one of the windows `listing` an element is in front of `handle`.
/// `windows` are in the order `EnumWindows` gives, front to back.
fn listed_in_front(listing: &[isize], handle: isize, windows: &[window::SnapshotWindow]) -> bool {
    windows
        .iter()
        .map(|window| window.handle)
        .take_while(|other| *other != handle)
        .any(|other| listing.contains(&other))
}

/// Whether a name carries something to read. Icon fonts (Segoe Fluent Icons,
/// MDL2 Assets) draw glyphs from the Private Use Area, and a text element
/// holding only such a glyph reads as `text ""`.
fn has_readable_text(name: &str) -> bool {
    name.chars()
        .any(|c| !c.is_whitespace() && !('\u{E000}'..='\u{F8FF}').contains(&c))
}

/// A name on one line: a multi-line name ("Ln 1,\n Col 5") would otherwise
/// break the tree it is printed in.
pub(crate) fn display_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Longest field value printed on an element line.
const MAX_SHOWN_VALUE_CHARS: usize = 60;

fn setting(node: &state::ElementNode) -> String {
    setting_with_value(node, false)
}

fn setting_with_value(node: &state::ElementNode, full: bool) -> String {
    let mut text = String::new();
    if !node.states.is_empty() {
        text += &format!(", state={}", node.states.join("+"));
    }
    if let Some(percent) = node.scroll_position.vertical {
        text += &format!(", scroll={percent:.0}%");
    }
    if let Some(percent) = node.scroll_position.horizontal {
        text += &format!(", scroll_x={percent:.0}%");
    }
    if full {
        match crate::semantic::full_edit_value(node) {
            Some(value) => text += &format!(", value={}", serde_json::Value::String(value)),
            None => text += ", full value unavailable or protected",
        }
    } else {
        text += &shown_value(&node.name, &node.value);
    }
    text
}

fn shown_value(name: &str, value: &str) -> String {
    let mut text = String::new();
    let value = display_name(value);
    // Many controls repeat their name as their value.
    if !value.is_empty() && value != display_name(name) {
        let shown: String = value.chars().take(MAX_SHOWN_VALUE_CHARS).collect();
        let more = if shown.len() < value.len() { "…" } else { "" };
        text += &format!(", value=\"{shown}{more}\"");
    }
    text
}

fn format_tree_line(node: &state::ElementNode, action: &str) -> String {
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

/// How far apart two same-named controls can sit and still be the same thing
/// drawn twice. Measured against real pages, the stacked pairs land within a
/// few pixels of each other (a list item and the link inside it differ by 4).
const STACKED_NODE_TOLERANCE: i32 = 12;

/// Removes elements that repeat a name already claimed at effectively the same
/// place.
///
/// Web content routinely nests an interactive control inside a wrapper that
/// carries the same accessible name — a `listitem` holding a `hyperlink`, a
/// button inside its own group — and both satisfy the interactive filter. The
/// model then sees two ids for one visible control and can pick the wrapper,
/// which is not always the thing that responds to a click. Keep the first
/// occurrence, which is the outermost element in document order and the one
/// whose bounds the later duplicate sits inside.
///
/// Two same-named nodes of *different* control types merge when they are
/// merely close: that is the wrapper case — a `listitem` holding a
/// `hyperlink`, a button inside its own `group`. Two of the *same* type merge
/// only when they sit at essentially the same point, because a row of
/// same-typed controls sharing a name (a toolbar of `button`s labelled "More",
/// icons 16px apart) is a set of genuinely distinct targets, while a provider
/// reporting one control twice puts both copies on the identical pixel — which
/// Files' address bar and filename field both do.
///
/// A wrapper that offers no action of its own gives way to the control it
/// holds when that one does: Calculator's function panels put each toggle
/// button inside a list item of the same name, and only the button opens its
/// flyout.
///
/// Candidates are grouped by name rather than compared against everything kept
/// so far. The scan used to be quadratic, which a DOM capture makes expensive:
/// `use_dom=true` feeds this every text node on the page.
struct KeptNode {
    center: (i32, i32),
    control_type: String,
    /// Where the node that stands for it is in the list.
    index: usize,
    acts: bool,
    bounds: (i32, i32, i32, i32),
}

/// How far apart two nodes of the same type and name can sit and still be one
/// control the provider reported twice, rather than two adjacent controls.
const EXACT_DUPLICATE_TOLERANCE: i32 = 2;

/// Whether `inner` lies within `outer`, both `(left, top, right, bottom)`.
fn contains(outer: (i32, i32, i32, i32), inner: (i32, i32, i32, i32)) -> bool {
    outer.0 <= inner.0 && outer.1 <= inner.1 && inner.2 <= outer.2 && inner.3 <= outer.3
}

fn dedupe_stacked_nodes(nodes: &mut Vec<state::ElementNode>) {
    // Keyed by name, so a candidate is only compared against the handful of
    // nodes sharing its name instead of everything kept so far.
    let mut kept: std::collections::HashMap<String, Vec<KeptNode>> =
        std::collections::HashMap::new();
    let mut keep = vec![true; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        let name = node.name.trim();
        if name.is_empty() {
            continue;
        }
        let (x, y) = node.center;
        let acts = !node.supported_actions.is_empty();
        let entries = kept.entry(name.to_string()).or_default();
        let duplicate = entries.iter_mut().find(|kept| {
            let tolerance = if kept.control_type == node.control_type {
                EXACT_DUPLICATE_TOLERANCE
            } else {
                STACKED_NODE_TOLERANCE
            };
            (kept.center.0 - x).abs() <= tolerance && (kept.center.1 - y).abs() <= tolerance
        });
        match duplicate {
            // Only what lies inside the wrapper is what it wraps. The wrapper's
            // place stays what later nodes are compared with, so the swap does
            // not reach further than the wrapper did.
            Some(wrapper)
                if acts && !wrapper.acts && contains(wrapper.bounds, node.bounding_box) =>
            {
                keep[wrapper.index] = false;
                wrapper.index = index;
                wrapper.acts = true;
            }
            Some(_) => keep[index] = false,
            None => entries.push(KeptNode {
                center: (x, y),
                control_type: node.control_type.clone(),
                index,
                acts,
                bounds: node.bounding_box,
            }),
        }
    }
    let mut flags = keep.into_iter();
    nodes.retain(|_| flags.next().unwrap_or(true));
}

/// The short report `find`, `role` and `summary` return instead of the desktop
/// tables and the full tree. Every element line costs the caller reading, so it
/// carries only what choosing an id needs.
#[derive(Default)]
struct Narrowing {
    full_value: bool,
    find_value: bool,
    find: Option<String>,
    role: Option<String>,
    summary: bool,
}

/// A row outside the viewport has no actionable element id.
struct HiddenRow {
    owner: isize,
    row: usize,
    name: String,
    value: String,
}

/// The rows that `find` names and no view shows, of the lists among the
/// controls that `meant` lets through.
pub(super) fn hidden_list_matches(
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
/// An unread window or an interrupted native scan cannot prove an exact count.
pub(super) fn count_matches(
    result: &SnapshotResult,
    find: &str,
    role: Option<&str>,
) -> Result<usize, String> {
    if !result.complete {
        let reason = result.text.lines().find(|line| {
            line.starts_with("UI Tree Scan: truncated")
                || line.starts_with("Not responding")
                || line.starts_with("Could not be read")
                || line.starts_with(READ_BY_MESSAGES)
                || line.contains(TAKES_NO_INPUT)
        });
        return Err(match reason {
            Some(line) => format!("Window read incomplete: {line}"),
            None => "Window read incomplete".into(),
        });
    }
    let filter = Narrowing {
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

impl Narrowing {
    fn from_params(params: &SnapshotParams) -> Result<Option<Self>, String> {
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
            (summary || find.is_some() || role.is_some()).then_some(Self {
                full_value,
                find_value: params.find_value.unwrap_or(false),
                find,
                role,
                summary,
            }),
        )
    }

    fn matches(&self, node: &state::ElementNode) -> bool {
        self.role
            .as_ref()
            .is_none_or(|role| node.control_type.to_lowercase() == *role)
            && self.find.as_ref().is_none_or(|text| {
                display_name(&node.name).to_lowercase().contains(text)
                    || node.automation_id.to_lowercase().contains(text)
                    || (self.find_value
                        && node.control_type == "listitem"
                        && display_name(&node.value).to_lowercase().contains(text))
            })
    }

    /// Read native rows without scrolling or creating ids for invisible items.
    fn offscreen(&self, elements: &[(&state::ElementNode, bool)]) -> (Vec<HiddenRow>, bool) {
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
        let complete = crate::list_view::visit_names(&lists, |list, row, name, read_value| {
            if visible.contains(&(list, row)) {
                return true;
            }
            let named = display_name(name).to_lowercase().contains(find)
                || crate::list_view::row_id(row).to_lowercase().contains(find);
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
        })
        .is_some();
        (rows, complete)
    }

    /// `elements` pairs each node with whether another window covers it, and
    /// `windows` names the owner handles. Text has no id: it cannot be acted on.
    fn render(
        &self,
        windows: &[(isize, String)],
        elements: &[(&state::ElementNode, bool)],
        scan_complete: bool,
        max_elements: Option<usize>,
    ) -> String {
        let mut matched: Vec<_> = elements
            .iter()
            .filter(|(node, _)| self.matches(node))
            .collect();
        matched.sort_unstable_by_key(|(node, _)| node.element_id);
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
        if self.full_value && count != 1 {
            lines.push("Full value requires a single matching edit.".into());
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
        matched.truncate(limit);
        hidden.truncate(limit - matched.len());
        for (handle, name) in windows {
            let owned: Vec<_> = matched
                .iter()
                .filter(|(node, _)| node.owner_handle == *handle)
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
                for (node, _) in &owned {
                    *counts.entry(node.control_type.as_str()).or_default() += 1;
                }
                lines.extend(
                    counts
                        .iter()
                        .map(|(control_type, count)| format!("  {control_type}: {count}")),
                );
                continue;
            }
            lines.extend(owned.iter().map(|(node, covered)| {
                let identity = if node.automation_id.trim().is_empty() {
                    String::new()
                } else {
                    format!(" #{}", node.automation_id)
                };
                let covered = format!(
                    "{}{}",
                    disabled_mark(node),
                    if *covered { " [covered]" } else { "" }
                );
                let id = if node.informative {
                    String::new()
                } else {
                    format!("id={} ", node.element_id)
                };
                let identity = format!(
                    "{identity}{}",
                    setting_with_value(node, self.full_value && count == 1)
                );
                format!(
                    "  {id}{} \"{}\"{identity} ({},{}){covered}",
                    node.control_type,
                    display_name(&node.name),
                    node.center.0,
                    node.center.1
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

fn format_informative_line(node: &state::ElementNode) -> String {
    format!(
        "({},{}) {} \"{}\"{}",
        node.center.0,
        node.center.1,
        node.control_type,
        display_name(&node.name),
        disabled_mark(node)
    )
}

fn append_element_limit_note(text: &mut String, omitted: usize, max_elements: Option<usize>) {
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
fn disabled_mark(node: &state::ElementNode) -> &'static str {
    if node.disabled { " [disabled]" } else { "" }
}

/// For each element, whether no other of its window has the same type,
/// automation id and name — which is what lets it be recognized again after
/// the application rebuilt its tree.
fn unique_identities(elements: &[uia::RawElement]) -> Vec<bool> {
    let identity =
        |el: &uia::RawElement| (el.control_type, el.automation_id.clone(), el.name.clone());
    let mut counts = std::collections::HashMap::<_, usize>::new();
    for element in elements {
        *counts.entry(identity(element)).or_default() += 1;
    }
    elements
        .iter()
        .map(|element| counts[&identity(element)] == 1)
        .collect()
}

/// A window's name for a message.
fn window_name(win: &window::SnapshotWindow) -> String {
    if win.title.is_empty() {
        win.class_name.clone()
    } else {
        win.title.clone()
    }
}

fn raw_to_node(
    el: &uia::RawElement,
    generation: u32,
    owner_handle: isize,
    element_index: usize,
    window_element_base: usize,
) -> Option<state::ElementNode> {
    let (left, top, right, bottom) = (el.rect.left, el.rect.top, el.rect.right, el.rect.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some(state::ElementNode {
        element_id: state::element_id(generation, window_element_base + element_index),
        parent_id: el
            .parent_index
            .map(|index| state::element_id(generation, window_element_base + index)),
        owner_handle,
        runtime_id: el.runtime_id.clone(),
        automation_id: el.automation_id.clone(),
        supported_actions: el.supported_actions.clone(),
        name: el.name.clone(),
        control_type: uia::control_type_name(el.control_type),
        center: element_center(el, (left, top, right, bottom)),
        bounding_box: (left, top, right, bottom),
        has_focus: el.has_keyboard_focus,
        states: el.states.clone(),
        value: el.value.clone(),
        scroll_position: el.scroll_position,
        native_window: el.native_window,
        list_view: el.list_view,
        ..Default::default()
    })
}

/// The point to click for an element.
///
/// Prefers the provider's own clickable point, which is the only value that
/// accounts for non-rectangular and partly covered controls. It is accepted
/// only when it actually falls inside the element's bounds — some providers
/// report a stale or out-of-bounds point — and otherwise the geometric
/// center stands.
fn element_center(el: &uia::RawElement, bounds: (i32, i32, i32, i32)) -> (i32, i32) {
    let (left, top, right, bottom) = bounds;
    if let Some((x, y)) = el.clickable_point
        && x >= left
        && x < right
        && y >= top
        && y < bottom
    {
        return (x, y);
    }
    (left + (right - left) / 2, top + (bottom - top) / 2)
}

fn inside_rect(el: &uia::RawElement, bounds: &windows::Win32::Foundation::RECT) -> bool {
    el.rect.right > bounds.left
        && el.rect.left < bounds.right
        && el.rect.bottom > bounds.top
        && el.rect.top < bounds.bottom
}

fn rects_intersect(
    a: &windows::Win32::Foundation::RECT,
    b: &windows::Win32::Foundation::RECT,
) -> bool {
    a.right > b.left && a.left < b.right && a.bottom > b.top && a.top < b.bottom
}

fn clip_node_to_rect(
    mut node: state::ElementNode,
    region: Option<&windows::Win32::Foundation::RECT>,
) -> Option<state::ElementNode> {
    let Some(region) = region else {
        return Some(node);
    };
    let (left, top, right, bottom) = node.bounding_box;
    let left = left.max(region.left);
    let top = top.max(region.top);
    let right = right.min(region.right);
    let bottom = bottom.min(region.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    node.bounding_box = (left, top, right, bottom);
    node.center = (left + (right - left) / 2, top + (bottom - top) / 2);
    Some(node)
}

/// Renders the `UI Tree:` box-drawing text: `desktop` root, one `window
/// "..."` child per window that contributed elements, each followed by its
/// interactive/scrollable element lines.
fn render_tree(window_trees: &[WindowTree]) -> String {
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

/// Renders a simple space-padded table (header, dashed rule, rows) —
/// structurally equivalent to the Python reference's `tabulate(tablefmt=
/// "simple")` output without pulling in a table-formatting dependency.
fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(
        headers
            .iter()
            .enumerate()
            .map(|(i, h)| format!("{:<width$}", h, width = widths[i]))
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
                .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string(),
        );
    }
    lines.join("\n")
}

fn window_status(handle: isize) -> String {
    if window::is_minimized(handle) {
        "Minimized".to_string()
    } else if window::is_maximized(handle) {
        "Maximized".to_string()
    } else {
        "Normal".to_string()
    }
}

const WINDOW_TABLE_HEADERS: &[&str] = &[
    "Name", "Depth", "Status", "Width", "Height", "Handle", "PID",
];

fn window_table_row(window: &window::WindowInfo, depth: usize) -> Vec<String> {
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

/// Most areas without exposed content to list.
const MAX_UNREAD_AREAS: usize = 4;
/// Side of the cells a window is divided into to find such areas, in pixels.
const UNREAD_CELL: i32 = 24;
/// Smallest such area worth listing, in cells on each side.
const MIN_UNREAD_CELLS: (usize, usize) = (5, 4);
/// Smallest share of the window such an area must cover.
const MIN_UNREAD_SHARE: f64 = 0.03;

/// The largest rectangles of a window that UI Automation exposes no control
/// or text in, largest first, as `(area, line)`. A grid, canvas or tree the
/// application draws itself shows up here, and so does an empty panel; either
/// way only a picture of the window tells what is there.
fn unread_areas_of(
    window_label: &str,
    handle: isize,
    elements: &[uia::RawElement],
) -> Vec<(i64, String)> {
    let Some((left, top, width, height)) = window::get_window_rect(handle) else {
        return Vec::new();
    };
    let columns = (width / UNREAD_CELL).max(0) as usize;
    let rows = (height / UNREAD_CELL).max(0) as usize;
    if columns < MIN_UNREAD_CELLS.0 || rows < MIN_UNREAD_CELLS.1 {
        return Vec::new();
    }
    let mut taken = vec![false; columns * rows];
    let inside = |outer: &windows::Win32::Foundation::RECT,
                  inner: &windows::Win32::Foundation::RECT| {
        let (x, y) = (
            inner.left + (inner.right - inner.left) / 2,
            inner.top + (inner.bottom - inner.top) / 2,
        );
        (outer.left..outer.right).contains(&x) && (outer.top..outer.bottom).contains(&y)
    };
    // Scroll bars, their buttons along the edge, and column headings frame
    // what a container shows rather than show it.
    let frame_part = |container: &uia::RawElement, part: &uia::RawElement| {
        use windows::Win32::UI::Accessibility::{
            UIA_ButtonControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
            UIA_ScrollBarControlTypeId, UIA_ThumbControlTypeId,
        };
        const EDGE: i32 = 24;
        let (outer, inner) = (container.rect, part.rect);
        let at_edge = inner.left - outer.left < EDGE
            || outer.right - inner.right < EDGE
            || inner.top - outer.top < EDGE
            || outer.bottom - inner.bottom < EDGE;
        [
            UIA_ScrollBarControlTypeId,
            UIA_ThumbControlTypeId,
            UIA_HeaderControlTypeId,
            UIA_HeaderItemControlTypeId,
        ]
        .iter()
        .any(|kind| kind.0 == part.control_type)
            || part.control_type == UIA_ButtonControlTypeId.0 && at_edge
    };
    // A container (a pane, a grid, a list) that shows UI Automation nothing
    // inside it is where an application draws what it shows itself.
    let empty_container = |element: &uia::RawElement| {
        use windows::Win32::UI::Accessibility::{
            UIA_CustomControlTypeId, UIA_DataGridControlTypeId, UIA_GroupControlTypeId,
            UIA_ListControlTypeId, UIA_PaneControlTypeId, UIA_TableControlTypeId,
            UIA_TreeControlTypeId,
        };
        [
            UIA_PaneControlTypeId,
            UIA_TableControlTypeId,
            UIA_DataGridControlTypeId,
            UIA_ListControlTypeId,
            UIA_TreeControlTypeId,
            UIA_GroupControlTypeId,
            UIA_CustomControlTypeId,
        ]
        .iter()
        .any(|kind| kind.0 == element.control_type)
            && !elements.iter().any(|other| {
                !std::ptr::eq(other, element)
                    && !other.is_offscreen
                    && !frame_part(element, other)
                    && other.control_type != uia::WINDOW_CONTROL_TYPE
                    && (other.rect.right - other.rect.left) * (other.rect.bottom - other.rect.top)
                        < (element.rect.right - element.rect.left)
                            * (element.rect.bottom - element.rect.top)
                    && inside(&element.rect, &other.rect)
            })
    };
    for element in elements {
        let rect = element.rect;
        if element.is_offscreen
            || empty_container(element)
            || element.control_type == uia::WINDOW_CONTROL_TYPE
            || rect.right <= rect.left
            || rect.bottom <= rect.top
            || rect.right <= left
            || rect.bottom <= top
            || rect.left >= left + width
            || rect.top >= top + height
        {
            continue;
        }
        let cell = |value: i32, origin: i32, count: usize| {
            (((value - origin) / UNREAD_CELL).max(0) as usize).min(count)
        };
        let (first_column, last_column) = (
            cell(rect.left, left, columns),
            cell(rect.right - 1, left, columns - 1),
        );
        let (first_row, last_row) = (
            cell(rect.top, top, rows),
            cell(rect.bottom - 1, top, rows - 1),
        );
        for row in first_row..=last_row.min(rows - 1) {
            for column in first_column..=last_column.min(columns - 1) {
                taken[row * columns + column] = true;
            }
        }
    }
    let window_cells = (columns * rows) as f64;
    let mut areas = Vec::new();
    while areas.len() < MAX_UNREAD_AREAS {
        let Some((column, row, wide, high)) = largest_free_rectangle(&taken, columns, rows) else {
            break;
        };
        if wide < MIN_UNREAD_CELLS.0
            || high < MIN_UNREAD_CELLS.1
            || (wide * high) as f64 / window_cells < MIN_UNREAD_SHARE
        {
            break;
        }
        for r in row..row + high {
            for c in column..column + wide {
                taken[r * columns + c] = true;
            }
        }
        let (x, y) = (
            left + column as i32 * UNREAD_CELL,
            top + row as i32 * UNREAD_CELL,
        );
        let (w, h) = (wide as i32 * UNREAD_CELL, high as i32 * UNREAD_CELL);
        areas.push((
            i64::from(w) * i64::from(h),
            format!("({x},{y}) size {w}x{h} in {window_label:?}"),
        ));
    }
    areas
}

/// The largest all-free rectangle of a grid, as `(column, row, width,
/// height)` in cells, found row by row from the heights of free columns.
fn largest_free_rectangle(
    taken: &[bool],
    columns: usize,
    rows: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut heights = vec![0usize; columns];
    let mut best: Option<(usize, usize, usize, usize)> = None;
    for row in 0..rows {
        for column in 0..columns {
            heights[column] = if taken[row * columns + column] {
                0
            } else {
                heights[column] + 1
            };
        }
        // Largest rectangle under the histogram of `heights`.
        let mut stack: Vec<usize> = Vec::new();
        for column in 0..=columns {
            let height = if column < columns { heights[column] } else { 0 };
            while let Some(&top) = stack.last() {
                if heights[top] <= height {
                    break;
                }
                stack.pop();
                let start = stack.last().map_or(0, |&below| below + 1);
                let (wide, high) = (column - start, heights[top]);
                if best.is_none_or(|(_, _, w, h)| wide * high > w * h) {
                    best = Some((start, row + 1 - high, wide, high));
                }
            }
            stack.push(column);
        }
    }
    best.filter(|(_, _, wide, high)| wide * high > 0)
}

fn focused_window_text(foreground: &Option<window::WindowInfo>) -> String {
    match foreground {
        None => "No active window found".to_string(),
        Some(w) => format_table(WINDOW_TABLE_HEADERS, &[window_table_row(w, 0)]),
    }
}

fn desktop_table(desktops: &[vdm::VirtualDesktop]) -> String {
    format_table(
        &["Name"],
        &desktops
            .iter()
            .map(|desktop| vec![desktop.name.clone()])
            .collect::<Vec<_>>(),
    )
}

// --- Annotated-screenshot drawing -----------------------------------------

fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> image::Rgba<u8> {
    let c = value * saturation;
    let hh = (hue / 60.0) % 6.0;
    let x = c * (1.0 - (hh % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hh as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = value - c;
    image::Rgba([
        ((r1 + m) * 255.0).round() as u8,
        ((g1 + m) * 255.0).round() as u8,
        ((b1 + m) * 255.0).round() as u8,
        255,
    ])
}

/// A distinct, deterministic color per element index (golden-angle hue
/// spacing keeps adjacent indices visually distinguishable).
fn index_color(index: usize) -> image::Rgba<u8> {
    let hue = (index as f64 * 137.508) % 360.0;
    hsv_to_rgb(hue, 0.65, 0.95)
}

fn put_pixel_checked(image: &mut image::RgbaImage, x: i32, y: i32, color: image::Rgba<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
        image.put_pixel(x as u32, y as u32, color);
    }
}

fn draw_rect_outline(
    image: &mut image::RgbaImage,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: image::Rgba<u8>,
    thickness: i32,
) {
    for t in 0..thickness {
        for x in x1..x2 {
            put_pixel_checked(image, x, y1 + t, color);
            put_pixel_checked(image, x, y2 - 1 - t, color);
        }
        for y in y1..y2 {
            put_pixel_checked(image, x1 + t, y, color);
            put_pixel_checked(image, x2 - 1 - t, y, color);
        }
    }
}

/// 3x5 bitmap digits (no embedded font needed — SPEC allows a simple
/// bitmap/box readout for element numbers). Each row's low 3 bits are
/// pixels, MSB-first (left column = bit 2).
const DIGIT_FONT: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b001, 0b001], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

const DIGIT_SCALE: i32 = 2;

fn digit_width() -> i32 {
    3 * DIGIT_SCALE + 1
}

fn digit_height() -> i32 {
    5 * DIGIT_SCALE
}

fn draw_digit(image: &mut image::RgbaImage, x: i32, y: i32, digit: usize, color: image::Rgba<u8>) {
    for (row_idx, row) in DIGIT_FONT[digit].iter().enumerate() {
        for col in 0..3 {
            if row & (1 << (2 - col)) != 0 {
                for dy in 0..DIGIT_SCALE {
                    for dx in 0..DIGIT_SCALE {
                        put_pixel_checked(
                            image,
                            x + col * DIGIT_SCALE + dx,
                            y + row_idx as i32 * DIGIT_SCALE + dy,
                            color,
                        );
                    }
                }
            }
        }
    }
}

/// Draws a filled label rectangle with `index`'s digits in white at `(x, y)`
/// (top-left corner).
fn draw_label(image: &mut image::RgbaImage, x: i32, y: i32, index: usize, color: image::Rgba<u8>) {
    let digits: Vec<usize> = index
        .to_string()
        .chars()
        .filter_map(|c| c.to_digit(10))
        .map(|d| d as usize)
        .collect();
    let width = digit_width() * digits.len() as i32 + 2;
    let height = digit_height() + 2;
    for dy in 0..height {
        for dx in 0..width {
            put_pixel_checked(image, x + dx, y + dy, color);
        }
    }
    let white = image::Rgba([255, 255, 255, 255]);
    for (i, digit) in digits.iter().enumerate() {
        draw_digit(
            image,
            x + 1 + i as i32 * digit_width(),
            y + 1,
            *digit,
            white,
        );
    }
}

/// Draws a numbered bounding box for each `interactive_nodes` entry
/// (scrollable nodes are not drawn — they have no visual box in the Python
/// reference either, only `label` addressability).
fn draw_annotations(
    image: &mut image::RgbaImage,
    nodes: &[state::ElementNode],
    skips: &[bool],
    capture_left: i32,
    capture_top: i32,
    scale: f64,
) {
    for (index, node) in nodes.iter().enumerate() {
        if skips.get(index).copied().unwrap_or(false) {
            continue;
        }
        let (left, top, right, bottom) = node.bounding_box;
        let x1 = (((left - capture_left) as f64) * scale).round() as i32;
        let y1 = (((top - capture_top) as f64) * scale).round() as i32;
        let x2 = (((right - capture_left) as f64) * scale).round() as i32;
        let y2 = (((bottom - capture_top) as f64) * scale).round() as i32;
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        let color = index_color(index);
        draw_rect_outline(image, x1, y1, x2, y2, color, 2);
        let label_y = if y1 - digit_height() - 3 >= 0 {
            y1 - digit_height() - 3
        } else {
            y2 + 2
        };
        draw_label(image, x1, label_y, index, color);
    }
}

// --- Capture ---------------------------------------------------------------

/// Runs the full capture: window enumeration, the UIA tree walk (if
/// `use_ui_tree`), the screenshot + annotation (if `use_vision`), and
/// assembles the response text. Returns a caller-facing error message (not
/// yet wrapped with "Error capturing desktop state: ...").
pub fn capture(params: &SnapshotParams) -> Result<SnapshotResult, String> {
    let grace = if params.timeout_ms.is_none() && params.scope != Some(SnapshotScope::All) {
        SINGLE_WINDOW_GRACE
    } else {
        Duration::ZERO
    };
    capture_inner(params, uia::ReadMode::Snapshot, None, None, grace, true)
}

/// Validate caller input separately from failures reading a live desktop.
pub fn validate_params(params: &SnapshotParams) -> Result<(), String> {
    ScanOptions::resolve(params.scope, params.window.clone(), params.timeout_ms)?;
    opt_bool(&params.use_vision, false)?;
    opt_bool(&params.use_annotation, true)?;
    let narrowed =
        opt_bool(&params.summary, false)? || params.find.is_some() || params.role.is_some();
    if narrowed && !opt_bool(&params.use_ui_tree, true)? {
        return Err("find, role and summary require use_ui_tree=true".to_string());
    }
    let use_dom = opt_bool(&params.use_dom, false)?;
    let use_ui_tree = opt_bool(&params.use_ui_tree, true)?;
    if use_dom && !use_ui_tree {
        return Err("use_dom=true requires use_ui_tree=true".to_string());
    }
    if let Some(indices) = &params.display {
        let indices = indices.clone().into_list()?;
        if let Some(index) = indices.iter().find(|&&index| index < 0) {
            return Err(format!("Invalid display index {index}"));
        }
    }
    Ok(())
}

/// A capture for a caller that reads the element lists rather than the
/// rendered response — `WaitFor`, polling several times a second. Skips the
/// table, tree and desktop-listing formatting, which that caller discards.
pub fn capture_for_polling(params: &SnapshotParams) -> Result<SnapshotResult, String> {
    capture_inner(
        params,
        uia::ReadMode::TextPoll,
        None,
        None,
        Duration::ZERO,
        false,
    )
}

/// Element waits need names and actionability, but do not read values or focus.
pub(crate) fn capture_for_element_polling(
    params: &SnapshotParams,
    watch_roots: &mut Vec<isize>,
) -> Result<SnapshotResult, String> {
    capture_inner(
        params,
        uia::ReadMode::ElementPoll,
        None,
        Some(watch_roots),
        Duration::ZERO,
        false,
    )
}

/// A polling capture of the application owning the top-level window `handle`,
/// for a tool reading back the effect of acting on it. Reads the page or the
/// whole browser like the last Snapshot of that window did. When the report
/// can reuse it, include action identities without rendering a response.
pub(crate) fn capture_window_for_polling(
    handle: isize,
    for_report: bool,
) -> Result<SnapshotResult, String> {
    let use_dom = state::last_used_dom(handle);
    let params = SnapshotParams {
        use_dom: Some(BoolOrString::Bool(use_dom)),
        ..Default::default()
    };
    capture_inner(
        &params,
        if for_report {
            uia::ReadMode::Snapshot
        } else {
            uia::ReadMode::TextPoll
        },
        Some(handle),
        None,
        Duration::ZERO,
        false,
    )
}

fn capture_inner(
    params: &SnapshotParams,
    mode: uia::ReadMode,
    handle: Option<isize>,
    watch_roots: Option<&mut Vec<isize>>,
    grace: Duration,
    needs_text: bool,
) -> Result<SnapshotResult, String> {
    capture_inner_with_format(
        params,
        mode,
        handle,
        watch_roots,
        grace,
        needs_text,
        screenshot::ScreenshotFormat::Png,
    )
}

/// Capture for the `Screenshot` tool: text plus the image in `format`.
pub(crate) fn capture_screenshot(
    params: &SnapshotParams,
    format: screenshot::ScreenshotFormat,
) -> Result<(String, Option<Vec<u8>>), String> {
    let result = capture_inner_with_format(
        params,
        uia::ReadMode::Snapshot,
        None,
        None,
        Duration::ZERO,
        true,
        format,
    )?;
    Ok((result.text, result.png_bytes))
}

fn capture_inner_with_format(
    params: &SnapshotParams,
    mode: uia::ReadMode,
    handle: Option<isize>,
    watch_roots: Option<&mut Vec<isize>>,
    grace: Duration,
    needs_text: bool,
    image_format: screenshot::ScreenshotFormat,
) -> Result<SnapshotResult, String> {
    let action_identities = mode == uia::ReadMode::Snapshot;
    let generation = state::next_generation();
    let mut scan_options =
        ScanOptions::resolve(params.scope, params.window.clone(), params.timeout_ms)?;
    scan_options.handle = handle;
    scan_options.alone = params.alone;
    let use_vision = opt_bool(&params.use_vision, false)?;
    let use_dom = opt_bool(&params.use_dom, false)?;
    let use_annotation = opt_bool(&params.use_annotation, true)?;
    let use_ui_tree = opt_bool(&params.use_ui_tree, true)?;
    let narrowing = Narrowing::from_params(params)?;
    let mut remaining_elements = params.max_elements.unwrap_or(usize::MAX);
    let mut omitted_elements = 0;
    let render_tree_text = needs_text && narrowing.is_none();
    let annotate = use_vision && use_annotation;
    if use_dom && !use_ui_tree {
        return Err("use_dom=true requires use_ui_tree=true".to_string());
    }
    let display_indices: Option<Vec<usize>> = match &params.display {
        None => None,
        Some(list) => {
            let raw = list.clone().into_list()?;
            if let Some(index) = raw.iter().find(|index| **index < 0) {
                return Err(format!("Invalid display index {index}"));
            }
            Some(raw.into_iter().map(|v| v as usize).collect())
        }
    };
    let selected_rect = display_indices
        .as_ref()
        .map(|indices| display::get_display_union_rect(indices))
        .transpose()?;

    let profile = screenshot::profiling_enabled();
    let total_start = Instant::now();

    // --- Window enumeration ---
    // One `EnumWindows` pass feeds both the UIA walk and the response table:
    // the table list is a filtered view of the scan list (see
    // `window::windows_for_table`), so enumerating twice only duplicated work.
    let window_start = Instant::now();
    let foreground = window::foreground_window();
    // Waiting for a just-activated window to appear only matters for the UIA
    // walk; a screenshot-only capture takes the list as it stands.
    let mut walk_windows = window::list_snapshot_windows();
    if use_ui_tree {
        let target_present = scan_options
            .handle
            .is_some_and(|handle| walk_windows.iter().any(|window| window.handle == handle));
        if !target_present {
            walk_windows = enumerate_scan_windows(foreground.as_ref(), walk_windows);
        }
    }
    let table_windows = window::windows_for_table(&walk_windows);
    let vision_window = if use_vision && display_indices.is_none() {
        params
            .window
            .as_deref()
            .map(|query| find_window(query, &walk_windows))
            .transpose()?
    } else {
        None
    };
    let window_ms = window_start.elapsed().as_secs_f64() * 1000.0;

    // --- UIA tree walk ---
    let uia_start = Instant::now();
    let mut interactive_nodes: Vec<state::ElementNode> = Vec::new();
    // Parallel to `interactive_nodes`: covered controls keep their label but
    // get no box, which would otherwise be drawn over the window in front.
    let mut annotation_skips: Vec<bool> = Vec::new();
    let mut scrollable_nodes: Vec<state::ElementNode> = Vec::new();
    let mut informative_nodes: Vec<state::ElementNode> = Vec::new();
    let mut value_text: Vec<(isize, String)> = Vec::new();
    let mut scanned_windows: Vec<isize> = Vec::new();
    let mut dom_found = false;
    let mut dom_scroll_percent = 0.0;
    let mut window_trees: Vec<WindowTree> = Vec::new();
    // What the narrowed report needs beyond the node lists.
    let mut narrowed_windows: Vec<(isize, String)> = Vec::new();
    let mut narrowed_covered = std::collections::HashSet::<u64>::new();
    let mut uia_truncated = false;
    let mut ia2_truncated = false;
    // Set when a window's own scan carried the capture past `timeout_ms`.
    let mut overran_budget = false;
    let mut window_element_base = 0usize;
    // Windows that answered the scan with nothing because this process is not
    // allowed to see into them.
    let mut blocked_windows: Vec<String> = Vec::new();
    // A browser that stopped drawing its page because nothing of it is visible.
    let mut hidden_page: Option<String> = None;
    let mut unresponsive_windows: Vec<String> = Vec::new();
    // Windows that take no input now, each with its process.
    let mut disabled_windows: Vec<(String, u32)> = Vec::new();
    let mut unreadable_windows: Vec<String> = Vec::new();
    let mut win32_windows: Vec<String> = Vec::new();
    // Areas UI Automation shows nothing inside, largest first.
    let mut unread_areas: Vec<(i64, String)> = Vec::new();
    // Windows read through messages that show controls this cannot read.
    let mut win32_partial = false;

    if use_ui_tree && !walk_windows.is_empty() {
        // A whole-desktop sweep locates windows. Skip text-only nodes here;
        // a targeted capture can read them once a window is selected.
        let collect_text = scan_options.scope != SnapshotScope::All;
        let ordered = select_scan_targets(&scan_options, foreground.as_ref(), &walk_windows)?;
        scanned_windows = ordered
            .iter()
            .map(|win| window::root_window(win.handle))
            .collect();
        if let Some(roots) = watch_roots {
            roots.extend(ordered.iter().map(|window| window.handle));
            roots.sort_unstable();
        }
        // Informative nodes help decide whether a sibling window is covered.
        // A single window has no siblings to check, and element waits only
        // consume the actionable and scrollable lists.
        let keep_informative = mode != uia::ReadMode::ElementPoll || ordered.len() > 1;

        let deadline = Instant::now() + scan_options.timeout;
        let max_retries = if scan_options.scope == SnapshotScope::All {
            0
        } else {
            3
        };
        // Keep waits on their existing providers. A native fallback can read
        // different text from UIA and change when a wait is satisfied.
        let walks = walk_scan_targets(
            &ordered,
            use_dom,
            collect_text,
            deadline,
            grace,
            max_retries,
            (mode, needs_text),
        )?;
        // Each named element with the windows it is listed in. A popup (an
        // open menu) is often listed both as a window of its own and in the
        // window it belongs to, at the same place.
        let mut listed_in: std::collections::HashMap<(&str, Bounds), Vec<isize>> =
            std::collections::HashMap::new();
        for (win, (walk, _)) in ordered.iter().zip(&walks) {
            if let WalkWindowResult::Success((_, elements))
            | WalkWindowResult::Partial((_, elements)) = walk
            {
                for element in elements.iter().filter(|el| !el.name.trim().is_empty()) {
                    let rect = element.rect;
                    let windows = listed_in
                        .entry((
                            element.name.as_str(),
                            (rect.left, rect.top, rect.right, rect.bottom),
                        ))
                        .or_default();
                    if !windows.contains(&win.handle) {
                        windows.push(win.handle);
                    }
                }
            }
        }
        let listed_in: std::collections::HashMap<(String, Bounds), Vec<isize>> = listed_in
            .into_iter()
            .filter(|(_, windows)| windows.len() > 1)
            .map(|((name, rect), windows)| ((name.to_string(), rect), windows))
            .collect();
        for (window_index, (win, (walk, finished_late))) in
            ordered.into_iter().zip(walks).enumerate()
        {
            let hwnd = HWND(win.handle as *mut _);
            let (root_raw, elements) = match walk {
                WalkWindowResult::Success(result) => result,
                WalkWindowResult::Partial(result) => {
                    uia_truncated = true;
                    result
                }
                WalkWindowResult::Win32(read) => {
                    if !read.elements.is_empty() {
                        win32_windows.push(window_name(win));
                    }
                    win32_partial |= read.unlisted && window::is_enabled(win.handle);
                    (read.root, read.elements)
                }
                // A window can close while it is being read.
                WalkWindowResult::Failed(error) => {
                    if window::exists(win.handle) {
                        unreadable_windows.push(format!("{} ({error})", window_name(win)));
                    }
                    continue;
                }
                WalkWindowResult::Unresponsive => {
                    if window::exists(win.handle) {
                        unresponsive_windows.push(window_name(win));
                    }
                    continue;
                }
                // Windows are read in parallel, so later ones may have made it.
                WalkWindowResult::DeadlineExceeded => {
                    uia_truncated = true;
                    continue;
                }
            };
            // The deadline is checked before each window, not during one, so a
            // single slow provider can carry the scan well past `timeout_ms`
            // and still return a complete tree — measured at 4.9s against the
            // 2s default for `msinfo32`. Interrupting the walk would hand back
            // a half-built tree that looks whole, so the scan is left to
            // finish and the overrun is reported instead.
            if finished_late {
                overran_budget = true;
            }

            let window_label = if !win.title.is_empty() {
                win.title.clone()
            } else if !root_raw.name.is_empty() {
                root_raw.name.clone()
            } else {
                win.class_name.clone()
            };
            if window_label.trim().contains("Overlay") {
                continue;
            }
            if render_tree_text || narrowing.is_some() {
                unread_areas.extend(unread_areas_of(&window_label, win.handle, &elements));
            }
            // An elevated window looks much like an empty one through UI
            // Automation: the provider answers, and reports its title bar and
            // nothing else. Saying which it was is the difference between a
            // caller retrying forever and one that knows to restart the
            // server elevated.
            // "Nothing usable" means no control to act on and no text to read.
            // A window showing only a message still has something to report,
            // so text counts — but the window and title-bar elements do not:
            // they are the frame, and they are exactly what an elevated
            // window exposes when its contents are hidden.
            let nothing_usable = elements.iter().all(|el| {
                let is_frame = el.control_type == uia::WINDOW_CONTROL_TYPE
                    || el.control_type == uia::TITLE_BAR_CONTROL_TYPE;
                is_frame || (!el.is_interactive() && !el.is_scrollable && el.name.trim().is_empty())
            });
            if nothing_usable {
                if !crate::win::is_elevated() && crate::win::runs_at_higher_integrity(win.pid) {
                    blocked_windows.push(window_label);
                }
                continue;
            }

            // A window that has put up a modal dialog disables itself, and
            // every click on it is discarded. UI Automation does not pass that
            // on — the disabled window's controls keep reporting
            // `IsEnabled = true` — so the capture would keep offering buttons
            // that do nothing. Its text is still worth reading, so this only
            // moves the controls out of the actionable list.
            let window_accepts_input = window::is_enabled(win.handle);
            if !window_accepts_input {
                disabled_windows.push((window_label.clone(), win.pid));
            }

            let mut local_interactive: Vec<state::ElementNode> = Vec::new();
            let mut local_scrollable: Vec<state::ElementNode> = Vec::new();
            let mut local_informative: Vec<state::ElementNode> = Vec::new();
            let mut local_values: Vec<(isize, String)> = Vec::new();

            // A provider can report bounds that extend past its own window
            // (stale layout, or a control scrolled out of view). Clipping each
            // node to the owner window keeps every center inside the window
            // that will receive the click.
            let owner_bounds = window::get_window_rect(win.handle).map(|(x, y, width, height)| {
                windows::Win32::Foundation::RECT {
                    left: x,
                    top: y,
                    right: x + width,
                    bottom: y + height,
                }
            });

            let mut element_count = elements.len();
            let page_missing = elements.iter().any(|el| el.name == CHROMIUM_PAGE_HOST)
                && !elements
                    .iter()
                    .any(|el| el.control_type == uia::DOCUMENT_CONTROL_TYPE);
            let unique = action_identities.then(|| unique_identities(&elements));
            // Every Chromium-family renderer (Chrome, Edge, and the Electron
            // shells built on them) and Firefox expose the page as a Document
            // element. An earlier `automation_id == "RootWebArea"` probe never
            // matched: Chromium does not surface that name through UI
            // Automation, so the DOM branch found no root and dropped the
            // window's elements entirely.
            let owner_process =
                action_identities.then(|| window::ProcessIdentity::of_window(win.handle));
            let dom_root = if use_dom && win.is_browser() {
                elements
                    .iter()
                    .enumerate()
                    .filter(|(_, el)| el.control_type == uia::DOCUMENT_CONTROL_TYPE)
                    // Chromium exposes a legacy accessibility bridge — a
                    // `Chrome_WidgetWin_1` pane holding an empty Document that
                    // reports full-window bounds. Electron shells surface that
                    // bridge alongside the real page, and taking the first
                    // Document found the empty one, whose bounds then filtered
                    // every actual element away. Choose the Document that
                    // actually contains elements.
                    .max_by_key(|(index, el)| {
                        elements
                            .iter()
                            .skip(*index)
                            .filter(|child| inside_rect(child, &el.rect))
                            .count()
                    })
                    .map(|(index, _)| index)
            } else {
                None
            };
            // A Document that contributes nothing must not blank the window:
            // fall back to the plain element set rather than reporting an
            // empty tree.
            let dom_root = dom_root.filter(|index| {
                let bounds = elements[*index].rect;
                elements
                    .iter()
                    .skip(*index)
                    .any(|el| inside_rect(el, &bounds) && !el.is_offscreen)
            });
            let dom_bounds = dom_root.map(|index| elements[index].rect);
            if dom_root.is_some()
                && dom_bounds.as_ref().is_some_and(|bounds| {
                    selected_rect
                        .as_ref()
                        .is_none_or(|region| rects_intersect(bounds, region))
                })
            {
                dom_found = true;
                if let Some(index) = dom_root {
                    dom_scroll_percent = elements[index].scroll_position.vertical.unwrap_or(0.0);
                }
            }

            for (element_index, el) in elements.into_iter().enumerate() {
                if let (Some(root_index), Some(bounds)) = (dom_root, dom_bounds) {
                    if element_index < root_index || !inside_rect(&el, &bounds) {
                        continue;
                    }
                } else if use_dom && win.is_firefox() {
                    // IAccessible2 supplies the page below.
                    continue;
                }
                if el.control_type == uia::WINDOW_CONTROL_TYPE {
                    // Nested modal dialog: discard everything accumulated
                    // for this window so far (docs/SPEC.md §6 item 4).
                    if el.is_modal {
                        local_interactive.clear();
                        local_scrollable.clear();
                        local_informative.clear();
                        local_values.clear();
                    }
                    continue;
                }
                if !el.is_offscreen && !el.value.trim().is_empty() {
                    local_values.push((win.handle, el.value.clone()));
                }
                let interactive = el.is_interactive();
                if !keep_informative && !interactive && !el.is_scrollable {
                    continue;
                }
                let Some(node) = raw_to_node(
                    &el,
                    generation,
                    win.handle,
                    element_index,
                    window_element_base,
                )
                .map(|node| state::ElementNode {
                    unique: unique.as_ref().is_some_and(|unique| unique[element_index]),
                    owner_process,
                    ..node
                })
                .and_then(|node| clip_node_to_rect(node, selected_rect.as_ref()))
                .and_then(|node| clip_node_to_rect(node, owner_bounds.as_ref())) else {
                    continue;
                };
                let actionable = el.is_enabled && window_accepts_input && !el.is_offscreen;
                if interactive && actionable {
                    local_interactive.push(node);
                } else if el.is_scrollable && actionable {
                    local_scrollable.push(node);
                } else if keep_informative
                    && (collect_text || dom_root.is_some())
                    && !el.is_offscreen
                    && !el.name.trim().is_empty()
                {
                    let node = state::ElementNode {
                        informative: true,
                        disabled: interactive && !el.is_enabled && window_accepts_input,
                        ..node
                    };
                    // Text the window is showing: a calculator's result, a
                    // dialog's message, a status line. This used to be
                    // gated on `dom_root.is_some()`, so it only ever
                    // applied to browser pages — every ordinary desktop app
                    // reported its buttons and none of its readable state.
                    local_informative.push(node);
                }
            }

            if use_dom
                && win.is_firefox()
                && dom_root.is_none()
                && let Ok(ia2_result) =
                    ia2::walk_firefox_with_deadline(hwnd, deadline, action_identities)
            {
                ia2_truncated |= ia2_result.truncated;
                if ia2_result.dom_bounds.as_ref().is_some_and(|bounds| {
                    selected_rect
                        .as_ref()
                        .is_none_or(|region| rects_intersect(bounds, region))
                }) {
                    dom_found = true;
                    let ia2_base = window_element_base + element_count;
                    element_count += ia2_result.elements.len();
                    for (index, element) in ia2_result.elements.into_iter().enumerate() {
                        if element.offscreen
                            || element.rect.right <= element.rect.left
                            || element.rect.bottom <= element.rect.top
                        {
                            continue;
                        }
                        let node = state::ElementNode {
                            element_id: state::element_id(generation, ia2_base + index),
                            owner_handle: win.handle,
                            owner_process,
                            supported_actions: element
                                .has_default_action
                                .then_some(state::SupportedAction::Invoke)
                                .into_iter()
                                .collect(),
                            name: element.name,
                            control_type: element.control_type,
                            center: (
                                element.rect.left + (element.rect.right - element.rect.left) / 2,
                                element.rect.top + (element.rect.bottom - element.rect.top) / 2,
                            ),
                            bounding_box: (
                                element.rect.left,
                                element.rect.top,
                                element.rect.right,
                                element.rect.bottom,
                            ),
                            has_focus: element.focused,
                            ia2_target: element.target,
                            ..Default::default()
                        };
                        let Some(node) = clip_node_to_rect(node, selected_rect.as_ref())
                            .and_then(|node| clip_node_to_rect(node, owner_bounds.as_ref()))
                        else {
                            continue;
                        };
                        if element.interactive
                            && element.enabled
                            && window_accepts_input
                            && (!action_identities || node.ia2_target.is_some())
                        {
                            local_interactive.push(node);
                        } else {
                            local_informative.push(state::ElementNode {
                                informative: true,
                                disabled: element.interactive
                                    && !element.enabled
                                    && window_accepts_input,
                                ..node
                            });
                        }
                    }
                }
            }

            dedupe_stacked_nodes(&mut local_interactive);
            local_informative.retain(|node| has_readable_text(&node.name));
            dedupe_stacked_nodes(&mut local_informative);
            dedupe_stacked_nodes(&mut local_scrollable);

            let owner_root = window::root_window(win.handle);
            let covered =
                |node: &state::ElementNode| is_covered(node, win, owner_root, &walk_windows);
            // Covered here and listed by the window in front: listed once. What
            // covers it can be another application, so the window in front is
            // told by its place: a dialog's controls are also listed by the
            // window behind it that owns it, and they are the dialog's to keep.
            let twin_in_front = |node: &state::ElementNode| {
                listed_in
                    .get(&(node.name.clone(), node.bounding_box))
                    .is_some_and(|twins| listed_in_front(twins, win.handle, &walk_windows))
                    && covered(node)
            };
            local_interactive.retain(|node| !twin_in_front(node));
            local_informative.retain(|node| !twin_in_front(node));
            let nodes = || {
                local_interactive
                    .iter()
                    .chain(&local_scrollable)
                    .chain(&local_informative)
            };
            // Another window of the same application that sits entirely behind
            // the one asked about — a second Notepad window — only adds
            // controls the caller cannot reach. A whole-desktop sweep keeps
            // it: there the point is discovering what exists. So does a
            // dialog, which belongs to the window asked about.
            if page_missing && window_index == 0 && nodes().all(covered) {
                hidden_page = Some(window_label.clone());
            }
            if window_index > 0
                && scan_options.scope != SnapshotScope::All
                && !window::is_owned(win.handle)
                && nodes().all(covered)
            {
                window_element_base += element_count;
                continue;
            }

            if needs_text && let Some(narrowing) = &narrowing {
                narrowed_windows.push((win.handle, window_label.clone()));
                if !narrowing.summary {
                    narrowed_covered.extend(
                        nodes()
                            .filter(|node| narrowing.matches(node) && covered(node))
                            .map(|node| node.element_id),
                    );
                }
            }

            if annotate {
                annotation_skips.extend(local_interactive.iter().map(covered));
            }
            if render_tree_text && nodes().next().is_some() {
                let headed = crate::background::reason().is_none();
                let mut ordered: Vec<_> = local_interactive
                    .iter()
                    .map(|node| (node, Some("click")))
                    .chain(local_scrollable.iter().map(|node| (node, Some("scroll"))))
                    .chain(local_informative.iter().map(|node| (node, None)))
                    .collect();
                let reported = remaining_elements.min(ordered.len());
                remaining_elements -= reported;
                omitted_elements += ordered.len() - reported;
                if reported > 0 {
                    ordered.sort_unstable_by_key(|(node, _)| node.element_id);
                    let children = ordered
                        .into_iter()
                        .take(reported)
                        .map(|(node, action)| {
                            let covered = headed && covered(node);
                            if let Some(action) = action {
                                format_tree_line(node, action_verb(covered, action, headed))
                            } else {
                                let line = format_informative_line(node);
                                if covered {
                                    format!("{line}  [{COVERED_ACTION}]")
                                } else {
                                    line
                                }
                            }
                        })
                        .collect();
                    window_trees.push(WindowTree {
                        name: window_label,
                        children,
                    });
                }
            }

            interactive_nodes.extend(local_interactive);
            scrollable_nodes.extend(local_scrollable);
            informative_nodes.extend(local_informative);
            value_text.extend(local_values);
            window_element_base += element_count;
        }
    }
    let uia_ms = uia_start.elapsed().as_secs_f64() * 1000.0;

    blocked_windows.sort();
    blocked_windows.dedup();
    let complete = use_ui_tree
        && !uia_truncated
        && !ia2_truncated
        && blocked_windows.is_empty()
        && hidden_page.is_none()
        && unresponsive_windows.is_empty()
        && unreadable_windows.is_empty()
        && !win32_partial;
    // Controls a window read through its messages cannot list have no id,
    // and a window that stopped responding takes no action, so neither hides
    // a control that could be acted on.
    let actionable_complete = use_ui_tree
        && !uia_truncated
        && !ia2_truncated
        && blocked_windows.is_empty()
        && hidden_page.is_none()
        && unreadable_windows.is_empty();
    let timeout_ms = scan_options.timeout.as_millis();
    let mut scan_notes = String::new();
    if uia_truncated {
        scan_notes += &format!("\nUI Tree Scan: truncated at timeout_ms={timeout_ms}");
    }
    if ia2_truncated {
        scan_notes += "\nFirefox DOM Scan: truncated at the deadline, 5000 visits, or depth 128.";
    }
    if overran_budget && !uia_truncated {
        scan_notes += &format!(
            "\nUI Tree Scan: completed in longer than timeout_ms={timeout_ms} — one window's \
             provider was slower than the budget. The tree is complete; raise timeout_ms to \
             stop this being surprising."
        );
    }
    if let Some(name) = &hidden_page {
        scan_notes += &format!(
            "\nNo page content: {name} is completely covered, and Chromium browsers hide their \
             page then. Uncover part of it, or launch the browser with \
             --disable-features=CalculateNativeWinOcclusion."
        );
    }
    if !unresponsive_windows.is_empty() {
        scan_notes += &format!(
            "\nNot responding (skipped): {}",
            unresponsive_windows.join(", ")
        );
    }
    if !unreadable_windows.is_empty() {
        scan_notes += &format!("\nCould not be read: {}", unreadable_windows.join(", "));
    }
    if !win32_windows.is_empty() {
        scan_notes += &format!(
            "\n{READ_BY_MESSAGES}, because UI Automation cannot read them: {}. \
             Only their standard controls are listed; their ids can be pressed, checked, \
             selected and typed into as usual.{}",
            win32_windows.join(", "),
            if win32_partial {
                " They also show controls of other kinds, which are not listed."
            } else {
                ""
            }
        );
    }
    if !unread_areas.is_empty() {
        unread_areas.sort_by_key(|area| std::cmp::Reverse(area.0));
        scan_notes += "\nNo text or controls exposed inside (empty, or drawn by the application; \
                       Screenshot the window to read them):";
        for (_, line) in unread_areas.iter().take(MAX_UNREAD_AREAS) {
            scan_notes += "\n  ";
            scan_notes += line;
        }
    }
    for (label, pid) in &disabled_windows {
        scan_notes += &disabled_window_note(label, *pid);
    }
    if !blocked_windows.is_empty() {
        scan_notes += &format!(
            "\nElevated windows (not readable from this session): {}. Their contents are hidden \
             by Windows UI privilege isolation; restart the server elevated to inspect them.",
            blocked_windows.join(", ")
        );
    }

    // --- Screenshot + annotation (only when use_vision) ---
    let image_start = Instant::now();
    let mut png_bytes: Option<Vec<u8>> = None;
    let mut screenshot_size_line: Option<String> = None;
    let mut backend_line: Option<String> = None;
    let mut screenshot_window_title = None;
    let mut screenshot_warning = None;
    let mut blank_capture = false;
    let mut region_text: Option<(String, String)> = None;
    let mut image_capture_ms = 0.0;
    let mut image_resize_ms = 0.0;
    let mut image_encode_ms = 0.0;

    let capture_start = Instant::now();
    let window_image = if use_vision {
        vision_window.and_then(
            |target| match capture::capture_window_bounded(target.handle) {
                Ok(image) => Some((target, image)),
                Err(error) => {
                    screenshot_warning = Some(format!(
                        "Screenshot Warning: could not capture the named window ({error})."
                    ));
                    None
                }
            },
        )
    } else {
        None
    };
    if use_vision && screenshot_warning.is_none() {
        let (captured, capture_rect, printed_window) =
            if let Some((target, (image, rect, method))) = window_image {
                screenshot_window_title = Some(target.title.as_str());
                let printed = match method {
                    capture::WindowCapture::PrintWindow => {
                        backend_line = Some("printwindow".to_string());
                        Some(target.handle)
                    }
                    capture::WindowCapture::ScreenRegion(backend) => {
                        backend_line = Some(format!(
                            "{} (window region; windows in front of it appear in the image)",
                            backend.name()
                        ));
                        None
                    }
                };
                (image, rect, printed)
            } else {
                let rect = if let Some(indices) = &display_indices {
                    let rect = selected_rect.expect("selected display rectangle validated above");
                    let csv = indices
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let region_str = format!(
                        "({},{},{},{})",
                        rect.left, rect.top, rect.right, rect.bottom
                    );
                    region_text = Some((csv, region_str));
                    rect
                } else {
                    capture::virtual_screen_rect()
                };
                let backend = capture::resolve_backend();
                let (image, backend) = capture::capture_rect_with_backend(rect, backend)?;
                backend_line = Some(backend.name().to_string());
                (image, rect, None)
            };
        image_capture_ms = capture_start.elapsed().as_secs_f64() * 1000.0;
        blank_capture = capture::is_blank(&captured);

        let orig_width = captured.width();
        let orig_height = captured.height();
        let user_scale = screenshot::resolve_scale();
        let scale = screenshot::combined_scale(orig_width, orig_height, user_scale);

        let resize_start = Instant::now();
        let mut image = if scale != 1.0 {
            let (w, h) = screenshot::scaled_size(orig_width, orig_height, scale);
            screenshot::resize_lanczos3(&captured, w.max(1), h.max(1))?
        } else {
            captured
        };
        image_resize_ms = resize_start.elapsed().as_secs_f64() * 1000.0;

        if annotate {
            if let Some(target) = printed_window {
                for (node, skip) in interactive_nodes.iter().zip(&mut annotation_skips) {
                    *skip = node.owner_handle != target
                        && window::root_window(node.owner_handle) != target;
                }
            }
            if let Some(max) = params.max_elements
                && !narrowing
                    .as_ref()
                    .is_some_and(|narrowing| narrowing.summary)
            {
                let mut reported: Vec<_> = interactive_nodes
                    .iter()
                    .chain(&scrollable_nodes)
                    .chain(&informative_nodes)
                    .filter(|node| {
                        narrowing
                            .as_ref()
                            .is_none_or(|narrowing| narrowing.matches(node))
                    })
                    .map(|node| node.element_id)
                    .collect();
                reported.sort_unstable();
                reported.truncate(max);
                for (node, skip) in interactive_nodes.iter().zip(&mut annotation_skips) {
                    *skip |= reported.binary_search(&node.element_id).is_err();
                }
            }
            draw_annotations(
                &mut image,
                &interactive_nodes,
                &annotation_skips,
                capture_rect.left,
                capture_rect.top,
                scale,
            );
        }

        if let (Some(w), Some(h)) = (params.width_reference_line, params.height_reference_line) {
            screenshot::draw_grid_lines(&mut image, w, h);
        }

        let encode_start = Instant::now();
        png_bytes = Some(image_format.encode(&image)?);
        image_encode_ms = encode_start.elapsed().as_secs_f64() * 1000.0;

        screenshot_size_line = Some(if scale < 1.0 {
            let coord_scale = (1.0 / scale * 1_000_000.0).round() / 1_000_000.0;
            format!(
                "Screenshot Original Size: ({orig_width},{orig_height})\n{}\n{}",
                screenshot::coordinate_scale_text(coord_scale),
                screenshot::coordinate_transform_text(
                    coord_scale,
                    capture_rect.left,
                    capture_rect.top
                )
            )
        } else {
            let size = format!("Screenshot Size: ({},{})", image.width(), image.height());
            if screenshot_window_title.is_some() || capture_rect.left != 0 || capture_rect.top != 0
            {
                format!(
                    "{size}\n{}",
                    screenshot::coordinate_transform_text(1.0, capture_rect.left, capture_rect.top)
                )
            } else {
                size
            }
        });
    }
    let image_ms = image_start.elapsed().as_secs_f64() * 1000.0;

    // --- Response text assembly ---
    // `WaitFor` polls this several times a second and reads only the node
    // lists and window titles, never the rendered text. Building the tables,
    // the UI tree and the virtual-desktop listing for it re-did that work on
    // every poll for output nobody read.
    if !needs_text {
        return Ok(SnapshotResult {
            generation,
            text: String::new(),
            png_bytes,
            interactive_nodes,
            scrollable_nodes,
            informative_nodes,
            scanned_windows,
            whole_desktop: scan_options.scope == SnapshotScope::All,
            value_text,
            use_dom,
            dom_found,
            dom_scroll_percent,
            focused_window_title: foreground.as_ref().map(|w| w.title.clone()),
            complete,
            actionable_complete,
            window_titles: table_windows
                .iter()
                .map(|w| w.title.clone())
                .chain(foreground.as_ref().map(|w| w.title.clone()))
                .collect(),
        });
    }

    if let Some(narrowing) = narrowing {
        let elements: Vec<_> = interactive_nodes
            .iter()
            .chain(&scrollable_nodes)
            .chain(&informative_nodes)
            .map(|node| (node, narrowed_covered.contains(&node.element_id)))
            .collect();
        let mut text =
            narrowing.render(&narrowed_windows, &elements, complete, params.max_elements)
                + &scan_notes;
        if let Some(line) = &screenshot_size_line {
            text += &format!("\n{line}");
        }
        if let Some(title) = screenshot_window_title {
            text += &format!("\nScreenshot Window: {title}");
        }
        if let Some(line) = &backend_line {
            text += &format!("\nScreenshot Backend: {line}");
        }
        if let Some(warning) = &screenshot_warning {
            text += &format!("\n{warning}");
        }
        if blank_capture {
            text += "\n";
            text += screenshot::BLANK_CAPTURE_WARNING;
        }
        return Ok(SnapshotResult {
            generation,
            text,
            png_bytes,
            interactive_nodes,
            scrollable_nodes,
            informative_nodes,
            scanned_windows,
            whole_desktop: scan_options.scope == SnapshotScope::All,
            value_text,
            use_dom,
            dom_found,
            dom_scroll_percent,
            focused_window_title: foreground.as_ref().map(|w| w.title.clone()),
            window_titles: table_windows.iter().map(|w| w.title.clone()).collect(),
            complete,
            actionable_complete,
        });
    }

    let (cx, cy) = screenshot::cursor_position();
    let mut text = format!("Cursor Position: ({cx}, {cy})\n");

    if let Some(line) = &screenshot_size_line {
        text += line;
        text += "\n";
    }

    let displays = display::get_displays();
    if !displays.is_empty() {
        text += &format!(
            "Visible Displays: {}\n",
            screenshot::display_list_text(&displays)
        );
    }

    if let Some((csv, region)) = &region_text {
        text += &format!("Selected Displays: {csv}\n");
        text += &format!("Screenshot Region: {region}\n");
        text += "Coordinate Space: Virtual desktop coordinates\n";
    }
    if let Some(title) = screenshot_window_title {
        text += &format!("Screenshot Window: {title}\n");
    }
    if let Some(line) = backend_line {
        text += &format!("Screenshot Backend: {line}\n");
    }
    if let Some(warning) = screenshot_warning {
        text += &format!("{warning}\n");
    }
    if blank_capture {
        text += screenshot::BLANK_CAPTURE_WARNING;
    }

    let desktops = vdm::desktops();
    let active_desktops: Vec<_> = desktops
        .iter()
        .filter(|desktop| desktop.active)
        .cloned()
        .collect();
    text += "\nActive Desktop:\n";
    text += &desktop_table(&active_desktops);
    text += "\n\nAll Desktops:\n";
    text += &desktop_table(&desktops);

    let focused_window_title = foreground.as_ref().map(|w| w.title.clone());
    text += "\n\nFocused Window:\n";
    text += &focused_window_text(&foreground);
    text += "\n\nOpened Windows:\n";

    let mut window_titles = Vec::new();
    let opened_rows: Vec<Vec<String>> = table_windows
        .iter()
        .filter(|w| foreground.as_ref().map(|f| f.handle) != Some(w.handle))
        .filter(|w| {
            selected_rect.as_ref().is_none_or(|region| {
                window::get_window_rect(w.handle).is_some_and(|(x, y, width, height)| {
                    rects_intersect(
                        &windows::Win32::Foundation::RECT {
                            left: x,
                            top: y,
                            right: x + width,
                            bottom: y + height,
                        },
                        region,
                    )
                })
            })
        })
        .enumerate()
        .map(|(i, w)| {
            window_titles.push(w.title.clone());
            window_table_row(w, i)
        })
        .collect();
    if opened_rows.is_empty() {
        text += "No windows found";
    } else {
        text += &format_table(WINDOW_TABLE_HEADERS, &opened_rows);
    }
    if let Some(title) = &focused_window_title {
        window_titles.push(title.clone());
    }

    if use_ui_tree {
        text += "\n\nUI Tree:\n";
        text += &render_tree(&window_trees);
        append_element_limit_note(&mut text, omitted_elements, params.max_elements);
        text += &scan_notes;
    } else {
        text += "\n\nUI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.\n";
    }

    if profile {
        eprintln!(
            "Snapshot tool profile: window_enum_ms={window_ms:.1} uia_scan_ms={uia_ms:.1} image_ms={image_ms:.1} capture_ms={image_capture_ms:.1} resize_ms={image_resize_ms:.1} encode_ms={image_encode_ms:.1} total_ms={:.1}",
            total_start.elapsed().as_secs_f64() * 1000.0
        );
    }

    Ok(SnapshotResult {
        generation,
        text,
        png_bytes,
        interactive_nodes,
        scrollable_nodes,
        informative_nodes,
        scanned_windows,
        whole_desktop: scan_options.scope == SnapshotScope::All,
        value_text,
        use_dom,
        dom_found,
        dom_scroll_percent,
        focused_window_title,
        window_titles,
        complete,
        actionable_complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_section_leaves_out_the_desktop_tables() {
        let text = "Cursor Position: (1, 2)\n\nOpened Windows:\nName\n----\nOther\n\nUI Tree:\ndesktop\n└── window \"A\"";
        assert_eq!(tree_section(text), "UI Tree:\ndesktop\n└── window \"A\"");
        assert_eq!(tree_section("no tree"), "no tree");
    }

    #[test]
    fn the_largest_free_rectangle_is_found_around_taken_cells() {
        // 6 x 4, with the left column and the top row taken.
        let (columns, rows) = (6, 4);
        let taken: Vec<bool> = (0..columns * rows)
            .map(|index| index % columns == 0 || index / columns == 0)
            .collect();
        assert_eq!(
            largest_free_rectangle(&taken, columns, rows),
            Some((1, 1, 5, 3))
        );
        assert_eq!(largest_free_rectangle(&[true; 4], 2, 2), None);
    }

    fn snapshot_window(handle: isize, title: &str) -> window::SnapshotWindow {
        window::SnapshotWindow::new(
            handle,
            title.to_string(),
            "TestWindow".to_string(),
            handle as u32,
        )
    }

    #[test]
    fn pid_limits_title_matching_and_never_falls_back() {
        let mut windows = vec![
            snapshot_window(1, "Editor"),
            snapshot_window(2, "Editor - Test"),
            snapshot_window(3, "Dialog"),
        ];
        windows[2].pid = 2;
        assert_eq!(find_window("pid:2 editor", &windows).unwrap().handle, 2);
        assert_eq!(find_window("pid:1", &windows).unwrap().handle, 1);
        for query in [
            "pid:0 Editor",
            "pid:bad Editor",
            "pid:2",
            "pid:9 Editor",
            "pid:1 Dialog",
        ] {
            assert!(find_window(query, &windows).is_err(), "{query}");
        }
    }

    fn named_node(name: &str, control_type: &str, center: (i32, i32)) -> state::ElementNode {
        state::ElementNode {
            element_id: 0,
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: Vec::new(),
            name: name.to_string(),
            control_type: control_type.to_string(),
            center,
            bounding_box: (center.0, center.1, center.0 + 1, center.1 + 1),
            has_focus: false,
            ..Default::default()
        }
    }

    #[test]
    fn a_menu_popup_is_found_by_the_name_snapshot_shows() {
        let windows = vec![
            window::SnapshotWindow::new(1, "Editor".to_string(), "Main".to_string(), 7),
            window::SnapshotWindow::new(2, String::new(), "#32768".to_string(), 7),
        ];
        let name_of = |handle| (handle == 2).then(|| "Tools(T)".to_string());
        assert_eq!(
            find_menu_popup("tools(t)", &windows, name_of).map(|window| window.handle),
            Some(2)
        );
        assert!(find_menu_popup("Editor", &windows, name_of).is_none());
    }

    #[test]
    fn full_value_requires_a_narrow_query() {
        let params = SnapshotParams {
            full_value: Some(true),
            ..Default::default()
        };
        assert!(Narrowing::from_params(&params).is_err());
        let field = named_node("Secret", "edit", (0, 0));
        assert!(setting_with_value(&field, false).is_empty());
    }

    #[test]
    fn value_search_is_opt_in_and_limited_to_list_items() {
        let mut row = named_node("KV-B8RC", "listitem", (1, 2));
        row.value = "8点リレー出力ユニット".into();
        let mut filter = Narrowing {
            find: Some("リレー出力".into()),
            ..Default::default()
        };
        assert!(!filter.matches(&row));
        filter.find_value = true;
        assert!(filter.matches(&row));
        row.control_type = "edit".into();
        assert!(!filter.matches(&row));
    }

    #[test]
    fn only_a_window_in_front_takes_over_a_listed_element() {
        let windows: Vec<_> = [3, 2, 1]
            .map(|handle| window::SnapshotWindow::new(handle, String::new(), String::new(), 1))
            .into();
        // A dialog (2) and its owner behind it (1) list the same button.
        assert!(listed_in_front(&[1, 2], 1, &windows));
        assert!(!listed_in_front(&[1, 2], 2, &windows));
    }

    #[test]
    fn narrowing_keeps_only_matching_elements() {
        let mut equals = named_node("Equals", "button", (1, 2));
        equals.element_id = 7;
        equals.automation_id = "equalButton".to_string();
        let result = named_node("Display is 0", "text", (3, 4));
        let narrowing = Narrowing::from_params(&SnapshotParams {
            find: Some("EQUALbutton".to_string()),
            role: Some("Button".to_string()),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            narrowing.render(
                &[(0, "Calc".to_string())],
                &[(&equals, true), (&result, false)],
                true,
                None
            ),
            "Matches: 1
window \"Calc\"
  id=7 button \"Equals\" #equalButton (1,2) [covered]"
        );
    }

    #[test]
    fn unread_windows_cannot_prove_zero_matches() {
        let filter = Narrowing {
            find: Some("unit".into()),
            role: None,
            summary: false,
            ..Default::default()
        };
        assert_eq!(filter.render(&[], &[], true, None), "Matches: 0");
        assert!(
            filter
                .render(&[], &[], false, None)
                .starts_with("Matches: unknown")
        );
        let unit = named_node("Unit", "button", (1, 1));
        assert!(
            filter
                .render(&[], &[(&unit, false)], false, None)
                .starts_with("Matches: at least 1")
        );
    }

    #[test]
    fn a_summary_counts_control_types() {
        let one = named_node("1", "button", (1, 1));
        let two = named_node("2", "button", (2, 2));
        let narrowing = Narrowing::from_params(&SnapshotParams {
            summary: Some(BoolOrString::Bool(true)),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            narrowing.render(
                &[(0, "Calc".to_string())],
                &[(&one, false), (&two, false)],
                true,
                None
            ),
            "Matches: 2
window \"Calc\"
  button: 2"
        );
    }

    #[test]
    fn max_elements_truncates_matches_and_reports_the_omitted_count() {
        let one = named_node("1", "button", (1, 1));
        let two = named_node("2", "button", (2, 2));
        let narrowing = Narrowing::from_params(&SnapshotParams {
            find: Some("".into()),
            role: Some("button".into()),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        let text = narrowing.render(
            &[(0, "Calc".to_string())],
            &[(&one, false), (&two, false)],
            true,
            Some(1),
        );
        assert!(
            text.contains("omitted 1 element(s) at max_elements=1"),
            "{text}"
        );
        assert!(text.contains("\"1\"") && !text.contains("\"2\""), "{text}");
    }

    #[test]
    fn a_control_wrapped_in_a_same_named_container_is_listed_once() {
        // Measured on a real page: the list item and the link inside it carry
        // the same name four pixels apart, and both passed the interactive
        // filter.
        let mut nodes = vec![
            named_node("Code", "listitem", (127, 152)),
            named_node("Code", "hyperlink", (127, 148)),
            named_node("Issues", "listitem", (210, 152)),
            named_node("Issues", "hyperlink", (210, 148)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].control_type, "listitem");
        assert_eq!(nodes[1].name, "Issues");
    }

    #[test]
    fn a_wrapper_without_an_action_gives_way_to_the_control_it_holds() {
        // Calculator: a list item "三角関数" holds the toggle button that opens
        // the flyout, and only the button does anything.
        let mut button = named_node("三角関数", "button", (157, 284));
        button.supported_actions = vec![state::SupportedAction::Toggle];
        button.bounding_box = (110, 266, 204, 302);
        let mut item = named_node("三角関数", "listitem", (154, 281));
        item.bounding_box = (106, 262, 206, 302);
        let mut nodes = vec![item, button, named_node("関数", "listitem", (300, 281))];
        dedupe_stacked_nodes(&mut nodes);
        let kept: Vec<_> = nodes
            .iter()
            .map(|node| (node.name.as_str(), node.control_type.as_str()))
            .collect();
        assert_eq!(kept, [("三角関数", "button"), ("関数", "listitem")]);
    }

    #[test]
    fn a_control_beside_a_wrapper_neither_replaces_it_nor_reaches_further() {
        // The button is not inside the list item, so the item stays; and the
        // combo box 20 px from the item is compared with the item, as before.
        let mut item = named_node("Font", "listitem", (0, 0));
        item.bounding_box = (-5, -5, 5, 5);
        let mut button = named_node("Font", "button", (10, 0));
        button.supported_actions = vec![state::SupportedAction::Invoke];
        button.bounding_box = (5, -5, 15, 5);
        let combo = named_node("Font", "combobox", (20, 0));
        let mut nodes = vec![item, button, combo];
        dedupe_stacked_nodes(&mut nodes);
        let kept: Vec<_> = nodes
            .iter()
            .map(|node| node.control_type.as_str())
            .collect();
        assert_eq!(kept, ["listitem", "combobox"]);

        // Inside it, the button stands for the item, from the item's place.
        let mut item = named_node("Font", "listitem", (0, 0));
        item.bounding_box = (-12, -12, 12, 12);
        let mut button = named_node("Font", "button", (10, 0));
        button.supported_actions = vec![state::SupportedAction::Invoke];
        button.bounding_box = (5, -5, 12, 5);
        let combo = named_node("Font", "combobox", (20, 0));
        let mut nodes = vec![item, button, combo];
        dedupe_stacked_nodes(&mut nodes);
        let kept: Vec<_> = nodes
            .iter()
            .map(|node| node.control_type.as_str())
            .collect();
        assert_eq!(kept, ["button", "combobox"]);
    }

    #[test]
    fn the_same_name_far_away_is_a_different_control() {
        // "Code" also appears as a button elsewhere on the page; distance is
        // what separates a repeated label from a stacked duplicate.
        let mut nodes = vec![
            named_node("Code", "listitem", (127, 152)),
            named_node("Code", "button", (1230, 398)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn one_control_reported_twice_at_the_same_point_is_listed_once() {
        // Measured in Files: the address bar and the filename field each come
        // back as two `edit` nodes with identical names and identical centres.
        // Listing both gives the caller two ids for one control.
        let mut nodes = vec![
            named_node("移動先のパスを入力…", "edit", (1018, 67)),
            named_node("移動先のパスを入力…", "edit", (1018, 67)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 1);
    }

    #[test]
    fn adjacent_same_typed_controls_sharing_a_name_are_all_kept() {
        // A toolbar packs same-named icon buttons closer together than the
        // stacking tolerance. They are separate targets, not one control the
        // provider reported twice — only a wrapper/child pair is that, and a
        // wrapper is always a different control type than what it wraps.
        let mut nodes = vec![
            named_node("More", "button", (100, 40)),
            named_node("More", "button", (118, 40)),
            named_node("More", "button", (136, 40)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(
            nodes.len(),
            3,
            "same-typed neighbours are distinct controls"
        );
    }

    #[test]
    fn unnamed_nodes_are_never_merged_together() {
        let mut nodes = vec![
            named_node("", "group", (100, 100)),
            named_node("", "group", (101, 101)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2, "empty names carry no identity to match on");
    }

    #[test]
    fn a_prefix_of_a_long_title_selects_that_window() {
        // Real case: a 30-character verbatim prefix of a 64-character browser
        // title scored ~47 under whole-string matching and was reported as
        // "Window not found" even though the window was open.
        let windows = vec![
            snapshot_window(
                1,
                "ntaksh42/desktop-operation および他 6 ページ - 個人 - Microsoft Edge",
            ),
            snapshot_window(2, "Microsoft PC Manager"),
        ];
        let options =
            ScanOptions::resolve(None, Some("ntaksh42/desktop-operation".to_string()), None)
                .unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(1));
    }

    #[test]
    fn equal_partial_matches_prefer_the_title_the_query_covers_most() {
        // Both titles contain the query, so both score 100 on partial match.
        // The shorter title is the better answer, not an ambiguity error.
        let windows = vec![
            snapshot_window(
                1,
                "Inbox - Gmail - Mozilla Firefox - Personal - Work Profile",
            ),
            snapshot_window(2, "Gmail"),
        ];
        let options = ScanOptions::resolve(None, Some("Gmail".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(2));
    }

    #[test]
    fn a_title_that_is_only_a_fragment_of_the_query_does_not_win() {
        // Partial matching slides the shorter string across the longer one, so
        // an unguarded partial score rates "Claude" a perfect match for the
        // query "Claude Settings" and the shorter title would take it.
        let windows = vec![
            snapshot_window(1, "Claude"),
            snapshot_window(2, "Claude Settings"),
        ];
        let options =
            ScanOptions::resolve(None, Some("Claude Settings".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(2));
    }

    #[test]
    fn identical_titles_are_still_reported_as_ambiguous() {
        // Two separate processes answering to one name is a real choice, and
        // picking one silently would act on the wrong window. (`snapshot_window`
        // gives each handle its own pid, so these are distinct applications.)
        let windows = vec![
            snapshot_window(1, "Settings"),
            snapshot_window(2, "Settings"),
        ];
        let options = ScanOptions::resolve(None, Some("Settings".to_string()), None).unwrap();
        let error = select_scan_targets(&options, None, &windows).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
    }

    #[test]
    fn a_third_same_titled_application_is_ambiguous_after_a_frame_core_pair() {
        let mut frame = snapshot_window(1, "Settings");
        frame.class_name = "ApplicationFrameWindow".to_string();
        let mut core = snapshot_window(2, "Settings");
        core.class_name = "Windows.UI.Core.CoreWindow".to_string();
        let windows = vec![frame, core, snapshot_window(3, "Settings")];

        assert!(
            find_window("Settings", &windows)
                .unwrap_err()
                .contains("ambiguous")
        );
    }

    #[test]
    fn scan_options_default_to_foreground_and_two_seconds() {
        let options = ScanOptions::resolve(None, None, None).unwrap();
        assert_eq!(options.scope, SnapshotScope::Foreground);
        assert_eq!(options.timeout, Duration::from_millis(2_000));
    }

    #[tokio::test]
    async fn scan_targets_are_registered_on_the_watchdog_thread() {
        let result = crate::deadline::run(Duration::from_secs(5), || {
            let first = snapshot_window(1, "First");
            let second = snapshot_window(2, "Second");
            let _ = walk_scan_targets(
                &[&first, &second],
                false,
                false,
                Instant::now(),
                Duration::ZERO,
                0,
                (uia::ReadMode::Snapshot, true),
            );
            let call = crate::deadline::current().unwrap();
            assert!(call.involves(first.pid));
            assert!(call.involves(second.pid));
        })
        .await;
        assert!(matches!(result, crate::deadline::Outcome::Done(())));
    }

    #[test]
    fn scan_options_reject_all_scope_with_window_query() {
        let error =
            ScanOptions::resolve(Some(SnapshotScope::All), Some("Claude".to_string()), None)
                .unwrap_err();
        assert_eq!(error, "window cannot be combined with scope=all");
    }

    #[test]
    fn scan_options_reject_timeout_outside_range() {
        assert!(ScanOptions::resolve(None, None, Some(99)).is_err());
        assert!(ScanOptions::resolve(None, None, Some(30_001)).is_err());
    }

    #[test]
    fn a_whole_desktop_sweep_gets_a_larger_default_budget() {
        // One window finishes well inside 2s; every window does not. Measured
        // at ~1.8s of work, which the foreground default clipped almost every
        // time.
        let foreground = ScanOptions::resolve(None, None, None).unwrap();
        let sweep = ScanOptions::resolve(Some(SnapshotScope::All), None, None).unwrap();
        assert_eq!(foreground.timeout.as_millis(), 2_000);
        assert!(
            sweep.timeout > foreground.timeout,
            "scope=all needs more than the foreground budget, got {:?}",
            sweep.timeout
        );
    }

    #[test]
    fn an_explicit_timeout_still_wins_for_either_scope() {
        for scope in [None, Some(SnapshotScope::All)] {
            let options = ScanOptions::resolve(scope, None, Some(500)).unwrap();
            assert_eq!(options.timeout.as_millis(), 500);
        }
    }

    #[test]
    fn retry_delay_never_exceeds_the_global_deadline() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(100);
        assert_eq!(
            bounded_retry_delay(now, deadline, Duration::from_millis(500)),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            bounded_retry_delay(deadline, deadline, Duration::from_millis(1)),
            None
        );
    }

    #[test]
    fn foreground_scope_selects_only_the_focused_window() {
        let windows = vec![snapshot_window(1, "Claude"), snapshot_window(2, "Edge")];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "Claude".to_string(),
            pid: 1,
        };
        let selected = select_scan_targets(
            &ScanOptions::resolve(None, None, None).unwrap(),
            Some(&foreground),
            &windows,
        )
        .unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn all_scope_keeps_foreground_first() {
        let windows = vec![snapshot_window(2, "Edge"), snapshot_window(1, "Claude")];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "Claude".to_string(),
            pid: 1,
        };
        let options = ScanOptions::resolve(Some(SnapshotScope::All), None, None).unwrap();
        let selected = select_scan_targets(&options, Some(&foreground), &windows).unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn a_packaged_apps_frame_and_core_windows_are_one_application() {
        // Measured on Calculator: the `ApplicationFrameWindow` belongs to
        // `ApplicationFrameHost.exe` and the `CoreWindow` to the app itself,
        // so the pair shares a title across two pids. Rejecting that as
        // ambiguous made every packaged app unreachable by name.
        let windows = vec![
            window::SnapshotWindow::new(
                1,
                "電卓".to_string(),
                "ApplicationFrameWindow".into(),
                24160,
            ),
            window::SnapshotWindow::new(
                2,
                "電卓".to_string(),
                "Windows.UI.Core.CoreWindow".into(),
                15504,
            ),
        ];
        let options = ScanOptions::resolve(None, Some("電卓".to_string()), None).unwrap();
        let selected =
            select_scan_targets(&options, None, &windows).expect("should not be ambiguous");
        assert_eq!(
            selected.len(),
            2,
            "both halves are scanned; the controls are in the core window"
        );
    }

    #[test]
    fn foreground_packaged_app_includes_only_its_own_core_window() {
        let windows = vec![
            window::SnapshotWindow::new(
                1,
                "電卓".to_string(),
                "ApplicationFrameWindow".to_string(),
                100,
            ),
            window::SnapshotWindow::new(
                2,
                "電卓".to_string(),
                "Windows.UI.Core.CoreWindow".to_string(),
                200,
            ),
            window::SnapshotWindow::new(
                3,
                "別のアプリ".to_string(),
                "Windows.UI.Core.CoreWindow".to_string(),
                300,
            ),
            window::SnapshotWindow::new(
                4,
                "別のアプリ".to_string(),
                "ApplicationFrameWindow".to_string(),
                100,
            ),
        ];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "電卓".to_string(),
            pid: 100,
        };
        let selected = select_scan_targets(
            &ScanOptions::resolve(None, None, None).unwrap(),
            Some(&foreground),
            &windows,
        )
        .unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|window| window.handle)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn window_query_selects_the_best_title_match() {
        let windows = vec![
            snapshot_window(1, "Claude"),
            snapshot_window(2, "Claude Settings"),
            snapshot_window(3, "Edge"),
        ];
        let options =
            ScanOptions::resolve(None, Some("Claude Settings".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn a_window_not_found_names_the_closest_open_ones() {
        let windows = vec![
            snapshot_window(1, "*edited - Notepad"),
            snapshot_window(2, ""),
            snapshot_window(3, "Calculator"),
        ];
        let error = find_window("Save As", &windows).unwrap_err();
        assert!(error.starts_with("Window not found: save as."), "{error}");
        assert!(
            error.ends_with(r#"Closest open windows: "*edited - Notepad", "Calculator""#),
            "{error}"
        );
        assert_eq!(find_window("x", &[]).unwrap_err(), "Window not found: x");
    }

    #[test]
    fn explicit_window_leaves_out_other_documents_of_the_same_process() {
        let notepad = |handle, title: &str| {
            window::SnapshotWindow::new(handle, title.to_string(), "Notepad".to_string(), 7)
        };
        let windows = vec![
            notepad(1, "a.txt - Notepad"),
            notepad(2, "b.txt - Notepad"),
            window::SnapshotWindow::new(3, "Save As".to_string(), "#32770".to_string(), 7),
        ];
        let options = ScanOptions::resolve(None, Some("a.txt".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|window| window.handle)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
    }

    #[test]
    fn explicit_window_includes_related_popup_from_the_same_process() {
        let windows = vec![
            snapshot_window(1, "Claude"),
            window::SnapshotWindow::new(2, String::new(), "Popup".to_string(), 1),
            snapshot_window(3, "Edge"),
        ];
        let options = ScanOptions::resolve(None, Some("Claude".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|window| window.handle)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn table_renders_header_rule_and_rows() {
        let table = format_table(
            &["Name", "Depth"],
            &[vec!["Notepad".to_string(), "0".to_string()]],
        );
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("Name"));
        assert!(lines[1].starts_with("----"));
        assert!(lines[2].starts_with("Notepad"));
    }

    #[test]
    fn tree_renders_desktop_root_and_indentation() {
        let trees = vec![WindowTree {
            name: "Notepad".to_string(),
            children: vec!["(1,2) button \"OK\"  [action: click]".to_string()],
        }];
        let rendered = render_tree(&trees);
        assert!(rendered.starts_with("desktop\n"));
        assert!(rendered.contains("window \"Notepad\""));
        assert!(rendered.contains("(1,2) button \"OK\"  [action: click]"));
    }

    #[test]
    fn tree_falls_back_when_empty() {
        assert_eq!(render_tree(&[]), "No elements found.");
    }

    #[test]
    fn an_icon_glyph_alone_is_not_readable_text() {
        assert!(!has_readable_text("\u{E711}"));
        assert!(!has_readable_text(" \u{E710} "));
        assert!(has_readable_text("\u{E711} Close"));
        assert!(has_readable_text("7 文字"));
    }

    #[test]
    fn a_multi_line_name_is_printed_on_one_line() {
        assert_eq!(display_name("行 1,\n 列 609"), "行 1, 列 609");
        assert_eq!(display_name(" Windows (CRLF)"), "Windows (CRLF)");
    }

    #[test]
    fn format_tree_line_uses_action_verb() {
        let node = state::ElementNode {
            element_id: state::element_id(7, 3),
            parent_id: Some(state::element_id(7, 1)),
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: vec![state::SupportedAction::Invoke],
            name: "Submit".to_string(),
            control_type: "button".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        assert_eq!(
            format_tree_line(&node, "click"),
            format!(
                "(10,20) button \"Submit\"  [id={}, parent={}, actions=invoke, action: click]",
                state::element_id(7, 3),
                state::element_id(7, 1)
            )
        );
    }

    #[test]
    fn an_unnamed_control_is_identified_by_its_automation_id() {
        // Measured in Files: a file list shows a column of `checkbox ""`
        // rows, each with a meaningful AutomationId the caller never saw.
        let node = state::ElementNode {
            element_id: state::element_id(1, 0),
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: "SelectionCheckbox".to_string(),
            supported_actions: vec![state::SupportedAction::Toggle],
            name: String::new(),
            control_type: "checkbox".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        let line = format_tree_line(&node, "click");
        assert!(
            line.contains("automation_id=SelectionCheckbox"),
            "an unnamed control should carry its id: {line}"
        );
    }

    #[test]
    fn scroll_position_omits_unavailable_axes_but_keeps_zero() {
        let mut raw = raw_element((0, 0, 300, 200), None);
        raw.scroll_position.horizontal = Some(0.0);
        let node = raw_to_node(&raw, 1, 0, 0, 0).unwrap();
        let line = format_tree_line(&node, "scroll");
        assert!(line.contains("scroll_x=0%"), "{line}");
        assert!(!line.contains("scroll="), "{line}");

        raw.scroll_position.vertical = Some(42.0);
        let node = raw_to_node(&raw, 1, 0, 0, 0).unwrap();
        let line = format_tree_line(&node, "scroll");
        assert!(line.contains("scroll=42%, scroll_x=0%"), "{line}");
    }

    #[test]
    fn controls_can_be_interactive_by_role_or_by_action() {
        use windows::Win32::UI::Accessibility::{
            UIA_CustomControlTypeId, UIA_DataItemControlTypeId, UIA_HeaderItemControlTypeId,
            UIA_PaneControlTypeId, UIA_SpinnerControlTypeId,
        };
        let mut raw = raw_element((0, 0, 300, 200), None);
        for role in [
            UIA_DataItemControlTypeId,
            UIA_HeaderItemControlTypeId,
            UIA_SpinnerControlTypeId,
        ] {
            raw.control_type = role.0;
            assert!(raw.is_interactive());
        }
        for role in [UIA_CustomControlTypeId, UIA_PaneControlTypeId] {
            raw.control_type = role.0;
            assert!(!raw.is_interactive());
            raw.supported_actions.push(state::SupportedAction::Invoke);
            assert!(raw.is_interactive());
            raw.supported_actions.clear();
        }
    }

    #[test]
    fn a_named_control_does_not_repeat_its_automation_id() {
        // The name already identifies it, and every line is one the caller
        // has to read.
        let node = state::ElementNode {
            element_id: state::element_id(1, 0),
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: "SubmitButton".to_string(),
            supported_actions: vec![state::SupportedAction::Invoke],
            name: "Submit".to_string(),
            control_type: "button".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        let line = format_tree_line(&node, "click");
        assert!(
            !line.contains("automation_id"),
            "a named control should not repeat its id: {line}"
        );
    }

    fn raw_element(rect: (i32, i32, i32, i32), clickable: Option<(i32, i32)>) -> uia::RawElement {
        uia::RawElement {
            parent_index: None,
            runtime_id: Vec::new(),
            supported_actions: Vec::new(),
            control_type: 0,
            name: "n".to_string(),
            automation_id: String::new(),
            rect: windows::Win32::Foundation::RECT {
                left: rect.0,
                top: rect.1,
                right: rect.2,
                bottom: rect.3,
            },
            is_enabled: true,
            is_offscreen: false,
            has_keyboard_focus: false,
            is_modal: false,
            is_scrollable: false,
            scroll_position: state::ScrollPosition::default(),
            value: String::new(),
            states: Vec::new(),
            native_window: None,
            list_view: None,
            clickable_point: clickable,
        }
    }

    #[test]
    fn clickable_point_is_preferred_over_the_geometric_center() {
        let bounds = (0, 0, 100, 40);
        // No provider point: the geometric center stands.
        assert_eq!(element_center(&raw_element(bounds, None), bounds), (50, 20));
        // A provider point inside the element wins — this is the case where
        // the center lands on a child or on padding.
        assert_eq!(
            element_center(&raw_element(bounds, Some((12, 30))), bounds),
            (12, 30)
        );
    }

    #[test]
    fn an_out_of_bounds_clickable_point_falls_back_to_the_center() {
        let bounds = (0, 0, 100, 40);
        for stale in [(200, 20), (-5, 20), (50, 400)] {
            assert_eq!(
                element_center(&raw_element(bounds, Some(stale)), bounds),
                (50, 20),
                "stale point {stale:?} must not be trusted"
            );
        }
    }

    #[test]
    fn display_filter_clips_nodes_and_recomputes_center() {
        let node = state::ElementNode {
            element_id: 0,
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: Vec::new(),
            name: "partly visible".to_string(),
            control_type: "button".to_string(),
            center: (100, 100),
            bounding_box: (0, 0, 200, 200),
            has_focus: false,
            ..Default::default()
        };
        let region = windows::Win32::Foundation::RECT {
            left: 100,
            top: 50,
            right: 150,
            bottom: 120,
        };
        let clipped = clip_node_to_rect(node, Some(&region)).unwrap();
        assert_eq!(clipped.bounding_box, (100, 50, 150, 120));
        assert_eq!(clipped.center, (125, 85));
    }
}
