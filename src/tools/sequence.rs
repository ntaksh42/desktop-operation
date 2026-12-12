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

use crate::semantic::WAS_SENT;
use crate::tools::click::{self, ClickParams};
use crate::tools::invoke_element::{self, InvokeElementParams};
use crate::tools::move_mouse::{self, MoveParams};
use crate::tools::opened;
use crate::tools::screenshot::{self, ScreenshotParams};
use crate::tools::scroll::{self, ScrollParams};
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

/// A picture a Screenshot step took, and its media type.
pub type Picture = (Vec<u8>, &'static str);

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
            Self::Click(params) => at(&params.loc, params.label),
            Self::Type(params) => at(&params.loc, params.label),
            Self::Scroll(params) => at(&params.loc, params.label),
            Self::Move(params) => at(&params.loc, params.label),
            Self::Shortcut(_) | Self::Keys { .. } => Some(window::foreground_handle()),
            _ => None,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Click(_) => "Click",
            Self::Type(_) => "Type",
            Self::Scroll(_) => "Scroll",
            Self::Move(_) => "Move",
            Self::Shortcut(_) => "Shortcut",
            Self::InvokeElement(_) => "InvokeElement",
            Self::WaitFor(_) => "WaitFor",
            Self::Snapshot(_) => "Snapshot",
            Self::Screenshot(_) => "Screenshot",
            Self::Keys { .. } => "Keys",
            Self::Pause { .. } => "Pause",
        }
    }

    /// The window the step names, for the tools that take one.
    fn window(&self) -> Option<&str> {
        match self {
            Self::Type(params) => params.named_target.window.as_deref(),
            Self::Scroll(params) => params.named_target.window.as_deref(),
            Self::InvokeElement(params) => params.window.as_deref(),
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
            Self::WaitFor(params) => params.timeout.unwrap_or(10.0),
            Self::Snapshot(params) => snapshot::scan_budget_ms(params) as f64 / 1000.0,
            // Capturing and encoding a large window takes about a second.
            Self::Screenshot(_) => 2.0,
            Self::InvokeElement(params)
                if params.wait_for.is_some() || params.wait_for_gone.is_some() =>
            {
                params.wait_timeout.unwrap_or(10.0)
            }
            _ => 0.0,
        }
    }

    /// Runs the step. A picture it takes goes to `pictures`.
    fn run(self, pictures: &mut Vec<Picture>) -> Result<String, String> {
        match self {
            Self::Click(params) => click::click(params),
            Self::Type(params) => typing::type_text(params),
            Self::Scroll(params) => scroll::scroll(params),
            Self::Move(params) => move_mouse::move_mouse(params),
            Self::Shortcut(params) => shortcut::shortcut(params),
            Self::InvokeElement(params) => invoke_element::invoke_element(params),
            Self::WaitFor(params) => wait_for::wait_for(params),
            Self::Snapshot(params) => {
                snapshot::validate_params(&params)?;
                snapshot::snapshot(&params).map(|output| output.text)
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
                crate::input_sim::type_text_char_by_char(
                    &text,
                    KEYS_INTERVAL,
                    crate::input_sim::input_settle_delay(),
                )?;
                Ok(format!(
                    "Typed {} characters into the focused window.",
                    text.chars().count()
                ))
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
    /// Waits after the step until a window that was not there before it is
    /// shown, titled or not: the input box, drop-down or dialog the step
    /// opens, so the next step does not type before it is there. Defaults to
    /// false. The batch stops when none comes within 3 s, and a dialog it
    /// waited for does not stop the batch. Later steps pass `@opened` as
    /// `window` to act on it without its title; their find and role wait up to
    /// 3 s for a control that is not there yet.
    pub opens_window: Option<bool>,
}

impl StepSpec {
    fn extra_seconds(&self) -> f64 {
        let opens = if self.opens_window == Some(true) {
            OPENS_WINDOW_TIMEOUT.as_secs_f64()
        } else {
            0.0
        };
        let control = if opened::is_reference(self.step.window()) {
            opened::CONTROL_TIMEOUT.as_secs_f64()
        } else {
            0.0
        };
        opens
            + control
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
        opens |= spec.opens_window == Some(true);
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
        if named && !here || awaited && !opens {
            return Err(format!(
                "Step {} names window {}, but no step before it has opens_window=true. {}",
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
        .then(|| until.text.as_ref().map(|text| text.trim().to_lowercase()))
        .flatten()
}

/// Parameters for the `Sequence` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SequenceParams {
    /// Steps run in order, each `{"tool": "<name>", ...that tool's parameters,
    /// "until": {...}?}`. Tools: Click, Type, Scroll, Move, Shortcut,
    /// InvokeElement, WaitFor, Snapshot, Screenshot, Keys and Pause (`{"tool": "Pause", "ms":
    /// 200}`). At most 100 steps.
    pub steps: Vec<StepSpec>,
    /// Milliseconds to wait after each step but the last, for applications
    /// that need a moment between inputs. Defaults to 0, at most 10000.
    /// Prefer `until`, which waits only as long as needed.
    pub pause_ms: Option<u64>,
}

impl SequenceParams {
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

/// Every shown top-level window, titled or not, big enough to type into.
fn shown_windows() -> Vec<isize> {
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

/// A window that came up, and whether it is the step's doing: in front, or of
/// the application the step went to.
struct NewWindow {
    handle: isize,
    expected: bool,
}

/// Waits for a shown window that is not in `before`: one in front, or one of
/// the application the step went to. That is the one of `acted`, the window
/// the step acted on, when it named one; otherwise `process`, or the
/// application now in front. A window of another application, such as a
/// notification that happened to come up, is taken only when none of those
/// came in time.
fn wait_for_new_window(before: &HashSet<isize>, acted: u32, process: u32) -> Option<NewWindow> {
    let expected = |handle| NewWindow {
        handle,
        expected: true,
    };
    let deadline = Instant::now() + OPENS_WINDOW_TIMEOUT;
    loop {
        let new: Vec<isize> = shown_windows()
            .into_iter()
            .filter(|handle| !before.contains(handle))
            .collect();
        let front = window::foreground_handle();
        if new.contains(&front) {
            return Some(expected(settle(front, before, deadline)));
        }
        // A click brings its window in front, so the application in front
        // now is the one the step went to as well.
        let in_front = window::process_id(front);
        if let Some(&own) = new.iter().find(|&&handle| {
            let owner = window::process_id(handle);
            owner != 0
                && if acted != 0 {
                    owner == acted
                } else {
                    owner == process || owner == in_front
                }
        }) {
            return Some(expected(own));
        }
        if Instant::now() >= deadline {
            return new.first().map(|&handle| NewWindow {
                handle,
                expected: false,
            });
        }
        std::thread::sleep(OPENS_WINDOW_POLL);
    }
}

/// How long the window in front must stay the same before a step that
/// opened it counts as done: an application can open one box and replace it
/// with the next as it takes the input.
const SETTLE: Duration = Duration::from_millis(120);

/// Waits until the window in front has stayed the same for [`SETTLE`], from
/// `front`, and gives the last one that is not in `before`: in background mode
/// the window the person was using comes back to the front.
fn settle(mut front: isize, before: &HashSet<isize>, deadline: Instant) -> isize {
    let mut opened = front;
    let mut since = Instant::now();
    while since.elapsed() < SETTLE && Instant::now() < deadline {
        std::thread::sleep(OPENS_WINDOW_POLL);
        let now = window::foreground_handle();
        if now != front {
            front = now;
            since = Instant::now();
            if !before.contains(&now) && window::is_shown(now) {
                opened = now;
            }
        }
    }
    opened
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
    pictures: &mut Vec<Picture>,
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
    check_references(&params.steps)?;
    let _batch = opened::Batch::begin();
    let mut lines = Vec::with_capacity(total + 1);
    // Windows a step waited for. An application can hide and show the same
    // input box again for each entry, and one the caller expected is no
    // dialog to stop at.
    let mut known: HashSet<isize> = HashSet::new();
    // Their titles: an application may open a new window of the same kind
    // for each entry.
    let mut known_titles: HashSet<String> = HashSet::new();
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
    for (index, spec) in params.steps.into_iter().enumerate() {
        let number = index + 1;
        let name = spec.step.name();
        let before: HashSet<isize> = dialogs().into_iter().map(|shown| shown.handle).collect();
        let started = Instant::now();
        let shown_before: HashSet<isize> = shown_windows().into_iter().collect();
        // The application the step goes to, unless it names a window: the one
        // in front, for input.
        crate::badge::take_target();
        let process = window::process_id(window::foreground_handle());
        let StepSpec {
            step,
            until,
            opens_window,
        } = spec;
        let awaited = awaited_window(until.as_ref());
        // Input to a window that waits on a dialog is dropped, and the steps
        // after it would act on a screen the caller did not foresee.
        if let Some(target) = step
            .input_target()
            .filter(|&target| target != 0 && !window::is_enabled(target))
        {
            let waits_on = window::owned_dialog_of(target)
                .map(|dialog| format!(" on dialog \"{}\"", dialog.title))
                .unwrap_or_default();
            if crate::delivery::attempts() > 0 {
                crate::delivery::attempt();
            }
            return stop(
                &mut lines,
                number,
                format!(
                    "{number}. {name} not run: its window waits{waits_on} and takes no input. Answer or close it first. {}",
                    crate::semantic::NOT_SENT
                ),
            );
        }
        let sent_before = crate::delivery::attempts();
        let mut acted_ms = None;
        let mut report = match step.run(pictures) {
            Ok(report) => report,
            Err(error) => {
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
        if opens_window == Some(true) {
            // Until found: a step after this one must not act on an earlier
            // window in its place.
            opened::forget();
            let acted = match crate::badge::take_target() {
                0 => 0,
                target => window::process_id(target),
            };
            match wait_for_new_window(&shown_before, acted, process) {
                Some(NewWindow {
                    handle: new,
                    expected,
                }) => {
                    if expected {
                        opened::set(new, shown_before);
                    }
                    crate::deadline::expect_dialog(new);
                    report.push_str(&format!(
                        "
opened window {}.",
                        describe(new)
                    ));
                    known.insert(new);
                    let title =
                        window::window_title(windows::Win32::Foundation::HWND(new as *mut _));
                    if !title.is_empty() {
                        known_titles.insert(title);
                    }
                }
                None => {
                    return stop(
                        &mut lines,
                        number,
                        format!(
                            "{number}. {name}: {}
   opens_window: no new window was shown within {} s. {WAS_SENT}",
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
            match wait_for::wait_for(until) {
                Ok(_) => report.push_str("\nuntil: held."),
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
        let elapsed = started.elapsed().as_millis();
        let timing = match acted_ms {
            Some(acted) => format!(
                "{elapsed} ms: acted in {acted} ms, then until waited {} ms",
                elapsed.saturating_sub(acted)
            ),
            None => format!("{elapsed} ms"),
        };
        let line = format!("{number}. {name} ({timing}): {}", indent(&report));
        let mut opened = Vec::new();
        for shown in dialogs() {
            if before.contains(&shown.handle)
                || known.contains(&shown.handle)
                || known_titles.contains(&shown.title)
            {
                continue;
            }
            if awaited
                .as_ref()
                .is_some_and(|title| shown.title.to_lowercase().contains(title))
            {
                known.insert(shown.handle);
            } else {
                opened.push(shown);
            }
        }
        if let Some(dialog) = opened.first() {
            let note = format!(
                "{line}\n   It brought up dialog \"{}\", which holds its window until answered. Snapshot it with window=\"{}\". {WAS_SENT}",
                dialog.title, dialog.title
            );
            if number < total {
                return stop(&mut lines, number, note);
            }
            lines.push(note);
            break;
        }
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

    fn parse(value: serde_json::Value) -> SequenceParams {
        serde_json::from_value(value).expect("parameters parse")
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
