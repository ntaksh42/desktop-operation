//! `Sequence` tool: runs several input steps in one call.
//!
//! Each tool call costs the caller a model round trip, which takes far longer
//! than the action itself. Steps whose outcome the caller can predict (click a
//! cell, type an operand, press Enter) go in one call and come back as one
//! report, so a run of inputs takes about as long as a person doing it.
//!
//! Two checks keep a batch from running on blind once the screen is not what
//! the caller predicted: a step can wait for the state the next step needs
//! (`until`), and a dialog that comes up unasked for stops the batch, since
//! the steps after it would land on the dialog or on nothing.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::Deserialize;

use crate::delivery::Disposition;
use crate::params::opt_bool;
use crate::semantic::WAS_SENT;
use crate::tools::click::{self, ClickParams};
use crate::tools::invoke_element::{self, InvokeElementParams};
use crate::tools::move_mouse::{self, MoveParams};
use crate::tools::opened;
use crate::tools::screenshot::{self, ScreenshotParams};
use crate::tools::scroll::{self, ScrollParams};
use crate::tools::settle;
use crate::tools::shortcut::{self, ShortcutParams};
use crate::tools::snapshot::{self, SnapshotParams};
use crate::tools::typing::{self, TypeParams};
use crate::tools::wait_for::{self, WaitForParams};
use crate::window;

/// How long `opens_window` waits for the new window.
const OPENS_WINDOW_TIMEOUT: Duration = Duration::from_secs(3);
/// How often `opens_window` looks for it.
const OPENS_WINDOW_POLL: Duration = Duration::from_millis(15);

/// Time between characters a `Keys` step types.
const KEYS_INTERVAL: Duration = Duration::from_millis(5);

/// Most steps one call may run.
pub const MAX_STEPS: usize = 100;
/// Longest pause, in milliseconds, that a step or `pause_ms` may ask for.
pub const MAX_PAUSE_MS: u64 = 10_000;
/// How long a Settle step waits at most when it does not say.
const SETTLE_MS: u64 = 3000;
/// The longest it may be asked to wait, for work that shows its progress.
const MAX_SETTLE_MS: u64 = 60_000;

/// One step: the name of a tool in `tool`, and that tool's parameters beside
/// it (without `headed`, which the whole sequence shares).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(tag = "tool")]
pub enum Step {
    Click(ClickParams),
    Type(TypeParams),
    Scroll(ScrollParams),
    Move(MoveParams),
    Shortcut(ShortcutParams),
    InvokeElement(InvokeElementParams),
    /// Open a menu and invoke its command in one step. Use exact menu item
    /// names, e.g. {"tool":"Menu","window":"Editor","path":["File","Save"]}.
    Menu {
        window: String,
        path: Vec<String>,
    },
    WaitFor(WaitForParams),
    /// Reads a window, as Snapshot does, so the batch ends with what the
    /// caller would otherwise call Snapshot for.
    Snapshot(SnapshotParams),
    /// Captures the screen or a window, as Screenshot does; the picture comes
    /// with the answer, for windows the application draws itself.
    Screenshot(ScreenshotParams),
    /// Types `text` into whatever has the keyboard focus, as a person keeps
    /// typing into the box that just opened. Needs headed. A line break in
    /// `text` presses Enter and a tab presses Tab.
    Keys {
        text: String,
    },
    /// Waits until a window has stopped changing on screen and takes input:
    /// the one named by `window`, or whichever is in front (the one last read
    /// when not headed). Goes on as soon as
    /// that holds, and after `ms` milliseconds (default 3000, at most 60000)
    /// in any case. A dialog that only shows progress is waited out. Use it where the length of a Pause would be a guess.
    /// A still window is not proof that the work is done: an application can
    /// begin drawing a result later. When the next step or the answer needs a
    /// result, wait for it instead, with `until` ({"condition": "element",
    /// "text": "<a row of the result>", "window_name": "<title>"}) or `verify`
    /// on the step that asks for it; the batch stops when it does not come.
    Settle {
        window: Option<String>,
        ms: Option<u64>,
    },
    /// Waits `ms` milliseconds (at most 10000).
    Pause {
        ms: u64,
    },
}

impl Step {
    /// The window the step's input goes to, for steps that use the mouse or
    /// keyboard: the one under `loc`, or the one in front. `None` for steps
    /// that go through UI Automation or only read.
    fn input_target(&self) -> Option<isize> {
        let at = |loc: &Option<crate::params::ListOrString<i32>>, label: Option<i64>| {
            if loc.is_none() || label.is_some() {
                return None;
            }
            let (x, y) = super::support::resolve_point_required(loc.clone(), None).ok()?;
            window::root_window_at(x, y)
        };
        if crate::background::reason().is_some() {
            return None;
        }
        match self {
            Self::Click(params) if let Some(name) = &params.window => {
                click::window_named(name).ok()
            }
            Self::Click(params) => at(&params.loc, params.label),
            Self::Type(params) => at(&params.loc, params.label),
            Self::Scroll(params) => at(&params.loc, params.label),
            Self::Move(params) => at(&params.loc, params.label),
            Self::Shortcut(_) | Self::Keys { .. } => Some(window::foreground_handle()),
            _ => None,
        }
    }

    /// Resolve the recipient before the action can change the foreground window.
    fn opening_target(&self, input: Option<isize>) -> Option<isize> {
        if opened::is_reference(self.window()) {
            return opened::resolve().ok();
        }
        let point = |loc: &Option<crate::params::ListOrString<i32>>, label: Option<i64>| {
            if let Some(label) = label {
                return super::support::resolve_label_value(label)
                    .ok()
                    .map(|n| n.owner_handle);
            }
            let (x, y) = super::support::resolve_point_required(loc.clone(), None).ok()?;
            window::root_window_at(x, y)
        };
        input.or_else(|| match self {
            Self::Click(p) if let Some(name) = &p.window => click::window_named(name).ok(),
            Self::Click(p) => point(&p.loc, p.label),
            Self::Type(p) => point(&p.loc, p.label),
            Self::Move(p) => point(&p.loc, p.label),
            Self::Scroll(p) => point(&p.loc, p.label),
            Self::InvokeElement(p) => {
                if let Some(ids) = p.element_ids.clone()
                    && let Some(id) = ids.into_list().ok()?.last()
                {
                    return crate::state::resolve_element(*id)
                        .ok()
                        .map(|n| n.owner_handle);
                }
                if let Some(id) = p.element_id {
                    return crate::state::resolve_element(id)
                        .ok()
                        .map(|n| n.owner_handle);
                }
                match &p.window {
                    Some(name) => window::find_by_name(name).ok()?.map(|w| w.handle),
                    None => crate::state::latest_target(),
                }
            }
            Self::Menu { window: name, .. } => window::find_by_name(name).ok()?.map(|w| w.handle),
            Self::Shortcut(_) => crate::state::latest_target(),
            _ => Some(window::foreground_handle()),
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Click(_) => "Click",
            Self::Type(_) => "Type",
            Self::Scroll(_) => "Scroll",
            Self::Move(_) => "Move",
            Self::Shortcut(_) => "Shortcut",
            Self::InvokeElement(_) => "InvokeElement",
            Self::Menu { .. } => "Menu",
            Self::WaitFor(_) => "WaitFor",
            Self::Snapshot(_) => "Snapshot",
            Self::Screenshot(_) => "Screenshot",
            Self::Keys { .. } => "Keys",
            Self::Settle { .. } => "Settle",
            Self::Pause { .. } => "Pause",
        }
    }

    /// Whether the step sends something to an application, rather than reads
    /// it or waits.
    fn acts(&self) -> bool {
        match self {
            Self::Click(_)
            | Self::Type(_)
            | Self::Scroll(_)
            | Self::Move(_)
            | Self::Shortcut(_)
            | Self::InvokeElement(_)
            | Self::Menu { .. }
            | Self::Keys { .. } => true,
            Self::WaitFor(_)
            | Self::Snapshot(_)
            | Self::Screenshot(_)
            | Self::Settle { .. }
            | Self::Pause { .. } => false,
        }
    }

    /// The window the step names, for the tools that take one.
    fn window(&self) -> Option<&str> {
        match self {
            Self::Click(params) => params.window.as_deref(),
            Self::Type(params) => params.named_target.window.as_deref(),
            Self::Scroll(params) => params.named_target.window.as_deref(),
            Self::InvokeElement(params) => params.window.as_deref(),
            Self::Menu { window, .. } => Some(window),
            Self::Settle { window, .. } => window.as_deref(),
            Self::WaitFor(params) => params.window_name.as_deref(),
            Self::Snapshot(params) => params.window.as_deref(),
            Self::Screenshot(params) => params.window.as_deref(),
            _ => None,
        }
    }

    /// Seconds the step may be expected to take beyond an ordinary action:
    /// typing a long text, a pause, a wait it asks for, a scan.
    pub fn extra_seconds(&self) -> f64 {
        match self {
            Self::Type(params) => params.text.chars().count() as f64 * 0.1,
            Self::Keys { text } => text.chars().count() as f64 * 0.1,
            Self::Pause { ms } => (*ms).min(MAX_PAUSE_MS) as f64 / 1000.0,
            Self::Settle { ms, .. } => ms.unwrap_or(SETTLE_MS).min(MAX_SETTLE_MS) as f64 / 1000.0,
            Self::Menu { path, .. } => path.len().min(10).saturating_sub(1) as f64 * 2.0,
            Self::WaitFor(params) => params.timeout.unwrap_or(10.0),
            Self::Snapshot(params) => snapshot::scan_budget_ms(params) as f64 / 1000.0,
            // Capturing and encoding a large window takes about a second.
            Self::Screenshot(_) => 2.0,
            Self::InvokeElement(params) if params.has_wait() => params.wait_timeout.unwrap_or(10.0),
            _ => 0.0,
        }
    }

    fn waits_for_new_window(&self) -> bool {
        matches!(self, Self::InvokeElement(p) if p.wait_for_window.is_some())
    }

    /// Runs the step. A picture it takes goes to `pictures`.
    fn run(
        self,
        pictures: &mut Vec<(Vec<u8>, &'static str)>,
        wait_for_cell: bool,
        on_invoke: impl FnOnce(&invoke_element::Outcome),
        on_snapshot: impl FnOnce(&SnapshotParams, &snapshot::SnapshotResult),
    ) -> Result<String, String> {
        match self {
            Self::Click(params) => click::click(params),
            Self::Type(params) if wait_for_cell => typing::type_cell(params),
            Self::Type(params) => typing::type_text(params),
            Self::Scroll(params) => scroll::scroll(params),
            Self::Move(params) => move_mouse::move_mouse(params),
            Self::Shortcut(params) => shortcut::shortcut(params),
            Self::InvokeElement(params) => {
                let result = invoke_element::invoke_and_wait(params);
                on_invoke(&result);
                if result.ok {
                    Ok(result.message)
                } else {
                    Err(result.message)
                }
            }
            Self::Menu { window, path } => invoke_element::menu(&window, &path),
            Self::WaitFor(params) => wait_for::wait_for(params),
            Self::Snapshot(params) => {
                snapshot::validate_params(&params)?;
                let late = opened::is_reference(params.window.as_deref())
                    && opened::resolve().is_ok_and(|window| !opened::is_ready(window));
                snapshot::snapshot_observed(&params, |result| on_snapshot(&params, result)).map(
                    |output| {
                        if late {
                            format!("{}\n{}", output.text, opened::NOT_READY)
                        } else {
                            output.text
                        }
                    },
                )
            }
            Self::Screenshot(params) => {
                screenshot::validate_params(&params)?;
                let output = screenshot::screenshot(&params)?;
                pictures.push((output.image_bytes, output.mime_type));
                // The picture's coordinate lines are what a later click needs;
                // the window tables are in the picture.
                let coordinates: Vec<&str> = output
                    .text
                    .lines()
                    .filter(|line| line.starts_with("Screenshot "))
                    .collect();
                Ok(format!(
                    "Picture {} attached.
{}",
                    pictures.len(),
                    coordinates.join(
                        "
"
                    )
                ))
            }
            Self::Keys { text } => {
                crate::background::ensure_input_allowed("Keys")?;
                let _overlay = crate::overlay::InputOverlay::show();
                let note = super::cells::type_entries(
                    super::cells::focused_field(),
                    &text,
                    false,
                    KEYS_INTERVAL,
                    crate::input_sim::input_settle_delay(),
                )?
                .map(|note| format!("\n{note}"))
                .unwrap_or_default();
                Ok(format!(
                    "Typed {} characters into the focused window.{note}",
                    text.chars().count()
                ))
            }
            Self::Settle { window, ms } => {
                let ms = ms.unwrap_or(SETTLE_MS);
                if ms > MAX_SETTLE_MS {
                    return Err(format!(
                        "Settle ms must be at most {MAX_SETTLE_MS}, got {ms}."
                    ));
                }
                settle::settle(window.as_deref(), Duration::from_millis(ms))
            }
            Self::Pause { ms } => {
                if ms > MAX_PAUSE_MS {
                    return Err(format!(
                        "Pause ms must be at most {MAX_PAUSE_MS}, got {ms}."
                    ));
                }
                std::thread::sleep(Duration::from_millis(ms));
                Ok(format!("Paused {ms} ms."))
            }
        }
    }
}

/// State to read back after a step, without repeating the action.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Verify {
    pub window: String,
    /// Match names and automation ids as Snapshot does. Requires count.
    pub find: Option<String>,
    /// Let find also match what a control holds, as in Snapshot: a field's
    /// text, or a list row's other columns.
    pub find_value: Option<bool>,
    pub role: Option<String>,
    pub count: Option<usize>,
    /// The window must still be open and its title must not contain this text.
    pub title_excludes: Option<String>,
    /// Seconds to wait, default 10, at most 120.
    pub timeout: Option<f64>,
}

impl Verify {
    /// Only the same full-window UIA query has the scope verification needs.
    /// A subtree, DOM page, or desktop sweep cannot prove its element count.
    fn observes(&self, params: &SnapshotParams) -> bool {
        self.find.is_some()
            && params.window.as_deref() == Some(self.window.as_str())
            && params.root_id.is_none()
            && params.scope != Some(snapshot::SnapshotScope::All)
            && !params.alone
            && opt_bool(&params.use_ui_tree, true).unwrap_or(false)
            && !opt_bool(&params.use_dom, false).unwrap_or(true)
    }

    fn validate(&self) -> Result<(), String> {
        wait_for::validate_timeout(self.timeout)?;
        window::pid_query(&self.window)?;
        if self.window.trim().is_empty()
            || self.find.is_some() != self.count.is_some()
            || (self.count.is_none()
                && (self.title_excludes.is_none()
                    || self.role.is_some()
                    || self.find_value.is_some()))
            || [&self.find, &self.role, &self.title_excludes]
                .into_iter()
                .flatten()
                .any(|s| s.trim().is_empty())
        {
            return Err("verify requires window and either find with count or title_excludes; fields cannot be blank".into());
        }
        Ok(())
    }

    fn check(
        &self,
        remaining: Duration,
        last_count: &mut Option<usize>,
        observed: Option<&snapshot::SnapshotResult>,
    ) -> Result<String, String> {
        let windows = window::list_snapshot_windows();
        let target = crate::window_search::find(&self.window, &windows)?;
        if !window::is_enabled(target.handle) || window::is_hung(target.handle) {
            return Err("Target is busy or blocked".into());
        }
        let mut details = Vec::new();
        if let Some(marker) = &self.title_excludes {
            if target.title.to_lowercase().contains(&marker.to_lowercase()) {
                return Err(format!("Title still contains {marker:?}"));
            }
            details.push(format!("title {:?} excludes {marker:?}", target.title));
        }
        if let (Some(find), Some(expected)) = (&self.find, self.count) {
            // ElementPoll omits automation ids and native list names, both
            // required for the Snapshot matching rules used by verification.
            let captured;
            let result = if let Some(result) = observed {
                result
            } else {
                captured = snapshot::capture(&SnapshotParams {
                    window: Some(self.window.clone()),
                    summary: Some(crate::params::BoolOrString::Bool(true)),
                    timeout_ms: Some(remaining.as_millis().clamp(100, 2000) as u64),
                    ..Default::default()
                })?;
                &captured
            };
            if !result.scanned_windows.contains(&target.handle) {
                return Err("Target changed during verification".into());
            }
            let count = snapshot::count_matches(
                result,
                target.handle,
                find,
                self.role.as_deref(),
                self.find_value.unwrap_or(false),
            )?;
            *last_count = Some(count);
            if count != expected {
                return Err("Count mismatch".into());
            }
            details.push(format!(
                "{find:?}: {count} {}",
                if count == 1 { "match" } else { "matches" }
            ));
            if !result.unread.is_empty() {
                let others: Vec<_> = result.unread.iter().map(|w| w.describe()).collect();
                details.push(format!(
                    "not counting other windows of the application: {}",
                    others.join("; ")
                ));
            }
        }
        Ok(details.join(", "))
    }

    /// The window meant, when its title has the marker that is to go.
    fn marked_window(&self) -> Option<isize> {
        self.title_excludes.as_ref()?;
        let windows = window::list_snapshot_windows();
        let target = crate::window_search::find(&self.window, &windows).ok()?;
        (!self.unmarked(target.handle)).then_some(target.handle)
    }

    /// Whether the title of `window` is without the marker.
    fn unmarked(&self, window: isize) -> bool {
        let title = window::window_title(windows::Win32::Foundation::HWND(window as *mut _));
        self.title_excludes.as_ref().is_some_and(|marker| {
            !title.trim().is_empty() && !title.to_lowercase().contains(&marker.to_lowercase())
        })
    }

    fn wait(
        &self,
        last_count: &mut Option<usize>,
        mut observed: Option<(String, Option<usize>)>,
    ) -> Result<String, String> {
        let deadline = Instant::now() + wait_for::validate_timeout(self.timeout)?;
        loop {
            if crate::deadline::current().is_some_and(|call| call.is_abandoned()) {
                return Err("Verification interrupted".into());
            }
            let checked = observed
                .take()
                .map(|(details, count)| {
                    *last_count = count;
                    Ok(details)
                })
                .unwrap_or_else(|| {
                    self.check(
                        deadline.saturating_duration_since(Instant::now()),
                        last_count,
                        None,
                    )
                });
            let error = match checked {
                Ok(details) => return Ok(details),
                Err(error) => error,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining <= Duration::from_millis(100) {
                return Err(match (&self.find, self.count, *last_count) {
                    (Some(find), Some(expected), Some(count)) => format!(
                        "{error}. {find:?}: expected {expected}, last complete count {count}"
                    ),
                    _ => error,
                });
            }
            std::thread::sleep((remaining / 2).min(Duration::from_millis(150)));
        }
    }
}

/// A step, and what must hold before the next one runs.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StepSpec {
    #[serde(flatten)]
    pub step: Step,
    /// Waits after the step, as WaitFor does, until the state the next step
    /// needs holds: `{"condition": "window_open", "text": "<title>"}` for a
    /// window or input box the step opens, `{"condition": "text", "text":
    /// "...", "window_name": "..."}` for a value it shows. The batch stops
    /// when it does not hold within `timeout` (default 10 s). A dialog that
    /// `until` names does not stop the batch.
    pub until: Option<WaitForParams>,
    /// Check an exact element count and/or the absence of a title marker after until.
    pub verify: Option<Verify>,
    /// Headed Type with loc and press_enter: wait for the cell editor
    /// and for focus to return to the grid. Follow the row with Screenshot.
    pub wait_for_cell: Option<bool>,
    /// Waits after the step until a window that was not there before it is
    /// shown, titled or not: the input box, drop-down or dialog the step
    /// opens, so the next step does not type before it is there. Defaults to
    /// false. The batch stops when none comes within 3 s, and a dialog it
    /// waited for does not stop the batch. For another process, specify
    /// its expected title with until (window_open or active_window). Later
    /// steps pass `@opened` as `window` to act on it without its title; their
    /// find and role wait up to 3 s for a control that is not there yet.
    pub opens_window: Option<bool>,
}

impl StepSpec {
    fn extra_seconds(&self) -> f64 {
        let opens = if self.opens_window == Some(true) && !self.step.waits_for_new_window() {
            OPENS_WINDOW_TIMEOUT.as_secs_f64()
        } else {
            0.0
        };
        let control = if opened::is_reference(self.step.window()) {
            opened::CONTROL_TIMEOUT.as_secs_f64()
        } else {
            0.0
        };
        let cell = if self.wait_for_cell == Some(true) {
            typing::CELL_TIMEOUT.as_secs_f64() * 2.0
        } else {
            0.0
        };
        opens
            + cell
            + control
            + self
                .verify
                .as_ref()
                .map_or(0.0, |v| v.timeout.unwrap_or(10.0))
            + self.step.extra_seconds()
            + self
                .until
                .as_ref()
                .map_or(0.0, |until| until.timeout.unwrap_or(10.0))
    }
}

/// Why the batch cannot run: a step names the opened window before any step
/// opens one. Found before the first step, so that nothing is done.
fn check_references(steps: &[StepSpec]) -> Result<(), String> {
    let mut opens = false;
    for (index, spec) in steps.iter().enumerate() {
        let named = opened::is_reference(spec.step.window());
        let here = opens;
        opens |= spec.opens_window == Some(true) || spec.step.waits_for_new_window();
        // `until` is looked at after the window has opened.
        let awaited = spec
            .until
            .as_ref()
            .is_some_and(|until| opened::is_reference(until.window_name.as_deref()));
        let waits = spec.until.iter().chain(match &spec.step {
            Step::WaitFor(params) => Some(params),
            _ => None,
        });
        for wait in waits {
            if opened::is_reference(wait.window_name.as_deref()) && waits_for_window(wait) {
                return Err(format!(
                    "Step {} waits for {} by title; opens_window has waited for it already. {}",
                    index + 1,
                    opened::REFERENCE,
                    crate::semantic::NOT_SENT
                ));
            }
        }
        // So is `verify`.
        let verified = spec
            .verify
            .as_ref()
            .is_some_and(|check| opened::is_reference(Some(&check.window)));
        if named && !here || (awaited || verified) && !opens {
            return Err(format!(
                "Step {} names window {}, but no step before it has opens_window=true or wait_for_window. {}",
                index + 1,
                opened::REFERENCE,
                crate::semantic::NOT_SENT
            ));
        }
    }
    Ok(())
}

/// Whether `wait` is for a window with a title, rather than for what one shows.
fn waits_for_window(wait: &WaitForParams) -> bool {
    matches!(
        wait.condition.trim().to_lowercase().as_str(),
        "window_open" | "open" | "active_window" | "window"
    )
}

/// The title, lowercased, of the window `until` waits for, if it waits for one.
fn awaited_window(until: Option<&WaitForParams>) -> Option<String> {
    let until = until?;
    waits_for_window(until)
        .then(|| {
            until
                .window_name
                .as_ref()
                .or(until.text.as_ref())
                .map(|text| text.trim().to_lowercase())
                .filter(|t| !t.is_empty())
        })
        .flatten()
}

/// Parameters for the `Sequence` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SequenceParams {
    /// Steps run in order, each `{"tool": "<name>", ...that tool's parameters,
    /// "until": {...}?}`. Tools: Click, Type, Scroll, Move, Shortcut,
    /// InvokeElement, WaitFor, Snapshot, Screenshot, Keys, Settle (`{"tool":
    /// "Settle"}`) and Pause (`{"tool": "Pause", "ms": 200}`). At most 100 steps.
    pub steps: Vec<StepSpec>,
    /// Milliseconds to wait after each step but the last, for applications
    /// that need a moment between inputs. Defaults to 0, at most 10000.
    /// Prefer `until`, which waits only as long as needed.
    pub pause_ms: Option<u64>,
}

impl SequenceParams {
    /// A sequence can intentionally open a dialog, act on it and keep
    /// going. Its own per-step checks know which dialogs are expected.
    pub(crate) fn waits_for_ui(&self) -> bool {
        self.steps.iter().any(|spec| {
            spec.verify.is_some()
                || spec.wait_for_cell == Some(true)
                || spec.until.is_some()
                || spec.opens_window == Some(true)
                || matches!(spec.step, Step::WaitFor(_))
                || matches!(&spec.step, Step::InvokeElement(p)
                    if p.has_wait())
        })
    }

    /// Seconds the whole sequence may be expected to take beyond one action
    /// per step.
    pub fn extra_seconds(&self) -> f64 {
        let pauses = self.pause_ms.unwrap_or(0).min(MAX_PAUSE_MS) as f64 / 1000.0
            * self.steps.len().saturating_sub(1) as f64;
        // Every step is an action of its own.
        let actions = self.steps.len().saturating_sub(1) as f64 * 2.0;
        pauses + actions + self.steps.iter().map(StepSpec::extra_seconds).sum::<f64>()
    }
}

fn visible_before_step(windows: Vec<window::WindowInfo>) -> HashSet<(u32, isize)> {
    windows.into_iter().map(|w| (w.pid, w.handle)).collect()
}

/// The owner of a window an application puts up beside its input without
/// anything to operate in it: what is typed goes on in the owner.
fn owner_behind_empty(dialog: &window::WindowInfo) -> Option<window::WindowInfo> {
    let owner = window::owner_of(dialog.handle)?;
    if !window::is_shown(owner)
        || crate::native::has_usable_child(windows::Win32::Foundation::HWND(
            dialog.handle as *mut _,
        ))
    {
        return None;
    }
    // Controls drawn without windows of their own show only here.
    let read = snapshot::capture_popup_with_ids(dialog.handle).ok()?;
    let empty = read.interactive_nodes.is_empty() && read.informative_nodes.is_empty();
    empty.then(|| window::WindowInfo {
        handle: owner,
        title: window::window_title(windows::Win32::Foundation::HWND(owner as *mut _)),
        pid: window::process_id(owner),
    })
}

/// Where the input goes on when `dialog` has nothing to operate, with a
/// picture of it; else where keys would land now.
fn guide_to_input(
    dialog: &window::WindowInfo,
    pictures: &mut Vec<(Vec<u8>, &'static str)>,
) -> String {
    let Some(owner) = owner_behind_empty(dialog) else {
        return input_hint(dialog);
    };
    let selector = format!("pid:{} {}", owner.pid, owner.title);
    let hwnd = windows::Win32::Foundation::HWND(owner.handle as *mut _);
    let mut text =
        format!("That window shows nothing to operate; what it belongs to is window={selector:?}.");
    if let Some(focus) = crate::native::thread_focus(hwnd)
        && let Some((x, y, width, height)) = window::get_window_rect(focus.0 as isize)
    {
        text += &format!(
            " Keyboard focus: {} at ({x},{y}), {width}x{height}.",
            crate::win32_tree::class_name(focus)
        );
    }
    if let Some((x, y)) = crate::native::thread_caret(hwnd) {
        text += &format!(" Text caret at ({x},{y}).");
    }
    let shot = screenshot::screenshot(&screenshot::ScreenshotParams {
        window: Some(selector),
        ..Default::default()
    });
    if let Ok(shot) = shot {
        pictures.push((shot.image_bytes, shot.mime_type));
        text += &format!(" Picture {} attached shows it.", pictures.len());
    }
    text + " Look at what it holds before sending more keys."
}

// Report where keys would land without reading text or moving focus.
fn input_hint(dialog: &window::WindowInfo) -> String {
    let fallback = || {
        format!(
            "Snapshot it with window=\"pid:{} {}\". Check the input target before sending keys.",
            dialog.pid, dialog.title
        )
    };
    let active = window::foreground_handle();
    if active == 0
        || window::process_id(active) != dialog.pid
        || (active != dialog.handle
            && window::owner_of(dialog.handle) != Some(active)
            && !window::owned_by(active, dialog.handle))
    {
        return fallback();
    }
    let Some(edit) =
        crate::native::thread_focus(windows::Win32::Foundation::HWND(active as *mut _))
    else {
        return fallback();
    };
    let handle = edit.0 as isize;
    let class = crate::win32_tree::class_name(edit);
    if !is_edit_class(&class)
        || !window::is_enabled(handle)
        || !window::is_shown(handle)
        || window::root_window(handle) != active
        || window::foreground_handle() != active
    {
        return fallback();
    }
    let Some((x, y, width, height)) =
        window::get_window_rect(handle).filter(|&(_, _, w, h)| w > 0 && h > 0)
    else {
        return fallback();
    };
    format!(
        "Keyboard focus: edit in {} at ({x},{y}), {width}x{height}, pid {}. Verify this field before continuing with Keys.",
        describe(active),
        dialog.pid
    )
}

fn is_edit_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("edit")
        || class
            .to_ascii_lowercase()
            .starts_with("windowsforms10.edit.")
}

/// Windows that hold their owner until answered: titled windows whose owner
/// no longer takes input.
fn dialogs() -> Vec<window::WindowInfo> {
    window::list_windows()
        .into_iter()
        .filter(|shown| {
            window::owner_of(shown.handle).is_some_and(|owner| !window::is_enabled(owner))
        })
        .collect()
}

/// Narrowest a window may be, in pixels, and still count as one a step
/// opened. Thinner ones are frames and shadows drawn around others.
const MIN_OPENED_SIDE: i32 = 8;

#[cfg(test)]
thread_local! {
    static SHOWN_WINDOW_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every shown top-level window, titled or not, big enough to type into.
fn shown_windows() -> Vec<isize> {
    #[cfg(test)]
    SHOWN_WINDOW_SCANS.set(SHOWN_WINDOW_SCANS.get() + 1);
    window::all_top_level()
        .into_iter()
        .filter(|&handle| window::is_shown(handle))
        .filter(|&handle| {
            window::get_window_rect(handle).is_some_and(|(_, _, width, height)| {
                width >= MIN_OPENED_SIDE && height >= MIN_OPENED_SIDE
            })
        })
        .collect()
}

const SETTLE: Duration = Duration::from_millis(120);

fn matches_opening(process: u32, pid: u32, expected: Option<&str>, title: &str) -> bool {
    match expected {
        Some(name) => match window::pid_query(name) {
            Ok(Some((id, needle))) => {
                id == pid && title.to_lowercase().contains(&needle.to_lowercase())
            }
            Ok(None) => !name.is_empty() && title.to_lowercase().contains(&name.to_lowercase()),
            Err(_) => false,
        },
        None => process != 0 && pid == process,
    }
}

/// Dialog target declared by the step immediately following a step.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NextTarget {
    None,
    Opened,
    Window(String),
}

impl NextTarget {
    fn of(step: &Step) -> Self {
        match step {
            Step::WaitFor(params) => awaited_window(Some(params)).map_or(Self::None, Self::Window),
            other => match other.window().map(str::trim).filter(|w| !w.is_empty()) {
                Some(window) if opened::is_reference(Some(window)) => Self::Opened,
                Some(window) => Self::Window(window.to_lowercase()),
                None => Self::None,
            },
        }
    }

    fn matches(&self, pid: u32, title: &str, current_window: Option<&str>) -> bool {
        match self {
            Self::None => false,
            Self::Opened => true,
            Self::Window(expected) => {
                if current_window == Some(expected.as_str()) {
                    return false;
                }
                matches_opening(0, pid, Some(expected), title)
            }
        }
    }
}

/// Recheck eligibility on every poll, including after a transient popup closes.
fn wait_for_new_window(
    before: &HashSet<isize>,
    process: u32,
    expected: Option<&str>,
) -> Option<isize> {
    let deadline = Instant::now() + OPENS_WINDOW_TIMEOUT;
    let mut pending = None;
    while Instant::now() < deadline {
        let front = window::foreground_handle();
        let candidate = shown_windows()
            .into_iter()
            .filter(|h| !before.contains(h))
            .filter(|&h| {
                let title = expected
                    .map(|_| window::window_title(windows::Win32::Foundation::HWND(h as *mut _)))
                    .unwrap_or_default();
                matches_opening(process, window::process_id(h), expected, &title)
            })
            .min_by_key(|&h| h != front);
        match (candidate, pending) {
            (Some(h), Some((last, since))) if h == last => {
                if Instant::now().duration_since(since) >= SETTLE {
                    return Some(h);
                }
            }
            _ => pending = candidate.map(|h| (h, Instant::now())),
        }
        std::thread::sleep(OPENS_WINDOW_POLL);
    }
    None
}

fn dialog_key(pid: u32, owner: Option<isize>, title: &str) -> Option<(u32, isize, String)> {
    let owner = owner?;
    (pid != 0 && !title.is_empty()).then(|| (pid, owner, title.to_owned()))
}

/// A window as the report names it: its title, or that it has none, and
/// where it is.
fn describe(handle: isize) -> String {
    let title = window::window_title(windows::Win32::Foundation::HWND(handle as *mut _));
    let place = window::get_window_rect(handle)
        .map(|(left, top, width, height)| format!(" at ({left},{top}), {width}x{height}"))
        .unwrap_or_default();
    if title.is_empty() {
        format!("(untitled){place}")
    } else {
        format!("\"{title}\"{place}")
    }
}

/// Runs the steps in order and stops at the first that fails, whose `until`
/// does not hold, or that brings up a dialog nobody waited for.
///
/// The report lists each step's own report with the time it took. A failure
/// ends with the failing step's error, so the disposition judged from it
/// covers the steps before.
pub fn sequence(params: SequenceParams) -> Result<String, String> {
    sequence_with_pictures(params, &mut Vec::new())
}

/// [`sequence`], giving the pictures that Screenshot steps took.
pub fn sequence_with_pictures(
    params: SequenceParams,
    pictures: &mut Vec<Vec<u8>>,
) -> Result<String, String> {
    let mut images = Vec::new();
    let result = run_steps(params, &mut images, &mut Vec::new(), &mut Vec::new());
    pictures.extend(images.into_iter().map(|(bytes, _)| bytes));
    result
}

/// Keep observed state separate from delivery: a condition can already be
/// true, and an earlier action in the batch may have no independent readback.
pub(crate) fn run_steps(
    params: SequenceParams,
    pictures: &mut Vec<(Vec<u8>, &'static str)>,
    checks: &mut Vec<serde_json::Value>,
    step_results: &mut Vec<serde_json::Value>,
) -> Result<String, String> {
    let total = params.steps.len();
    if total == 0 {
        return Err("steps is empty: give at least one step.".to_string());
    }
    if total > MAX_STEPS {
        return Err(format!("steps has {total} entries; at most {MAX_STEPS}."));
    }
    let pause = params.pause_ms.unwrap_or(0);
    if pause > MAX_PAUSE_MS {
        return Err(format!(
            "pause_ms must be at most {MAX_PAUSE_MS}, got {pause}."
        ));
    }
    for spec in &params.steps {
        if spec.wait_for_cell == Some(true) {
            let Step::Type(p) = &spec.step else {
                return Err("wait_for_cell requires a Type step".into());
            };
            if p.loc.is_none()
                || !crate::params::opt_bool(&p.press_enter, false)?
                || p.text.contains(['\r', '\n', '\t'])
                || p.text.is_empty()
                || crate::background::reason().is_some()
            {
                return Err("wait_for_cell requires headed Type with loc, single-line text and press_enter=true".into());
            }
        }
        if let Some(check) = &spec.verify {
            check.validate()?;
        }
    }
    check_references(&params.steps)?;
    let _batch = opened::Batch::begin();
    let mut lines = Vec::with_capacity(total + 1);
    // Windows a step waited for. An application can hide and show the same
    // input box again for each entry, and one the caller expected is no
    // dialog to stop at.
    let mut known: HashSet<isize> = HashSet::new();
    // Their titles: an application may open a new window of the same kind
    // for each entry.
    let mut known_titles = HashSet::new();
    let stop = |lines: &mut Vec<String>, number: usize, last: String| {
        if number < total {
            lines.push(format!(
                "Stopped at step {number} of {total}; steps {}-{total} were not run.",
                number + 1
            ));
        }
        lines.push(last);
        Err(lines.join("\n"))
    };
    let next_targets: Vec<NextTarget> = params
        .steps
        .iter()
        .skip(1)
        .map(|spec| NextTarget::of(&spec.step))
        .collect();
    let last_settle = params
        .steps
        .iter()
        .rposition(|spec| matches!(spec.step, Step::Settle { .. }));
    for (index, spec) in params.steps.into_iter().enumerate() {
        let number = index + 1;
        let name = spec.step.name();
        if crate::deadline::current().is_some_and(|call| call.is_abandoned()) {
            return stop(
                &mut lines,
                number,
                format!(
                    "{number}. {name} not run: the call expired. {}",
                    crate::semantic::NOT_SENT
                ),
            );
        }
        let waits_out_progress = last_settle.is_some_and(|last| index <= last);
        crate::deadline::step_begins(format!("{number}. {name}"), waits_out_progress);
        // Applying a change can disable an existing editor's owner. That
        // reclassifies the editor as modal without opening a new dialog.
        let before = visible_before_step(window::list_windows());
        let started = Instant::now();
        let StepSpec {
            step,
            until,
            verify,
            opens_window,
            wait_for_cell,
        } = spec;
        let awaited = awaited_window(until.as_ref());
        let current_window = step.window().map(|w| w.trim().to_lowercase());
        // Input to a window that waits on a dialog is dropped, and the steps
        // after it would act on a screen the caller did not foresee.
        let input = step.input_target();
        if let Some(target) = input.filter(|&target| target != 0 && !window::is_enabled(target)) {
            let (waits_on, others) = match window::owned_dialog_of(target) {
                Some(dialog) => (
                    format!(" on dialog \"{}\"", dialog.title),
                    format!(" {}", guide_to_input(&dialog, pictures)),
                ),
                None => (String::new(), window::other_windows_taking_input(target)),
            };
            if crate::delivery::attempts() > 0 {
                crate::delivery::attempt();
            }
            return stop(
                &mut lines,
                number,
                format!(
                    "{number}. {name} not run: its window waits{waits_on} and takes no input. {}{others}",
                    crate::semantic::NOT_SENT
                ),
            );
        }
        let named_wait = step.waits_for_new_window();
        let opening = (opens_window == Some(true) || named_wait).then(|| {
            let process = if named_wait {
                0
            } else {
                step.opening_target(input)
                    .map(window::process_id)
                    .unwrap_or(0)
            };
            (shown_windows().into_iter().collect(), process)
        });
        let sent_before = crate::delivery::attempts();
        let before_step = crate::delivery::mark();
        let marked = verify.as_ref().and_then(Verify::marked_window);
        let mut acted_ms = None;
        let mut matched = None;
        let mut details = serde_json::json!({"step": number, "tool": name});
        let acts = step.acts();
        let in_opened = opened::is_reference(step.window());
        let mut invoked = None;
        let mut observed_verification = None;
        // A wait or window-opening check can outlive the Snapshot. In that
        // case verification must observe the state after that boundary.
        let share_snapshot = until.is_none() && opens_window != Some(true);
        let run = || {
            step.run(
                pictures,
                wait_for_cell == Some(true),
                |outcome| {
                    matched = outcome.matched_window;
                    invoked = Some(outcome.disposition);
                    // The record holds how the action looked right after it was
                    // sent; the outcome, what was seen of it since.
                    match outcome.disposition {
                        Disposition::DeliveredVerified => crate::delivery::seen_after_all(),
                        Disposition::DeliveredUnverified => crate::delivery::observed(false),
                        _ => {}
                    }
                    for key in ["outcome", "window_wait", "waits"] {
                        if let Some(value) = outcome.data.get(key) {
                            details[key] = value.clone();
                        }
                    }
                },
                |params, result| {
                    if share_snapshot
                        && let Some(check) = verify.as_ref().filter(|check| check.observes(params))
                    {
                        // A mismatch or incomplete read falls back to the usual
                        // fresh verification and its existing timeout.
                        let mut count = None;
                        observed_verification = check
                            .check(Duration::ZERO, &mut count, Some(result))
                            .ok()
                            .map(|details| (details, count));
                    }
                },
            )
        };
        let result = if acts {
            let (result, disposition) = crate::delivery::track_part(run);
            details["disposition"] = invoked.unwrap_or(disposition).name().into();
            result
        } else {
            run()
        };
        details["action_ok"] = result.is_ok().into();
        step_results.push(details);
        let details = step_results.last_mut().unwrap();
        let mut report = match result {
            Ok(report) => report,
            Err(mut error) => {
                // The opened window may hold nothing, while the input it
                // came up for goes on in the one behind it.
                if in_opened
                    && crate::delivery::attempts() == sent_before
                    && let Ok(handle) = opened::resolve()
                    && let Some(shown) = window::titled_windows_of(window::process_id(handle))
                        .into_iter()
                        .find(|shown| shown.handle == handle)
                    && owner_behind_empty(&shown).is_some()
                {
                    error = format!("{} {error}", guide_to_input(&shown, pictures));
                }
                // The disposition reads an error as about the last action
                // only, and counts the ones before it from the record. A step
                // that failed before sending anything still leaves the earlier
                // steps' input delivered.
                if sent_before > 0 && crate::delivery::attempts() == sent_before {
                    crate::delivery::attempt();
                }
                return stop(
                    &mut lines,
                    number,
                    format!("{number}. {name} failed: {}", indent(&error)),
                );
            }
        };
        if let Some((shown_before, process)) = opening {
            // Until found: a step after this one must not act on an earlier
            // window in its place.
            opened::forget();
            // Use the exact match even when opens_window was also supplied.
            // A second search could choose an unrelated transient window.
            let new_window = if named_wait {
                matched.filter(|&handle| window::is_shown(handle))
            } else {
                wait_for_new_window(&shown_before, process, awaited.as_deref())
            };
            details["opened"] = new_window.is_some().into();
            match new_window {
                Some(new) => {
                    report.push_str(&format!(
                        "
opened window {}.",
                        describe(new)
                    ));
                    known.insert(new);
                    opened::set(new, shown_before);
                    // A window that opens is the application's answer.
                    if crate::delivery::seen_since(before_step) {
                        details["disposition"] = Disposition::DeliveredVerified.name().into();
                    }
                    let title =
                        window::window_title(windows::Win32::Foundation::HWND(new as *mut _));
                    if !named_wait
                        && let Some(key) =
                            dialog_key(window::process_id(new), window::owner_of(new), &title)
                    {
                        known_titles.insert(key);
                    }
                }
                None if named_wait => {
                    return stop(
                        &mut lines,
                        number,
                        format!(
                            "{number}. {name}: {}\n   {}. {WAS_SENT}",
                            indent(&report),
                            opened::CLOSED
                        ),
                    );
                }
                None => {
                    return stop(
                        &mut lines,
                        number,
                        format!(
                            "{number}. {name}: {}
   opens_window: no matching new window stayed visible within {} s. {WAS_SENT}",
                            indent(&report),
                            OPENS_WINDOW_TIMEOUT.as_secs()
                        ),
                    );
                }
            }
        }
        if let Some(until) = until {
            // Said apart, so that a slow step shows whether the action or the
            // wait after it took the time.
            acted_ms = Some(started.elapsed().as_millis());
            let waited = wait_for::wait_for(until);
            details["until_met"] = waited.is_ok().into();
            match waited {
                Ok(detail) => report.push_str(&format!("\nuntil: held. {detail}")),
                Err(error) => {
                    return stop(
                        &mut lines,
                        number,
                        format!(
                            "{number}. {name}: {}\n   until did not hold: {} {WAS_SENT}",
                            indent(&report),
                            indent(&error)
                        ),
                    );
                }
            }
        }
        let before_verify_ms = started.elapsed().as_millis();
        if let Some(check) = verify {
            let mut last_count = None;
            let result = check.wait(&mut last_count, observed_verification);
            details["verified"] = result.is_ok().into();
            checks.push(serde_json::json!({
                "step": number,
                "window": check.window,
                "passed": result.is_ok(),
                "find": check.find,
                "role": check.role,
                "expected_count": check.count,
                "last_complete_count": last_count,
                "title_excludes": check.title_excludes,
                "detail": match &result { Ok(text) | Err(text) => text }

            }));
            match result {
                Ok(detail) => {
                    report.push_str(&format!("\nverified: {detail}"));
                    // A marker that was there before the step and has gone is
                    // what the step did; one that never was shows nothing.
                    if marked.is_some_and(|window| check.unmarked(window))
                        && crate::delivery::seen_since(before_step)
                    {
                        details["disposition"] = Disposition::DeliveredVerified.name().into();
                    }
                }
                Err(error) => {
                    let sent = if crate::delivery::attempts() > sent_before {
                        WAS_SENT
                    } else {
                        ""
                    };
                    return stop(
                        &mut lines,
                        number,
                        format!(
                            "{number}. {name}: {}\n   verification failed for {:?}: {}. {sent}",
                            indent(&report),
                            check.window,
                            indent(&error)
                        ),
                    );
                }
            }
        }
        let elapsed = started.elapsed().as_millis();
        let timing = match acted_ms {
            Some(acted) => format!(
                "{elapsed} ms: acted in {acted} ms, then until waited {} ms",
                before_verify_ms.saturating_sub(acted)
            ),
            None => format!("{elapsed} ms"),
        };
        let line = format!("{number}. {name} ({timing}): {}", indent(&report));
        let mut opened = Vec::new();
        for shown in dialogs() {
            if waits_out_progress && crate::win32_tree::is_progress_title(&shown.title) {
                continue;
            }
            if before.contains(&(shown.pid, shown.handle))
                || known.contains(&shown.handle)
                || dialog_key(shown.pid, window::owner_of(shown.handle), &shown.title)
                    .is_some_and(|key| known_titles.contains(&key))
            {
                continue;
            }
            if awaited
                .as_ref()
                .is_some_and(|title| matches_opening(0, shown.pid, Some(title), &shown.title))
                || next_targets
                    .get(index)
                    .unwrap_or(&NextTarget::None)
                    .matches(shown.pid, &shown.title, current_window.as_deref())
            {
                known.insert(shown.handle);
            } else {
                opened.push(shown);
            }
        }
        if let Some(dialog) = opened.first() {
            let note = format!(
                "{line}\n   It brought up dialog \"{}\", which holds its window until answered. {WAS_SENT} {}",
                dialog.title,
                guide_to_input(dialog, pictures)
            );
            if number < total {
                return stop(&mut lines, number, note);
            }
            lines.push(note);
            break;
        }
        crate::deadline::step_ends(&line, pictures);
        lines.push(line);
        if pause > 0 && number < total {
            std::thread::sleep(Duration::from_millis(pause));
        }
    }
    Ok(lines.join("\n"))
}

/// A step's report, its later lines indented under the step's number.
fn indent(report: &str) -> String {
    report.trim().replace('\n', "\n   ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_shares_only_the_same_full_uia_query() {
        let verify: Verify = serde_json::from_value(serde_json::json!({
            "window": "Target", "find": "Run", "count": 1
        }))
        .unwrap();
        for (params, shares) in [
            (serde_json::json!({"window":"Target"}), true),
            (serde_json::json!({"window":"Target","summary":true}), true),
            (serde_json::json!({"window":"Target","find":"Other"}), true),
            (serde_json::json!({"window":"Other"}), false),
            (serde_json::json!({}), false),
            (
                serde_json::json!({"window":"Target","use_ui_tree":false}),
                false,
            ),
            (serde_json::json!({"window":"Target","use_dom":true}), false),
            (serde_json::json!({"window":"Target","root_id":1}), false),
            (serde_json::json!({"window":"Target","scope":"all"}), false),
        ] {
            let params: SnapshotParams = serde_json::from_value(params).unwrap();
            assert_eq!(verify.observes(&params), shares, "{params:?}");
        }
        let alone = SnapshotParams {
            window: Some("Target".into()),
            alone: true,
            ..Default::default()
        };
        assert!(!verify.observes(&alone));
    }

    #[test]
    fn an_opened_window_can_be_waited_for_to_close() {
        let steps = |condition: &str| {
            parse(serde_json::json!({"steps": [
                {"tool": "InvokeElement", "element_id": 1, "opens_window": true},
                {"tool": "WaitFor", "condition": condition, "window_name": "@opened"},
            ]}))
            .steps
        };
        assert_eq!(check_references(&steps("window_closed")), Ok(()));
        assert!(check_references(&steps("window_open")).is_err());
    }

    #[test]
    fn window_wait_gets_its_own_time_and_dialog_grace() {
        let params = parse(
            serde_json::json!({"steps":[{"tool":"InvokeElement","element_id":1,"wait_for_window":"変換結果","wait_timeout":18.0}]}),
        );
        assert!(params.waits_for_ui());
        assert_eq!(params.extra_seconds(), 18.0);
    }

    #[test]
    fn focus_hint_only_identifies_edit_controls() {
        assert!(is_edit_class("Edit"));
        assert!(is_edit_class("WindowsForms10.EDIT.app.0.123"));
        assert!(!is_edit_class("WindowsForms10.BUTTON.app.0.123"));
        assert!(!is_edit_class("FakeModalSupportForm"));
    }

    fn parse(value: serde_json::Value) -> SequenceParams {
        serde_json::from_value(value).expect("parameters parse")
    }

    #[test]
    fn existing_editor_that_becomes_modal_is_not_new() {
        let before = visible_before_step(vec![window::WindowInfo {
            handle: 11,
            pid: 3,
            title: "Editor".into(),
        }]);
        assert!(before.contains(&(3, 11)));
        assert!(!before.contains(&(3, 12)));
        assert!(!before.contains(&(4, 11)));
    }

    #[test]
    fn cell_wait_requires_a_type_step_before_any_input() {
        let params =
            parse(serde_json::json!({"steps":[{"tool":"Pause","ms":0,"wait_for_cell":true}]}));
        assert!(sequence(params).unwrap_err().contains("wait_for_cell"));
    }

    #[test]
    fn a_planned_dialog_is_not_a_stall() {
        for step in [
            serde_json::json!({"tool":"Pause","ms":0,"until":{"condition":"window_open","text":"Editor"}}),
            serde_json::json!({"tool":"Pause","ms":0,"opens_window":true}),
            serde_json::json!({"tool":"WaitFor","condition":"window_open","text":"Editor"}),
        ] {
            let params = parse(serde_json::json!({"steps":[step]}));
            assert!(params.waits_for_ui());
        }
        assert!(!parse(serde_json::json!({"steps":[{"tool":"Pause","ms":0}]})).waits_for_ui());
    }

    #[test]
    fn invalid_verification_is_rejected_before_any_step() {
        for verify in [
            serde_json::json!({"window":"Editor","find":"item"}),
            serde_json::json!({"window":"pid:0","title_excludes":"*"}),
            serde_json::json!({"window":"Editor","title_excludes":""}),
        ] {
            let params = parse(
                serde_json::json!({"steps":[{"tool":"Pause","ms":99999},{"tool":"Pause","ms":0,"verify":verify}]}),
            );
            assert!(!sequence(params).unwrap_err().contains("Pause"));
        }
        let params = parse(
            serde_json::json!({"steps":[{"tool":"Pause","ms":0,"verify":{"window":"pid:2 Editor","find":"model","role":"treeitem","count":1,"title_excludes":"*","timeout":5}}]}),
        );
        assert_eq!(params.extra_seconds(), 5.0);
        assert!(params.waits_for_ui());
        assert!(matches_opening(1, 2, Some("pid:2 editor"), "Editor"));
        assert!(!matches_opening(1, 3, Some("pid:2 editor"), "Editor"));
    }

    #[test]
    fn menu_validates_the_whole_path_before_acting() {
        for path in [
            vec![],
            vec!["File".into()],
            vec!["File".into(), " ".into()],
            vec!["File".into(); 11],
        ] {
            assert!(
                invoke_element::menu("Editor", &path)
                    .unwrap_err()
                    .contains(crate::semantic::NOT_SENT)
            );
        }
        let params = parse(
            serde_json::json!({"steps":[{"tool":"Menu","window":"Editor","path":["File","Save"]}]}),
        );
        assert_eq!(params.steps[0].step.name(), "Menu");
        assert_eq!(params.extra_seconds(), 2.0);
    }

    #[test]
    fn steps_without_opening_skip_the_extra_window_scan() {
        let pause = serde_json::json!({"tool": "Pause", "ms": 0});
        let params = parse(serde_json::json!({"steps": vec![pause; MAX_STEPS]}));
        SHOWN_WINDOW_SCANS.set(0);
        sequence(params).unwrap();
        assert_eq!(SHOWN_WINDOW_SCANS.get(), 0);
    }

    #[test]
    fn repeated_dialog_requires_same_process_and_owner() {
        let known = dialog_key(1, Some(10), "Save").unwrap();
        assert_eq!(Some(&known), dialog_key(1, Some(10), "Save").as_ref());
        assert_ne!(Some(&known), dialog_key(2, Some(10), "Save").as_ref());
        assert_ne!(Some(&known), dialog_key(1, Some(11), "Save").as_ref());
        assert_eq!(None, dialog_key(1, None, "Save"));
    }

    #[test]
    fn unrelated_notifications_cannot_satisfy_an_opening() {
        assert!(!matches_opening(1, 2, None, "Notification"));
        assert!(!matches_opening(0, 0, None, ""));
        assert!(matches_opening(1, 1, None, ""));
        assert!(!matches_opening(1, 1, Some("editor"), "Notification"));
        assert!(matches_opening(1, 2, Some("editor"), "New Editor"));
    }

    #[test]
    fn expected_title_uses_the_same_precedence_as_wait_for() {
        let until = serde_json::from_value(serde_json::json!({
            "condition":"open","window_name":"Editor","text":"other"
        }))
        .unwrap();
        assert_eq!(awaited_window(Some(&until)).as_deref(), Some("editor"));
    }

    #[test]
    fn next_target_matches_dialog_and_rejects_parent_or_unrelated_titles() {
        let wait_step: Step = serde_json::from_value(serde_json::json!({
            "tool": "WaitFor",
            "condition": "window_open",
            "text": "Slow window"
        }))
        .unwrap();
        let next = NextTarget::of(&wait_step);
        assert!(next.matches(42, "Slow window", Some("main")));
        assert!(!next.matches(42, "Error", Some("main")));

        let pid_step: Step = serde_json::from_value(serde_json::json!({
            "tool": "Snapshot",
            "window": "pid:42 Slow window"
        }))
        .unwrap();
        let pid_next = NextTarget::of(&pid_step);
        assert!(pid_next.matches(42, "Slow window", Some("main")));
        assert!(!pid_next.matches(99, "Slow window", Some("main")));

        let opened_step: Step = serde_json::from_value(serde_json::json!({
            "tool": "Snapshot",
            "window": "@opened"
        }))
        .unwrap();
        assert!(NextTarget::of(&opened_step).matches(42, "Anything", Some("main")));

        let parent_step: Step = serde_json::from_value(serde_json::json!({
            "tool": "Snapshot",
            "window": "Editor"
        }))
        .unwrap();
        assert!(!NextTarget::of(&parent_step).matches(42, "Editor - Error", Some("editor")));
    }

    #[test]
    fn steps_name_their_tool_beside_its_parameters() {
        let params = parse(serde_json::json!({
            "steps": [
                {"tool": "Click", "loc": [10, 20], "clicks": 2},
                {"tool": "Type", "loc": [10, 20], "text": "hello", "clear": true},
                {"tool": "Scroll", "loc": [10, 20], "direction": "down", "type": "vertical"},
                {"tool": "Shortcut", "shortcut": "enter"},
                {"tool": "Pause", "ms": 50}
            ],
            "pause_ms": 20
        }));
        let names: Vec<_> = params.steps.iter().map(|spec| spec.step.name()).collect();
        assert_eq!(names, ["Click", "Type", "Scroll", "Shortcut", "Pause"]);
    }

    #[test]
    fn a_step_carries_a_wait_for_what_the_next_needs() {
        let params = parse(serde_json::json!({
            "steps": [
                {"tool": "Type", "loc": [1, 1], "text": "LD", "until": {"condition": "window_open", "text": "Operand", "timeout": 2}},
                {"tool": "Snapshot", "window": "Editor", "find": "Save"}
            ]
        }));
        assert_eq!(
            awaited_window(params.steps[0].until.as_ref()).as_deref(),
            Some("operand")
        );
        assert_eq!(awaited_window(params.steps[1].until.as_ref()), None);
        assert_eq!(params.steps[1].step.name(), "Snapshot");
        // 1 gap × 2 s + 0.2 s typing + 2 s wait + the Snapshot's 2 s budget.
        assert!(
            (params.extra_seconds() - 6.2).abs() < 1e-9,
            "{}",
            params.extra_seconds()
        );
    }

    #[test]
    fn a_wait_for_text_names_no_window() {
        let until: WaitForParams = serde_json::from_value(serde_json::json!({
            "condition": "text", "text": "Saved", "window_name": "Editor"
        }))
        .expect("parses");
        assert_eq!(awaited_window(Some(&until)), None);
    }

    #[test]
    fn the_opened_window_is_named_only_after_a_step_that_opens_one() {
        let check = |steps| check_references(&parse(serde_json::json!({"steps": steps})).steps);
        let find = serde_json::json!({"tool": "InvokeElement", "find": "OK", "window": "@opened"});
        let open =
            serde_json::json!({"tool": "InvokeElement", "find": "Open", "opens_window": true});
        assert!(check(serde_json::json!([open, find])).is_ok());
        let titled =
            serde_json::json!({"tool":"InvokeElement","find":"Convert","wait_for_window":"Result"});
        assert!(check(serde_json::json!([titled, find])).is_ok());
        assert!(check(serde_json::json!([find, titled])).is_err());
        let error = check(serde_json::json!([{"tool": "Pause", "ms": 0}, find, open])).unwrap_err();
        assert!(error.starts_with("Step 2 names window @opened"), "{error}");
        assert!(error.ends_with(crate::semantic::NOT_SENT), "{error}");
        // A step that opens one names the window opened before it.
        let mut itself = find.clone();
        itself["opens_window"] = true.into();
        assert!(check(serde_json::json!([itself])).is_err());
        // Its `until` is looked at after the window has opened.
        let mut waits = open.clone();
        waits["until"] =
            serde_json::json!({"condition": "text", "text": "x", "window_name": "@opened"});
        assert!(check(serde_json::json!([waits])).is_ok());
        waits["until"]["condition"] = "window_open".into();
        assert!(check(serde_json::json!([waits])).is_err());
    }

    #[test]
    fn looking_for_a_control_of_the_opened_window_takes_its_own_time() {
        let params = parse(serde_json::json!({
            "steps": [{"tool": "Scroll", "role": "list", "window": "@opened"}]
        }));
        assert!((params.extra_seconds() - 3.0).abs() < 1e-9);
    }

    #[test]
    fn an_unknown_tool_is_refused() {
        let parsed = serde_json::from_value::<SequenceParams>(serde_json::json!({
            "steps": [{"tool": "Registry"}]
        }));
        assert!(parsed.is_err());
    }

    #[test]
    fn an_empty_sequence_is_refused() {
        let error = sequence(parse(serde_json::json!({"steps": []}))).unwrap_err();
        assert!(error.contains("empty"), "{error}");
    }

    #[test]
    fn a_failing_step_stops_the_rest_and_ends_the_report() {
        let error = sequence(parse(serde_json::json!({
            "steps": [
                {"tool": "Pause", "ms": 0},
                {"tool": "Pause", "ms": 999999},
                {"tool": "Pause", "ms": 0}
            ]
        })))
        .unwrap_err();
        let lines: Vec<_> = error.lines().collect();
        assert!(
            lines[0].starts_with("1. Pause (") && lines[0].ends_with("Paused 0 ms."),
            "{error}"
        );
        assert!(lines[1].starts_with("Stopped at step 2 of 3"), "{error}");
        assert!(lines[2].starts_with("2. Pause failed:"), "{error}");
        assert_eq!(lines.len(), 3, "{error}");
    }

    #[test]
    fn the_limit_grows_with_typing_pauses_and_waits() {
        let params = parse(serde_json::json!({
            "steps": [
                {"tool": "Type", "loc": [1, 1], "text": "0123456789"},
                {"tool": "Pause", "ms": 500},
                {"tool": "WaitFor", "condition": "text", "text": "x", "timeout": 3}
            ],
            "pause_ms": 1000
        }));
        // 2 gaps × (1 s pause + 2 s per action) + 1 s typing + 0.5 s + 3 s.
        assert!((params.extra_seconds() - 10.5).abs() < 1e-9);
    }
}
