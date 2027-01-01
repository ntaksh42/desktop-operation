//! `Type` tool: types text at coordinates or a UI element label.
//!
//! Named `typing` (not `type`) because `type` is a Rust keyword.

use std::time::Duration;

use rmcp::schemars;
use serde::Deserialize;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_END, VK_HOME, VK_RETURN,
};

use crate::input_sim::{self, MouseButton};
use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::semantic::{self, PointTarget, WrittenValue};
use crate::tools::invoke_element::NamedTarget;
use crate::tools::support::{
    bring_forward, brought_note, describe_node, resolve_node_required, resolve_point_required,
};
use crate::window;

/// Strings at least this long, with no control characters, are typed via a
/// clipboard paste instead of per-character `SendInput` calls — bypasses the
/// keyboard event queue, which can drop keystrokes under load for long text.
///
/// Measured in UTF-8 bytes rather than characters. Counting characters made
/// the threshold miss non-Latin text: 19 Japanese characters fell under it and
/// went out one `SendInput` at a time at `TYPE_INTERVAL` each, ~760ms for a
/// string a paste delivers at once. Bytes put CJK text (3 bytes per character)
/// on the paste path at around 7 characters, which is where the per-character
/// route stops being the cheaper option.
const LONG_TEXT_PASTE_THRESHOLD: usize = 20;

/// Whether `text` should go out as a clipboard paste rather than character by
/// character.
///
/// Newlines and tabs are sent as Enter/Tab key taps so form navigation still
/// works, which a paste cannot reproduce — those keep the per-character route.
/// Braces do not: `{` and `}` need escaping in `SendKeys`-style APIs, but this
/// code uses `KEYEVENTF_UNICODE` and `Ctrl+V`, where they are ordinary
/// characters. Excluding them only pushed JSON and code onto the slow path.
fn should_paste(text: &str) -> bool {
    text.len() >= LONG_TEXT_PASTE_THRESHOLD && !text.contains(['\n', '\t', '\r'])
}

use crate::tools::cells;

const KEY_WAIT: Duration = Duration::from_millis(50);
/// Gap between characters on the per-character route. `KEYEVENTF_UNICODE`
/// events queue in order and nothing is lost by sending them close together;
/// the old 40ms cost ~450ms on an 11-character string.
const TYPE_INTERVAL: Duration = Duration::from_millis(5);
const PASTE_SETTLE_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CaretPosition {
    Start,
    Idle,
    End,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeParams {
    /// The text to type.
    pub text: String,
    /// Target coordinates `[x, y]`.
    pub loc: Option<ListOrString<i32>>,
    /// UI element id from a retained Snapshot.
    pub label: Option<i64>,
    #[serde(flatten)]
    pub named_target: NamedTarget,
    /// Clear existing text (Ctrl+A, Backspace) before typing. Defaults to
    /// false.
    pub clear: Option<BoolOrString>,
    /// Where to place the caret before typing: `start`, `idle` (default), or
    /// `end`.
    pub caret_position: Option<CaretPosition>,
    /// Press Enter after typing. Defaults to false.
    pub press_enter: Option<BoolOrString>,
    /// In background combo selection, also report newly visible text in the same window.
    pub report_text: Option<bool>,
}

/// Types `text` at the resolved location and returns the confirmation
/// message.
pub fn type_text(mut params: TypeParams) -> Result<String, String> {
    params.label = params
        .named_target
        .resolve_label(params.loc.is_some(), params.label)?;
    if crate::background::reason().is_some() {
        return type_in_background(params);
    }
    let focused = if params.loc.is_none() && params.label.is_none() {
        Some(keyboard_focus()?)
    } else {
        None
    };
    // Tell the human the desktop is being driven; concurrent manual input
    // steals focus and breaks the capture path.
    let brought = bring_forward(params.loc.as_ref(), params.label)?;
    let _overlay = crate::overlay::InputOverlay::show();
    if let Some((field, place)) = focused {
        let note = type_into_focused(
            field,
            &params.text,
            params.caret_position.unwrap_or(CaretPosition::Idle),
            opt_bool(&params.clear, false)?,
            opt_bool(&params.press_enter, false)?,
        )?;
        let note = note.map(|note| format!("\n{note}")).unwrap_or_default();
        return Ok(format!(
            "Typed {} into what had the keyboard focus, {place}.{note}",
            params.text
        ));
    }
    let (x, y) = resolve_point_required(params.loc, params.label)?;
    if let Some(window) = params.named_target.window.as_deref()
        && params.label.is_none()
    {
        crate::tools::click::window_containing(window, x, y)?;
    }
    let clear = opt_bool(&params.clear, false)?;
    let press_enter = opt_bool(&params.press_enter, false)?;
    let caret_position = params.caret_position.unwrap_or(CaretPosition::Idle);

    let note = type_at_report(x, y, &params.text, caret_position, clear, press_enter)?;
    let note = note.map(|note| format!("\n{note}")).unwrap_or_default();
    let front = brought_note(brought);
    Ok(format!("Typed {} at ({x},{y}).{front}{note}", params.text))
}

/// The control that has the keyboard focus and where it is, for text typed
/// without a target. Only in the application last looked at: the window in
/// front can be another one the person went to since.
fn keyboard_focus() -> Result<(Option<windows::Win32::Foundation::HWND>, String), String> {
    let front = window::root_window(window::foreground_handle());
    if front == 0 {
        return Err(format!(
            "No window has the keyboard; pass loc, label or find. {}",
            semantic::NOT_SENT
        ));
    }
    if let Some(looked_at) = crate::state::latest_target()
        && window::exists(looked_at)
        && window::process_id(looked_at) != window::process_id(front)
    {
        return Err(format!(
            "Without a target the text goes to what has the keyboard focus, and that is in {:?}, \
             not in {:?}, the window of the latest Snapshot. Pass loc, label or find. {}",
            window::shown_name(front),
            window::shown_name(looked_at),
            semantic::NOT_SENT
        ));
    }
    let front_window = windows::Win32::Foundation::HWND(front as *mut _);
    let field = crate::native::thread_focus(front_window);
    let place = field
        .and_then(|field| {
            let (x, y, width, height) = window::get_window_rect(field.0 as isize)?;
            Some(format!(
                "a {} at ({x},{y}), {width}x{height}, in {:?}",
                crate::win32_tree::class_name(field),
                window::shown_name(front)
            ))
        })
        .unwrap_or_else(|| format!("in {:?}", window::shown_name(front)));
    Ok((field, place))
}

pub(super) const CELL_TIMEOUT: Duration = Duration::from_secs(4);

/// A grid may still be creating its temporary editor after the last key
/// was queued. Never send Enter to a different window, or retry the text.
pub(super) fn type_cell(mut params: TypeParams) -> Result<String, String> {
    use crate::{native, win32_tree};

    let (x, y) = resolve_point_required(params.loc.clone(), None)?;
    let root = window::root_window_at(x, y).ok_or("No grid window at loc")?;
    let grid = native::window_at(root, x, y)?;
    let expected = params.text.clone();
    params.press_enter = None;
    let report = type_text(params)?;
    let focused = || {
        if window::foreground_handle() != root
            || crate::deadline::current().is_some_and(|call| call.is_abandoned())
        {
            return Err(
                "Cell input interrupted; check the row before continuing. Text was sent."
                    .to_string(),
            );
        }
        Ok(native::thread_focus(grid))
    };
    let start = std::time::Instant::now();
    let (editor, readable) = loop {
        if let Some(h) = focused()?
            && h != grid
            && native::is_within(h, grid)
            && window::get_window_rect(h.0 as isize)
                .is_some_and(|(l, t, w, h)| x >= l && x < l + w && y >= t && y < t + h)
        {
            let class = win32_tree::class_name(h);
            let readable = class.eq_ignore_ascii_case("edit")
                || class.starts_with("WindowsForms10.EDIT.")
                || class.starts_with("WindowsForms10.Edit.");
            if !readable || win32_tree::window_text(h).as_deref() == Some(expected.as_str()) {
                break (h, readable);
            }
        }
        if start.elapsed() >= CELL_TIMEOUT {
            return Err("Cell editor or expected text not observed. Text was sent; Enter was withheld. Check the row.".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if focused()? != Some(editor) {
        return Err("Cell editor lost focus after typing. Enter was withheld.".into());
    }
    input_sim::key_tap(VK_RETURN.0, KEY_WAIT)?;
    let start = std::time::Instant::now();
    while focused()? != Some(grid) {
        if start.elapsed() >= CELL_TIMEOUT {
            return Err("Enter was sent but focus did not return to the grid. Check the row before continuing.".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let check = if readable {
        "Editor text matched."
    } else {
        "Custom editor text unavailable."
    };
    Ok(format!(
        "{report} {check} Focus returned to the grid after Enter. Check the rendered row."
    ))
}

/// Background-mode `Type`: sets the field's value through UI Automation
/// instead of clicking and sending keys. A field UI Automation cannot write,
/// such as a cell of a grid drawn by the application, gets a posted click and
/// posted characters at `loc` instead; Enter is always posted.
fn type_in_background(params: TypeParams) -> Result<String, String> {
    let press_enter = opt_bool(&params.press_enter, false)?;
    let clear = opt_bool(&params.clear, false)?;
    let edit = background_edit(clear, params.caret_position.unwrap_or(CaretPosition::Idle));
    let mut baseline = None;
    let mut enter_target = None;
    let mut watch = None;
    let explicit_point = (params.loc.is_some() && params.label.is_none())
        .then(|| resolve_point_required(params.loc.clone(), None))
        .transpose()?;
    let target_window = match explicit_point {
        Some((x, y)) => {
            crate::tools::click::window_for_point(params.named_target.window.as_deref(), x, y)?
        }
        None => None,
    };
    let resolved = match (
        params.named_target.window.is_some(),
        explicit_point,
        target_window,
    ) {
        (true, Some((x, y)), Some(host)) => {
            semantic::node_in_window_at(x, y, host, PointTarget::Text)
        }
        _ => resolve_node_required(params.loc.clone(), params.label, PointTarget::Text),
    };
    let written = resolved.and_then(|node| {
        // Found before anything is written: a field filled in with no
        // Enter after it is neither what was asked nor what was there.
        if press_enter {
            enter_target = Some(enter_window(&node, params.loc.clone(), params.label)?);
        }
        if params.report_text == Some(true) && node.control_type == "combobox" && !press_enter {
            baseline = Some(super::invoke_element::combo_text(window::root_window(
                node.owner_handle,
            )));
        }
        watch = Some(semantic::OpenedWindows::since_now(window::root_window(
            node.owner_handle,
        )));
        set_value_report(&node, &params.text, edit).map(|value| (node, value))
    });
    match written {
        Ok((node, value)) => {
            if !press_enter {
                let mut message = format!(
                    "Typed into {} (background mode). {value}{}",
                    describe_node(&node),
                    what_is_not_known(&node, &params.text)
                );
                // With a dialog up, what the window behind it shows is not
                // what comes next.
                if let Some(answer) = watch
                    .as_ref()
                    .and_then(super::invoke_element::describe_answer)
                {
                    message.push_str(&answer);
                } else if let Some(before) = baseline {
                    let after =
                        super::invoke_element::combo_text(window::root_window(node.owner_handle));
                    message.push_str(&super::invoke_element::combo_change(before, after));
                }
                return Ok(message);
            }
            enter_target
                .ok_or_else(|| {
                    format!(
                        "The window to send it to is not known. {}",
                        semantic::NOT_SENT
                    )
                })
                .and_then(posted_enter)
                .map_err(|error| {
                    format!("The text was set ({value}), but Enter was not sent: {error}")
                })?;
            // An editor that closes on Enter either hands its text to the
            // application or drops it; the window still showing the text
            // tells which.
            let owner = crate::window::root_window(node.owner_handle);
            if !params.text.trim().is_empty() && window_shows(owner, &params.text) == Some(false) {
                return Ok(format!(
                    "Typed into {} and posted Enter (background mode), but the window no \
                     longer shows {}: the application dropped the text. It takes it only \
                     from a real Enter; ask the user before passing headed=true.",
                    describe_node(&node),
                    quoted(&params.text).0
                ));
            }
            let answer = watch
                .as_ref()
                .and_then(super::invoke_element::describe_answer);
            return Ok(format!(
                "Typed into {} and posted Enter (background mode). {value} {}",
                describe_node(&node),
                answer.unwrap_or_else(|| {
                    "What Enter did was not read back: an application can ignore a posted Enter, \
                     so look before relying on it."
                        .to_string()
                })
            ));
        }
        // Only where UI Automation had no way to write: an error that may
        // have reached the application, or that refuses on purpose (a
        // read-only or password field), stands.
        Err(error)
            if params.loc.is_none()
                || !(semantic::has_no_uia_route(&error)
                    || (target_window.is_some() && semantic::is_nothing_recorded(&error))) =>
        {
            return Err(error);
        }
        Err(_) => {}
    }
    if clear {
        return Err(format!(
            "UI Automation cannot write this field, and clear is not available when \
             typing by posted messages. Type without clear, or pass headed=true. {}",
            semantic::NOT_SENT
        ));
    }
    let point = resolve_point_required(params.loc, params.label)?;
    posted_keys(target_window, point, &params.text, press_enter)?;
    let enter = if press_enter { " and Enter" } else { "" };
    Ok(format!(
        "Clicked ({},{}) and typed {}{enter} by posting messages, without the mouse or \
         keyboard (background mode); the text went where that click put the caret. \
         Look before repeating it.",
        point.0,
        point.1,
        quoted(&params.text).0
    ))
}

/// What reading a field back leaves open: many applications check or apply
/// what a field holds only once it is left or Enter is pressed, and refuse a
/// number out of range only then. Empty for fields that apply at once.
fn what_is_not_known(node: &crate::state::ElementNode, text: &str) -> String {
    if !matches!(node.control_type.as_str(), "edit" | "spinner") {
        return String::new();
    }
    let control = semantic::edit_control(node);
    if control.is_some_and(crate::native::Control::is_multi_line) {
        return String::new();
    }
    let mut note = " Only the field's text was read back: the application may check or apply it \
                    later, when the field is left or Enter is pressed."
        .to_string();
    if let Some((minimum, maximum)) = control.and_then(|control| control.number_range()) {
        note += &format!(" Its up and down buttons go from {minimum} to {maximum}");
        let outside = text
            .trim()
            .parse::<f64>()
            .is_ok_and(|number| !(f64::from(minimum)..=f64::from(maximum)).contains(&number));
        note += if outside {
            ", which the number typed is outside of."
        } else {
            "."
        };
    }
    note
}

/// Focuses what is at the screen point by a posted click, then posts `text`
/// and, when `enter`, the Enter key to it. Nothing is typed when the click
/// left the keyboard focus elsewhere, such as in another field of the window.
pub(crate) fn posted_keys(
    window: Option<isize>,
    (x, y): (i32, i32),
    text: &str,
    enter: bool,
) -> Result<(), String> {
    use crate::native::{PostedButton, host_at, is_within, post_click, post_typing, thread_focus};
    let host = window
        .or_else(|| host_at(x, y))
        .ok_or_else(|| format!("No window is at ({x},{y}). {}", semantic::NOT_SENT))?;
    crate::badge::set_target(host);
    crate::delivery::attempt_instead();
    let target = post_click(host, x, y, PostedButton::Left)?;
    // The click has to move the focus before the characters arrive; some
    // controls open their editor on it. The focus has to be where the click
    // went: a control that places its editor by where the real mouse is, not
    // by the click it was sent, opens it on another cell.
    let at_point = |window: windows::Win32::Foundation::HWND| {
        let rect = crate::win32_tree::rect_of(window);
        (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
    };
    let mut focus = None;
    crate::semantic::poll_until(Duration::from_millis(500), || {
        focus = thread_focus(target)
            .filter(|&focus| is_within(focus, target))
            .filter(|&focus| {
                at_point(focus)
                    || unsafe { windows::Win32::UI::WindowsAndMessaging::GetParent(focus) }
                        .is_ok_and(|parent| parent != target && at_point(parent))
            });
        focus.is_some()
    });
    let Some(focus) = focus else {
        crate::delivery::observed(false);
        return Err(format!(
            "The click at ({x},{y}) was posted, but the keyboard focus did not move into the \
             control there, so no text was typed. {}",
            crate::semantic::MAYBE_SENT
        ));
    };
    post_typing(focus, text, enter)
        .map_err(|error| error.replace(semantic::NOT_SENT, crate::semantic::MAYBE_SENT))?;
    std::thread::sleep(input_sim::input_settle_delay());
    crate::delivery::observed(false);
    Ok(())
}

/// Whether the window `owner` shows `text` as the name or value of any of
/// its elements, or `None` when it could not be read.
fn window_shows(owner: isize, text: &str) -> Option<bool> {
    let read = crate::tools::snapshot::capture_window_with_ids(owner).ok()?;
    let text = text.trim();
    let shows = read
        .interactive_nodes
        .iter()
        .chain(&read.informative_nodes)
        .chain(&read.scrollable_nodes)
        .any(|node| node.name.contains(text) || node.value.contains(text))
        || read
            .value_text
            .iter()
            .any(|(_, value)| value.contains(text));
    Some(shows)
}

/// The window that gets the Enter after the text of `node` was set: the one
/// at `loc`, or the one holding the element, also while others cover it.
fn enter_window(
    node: &crate::state::ElementNode,
    loc: Option<ListOrString<i32>>,
    label: Option<i64>,
) -> Result<windows::Win32::Foundation::HWND, String> {
    let find = || {
        if label.is_none() {
            let (x, y) = resolve_point_required(loc, None)?;
            let host =
                crate::native::host_at(x, y).ok_or_else(|| format!("No window is at ({x},{y})"))?;
            return crate::native::window_at(host, x, y);
        }
        if window::is_minimized(window::root_window(node.owner_handle)) {
            return Err("Its window is minimized, so it takes no key".to_string());
        }
        let (x, y) = semantic::live_center(node)
            .map_or_else(|| crate::tools::support::validate_element_point(node), Ok)?;
        crate::native::window_at(node.owner_handle, x, y)
    };
    find().map_err(|error| {
        let error = error.trim_end_matches(semantic::NOT_SENT).trim_end();
        format!(
            "Where to send Enter could not be told, so the text was not written either: {}. {}",
            error.trim_end_matches('.'),
            semantic::NOT_SENT
        )
    })
}

/// Posts Enter to the control `target`, after its text was set.
fn posted_enter(target: windows::Win32::Foundation::HWND) -> Result<(), String> {
    crate::delivery::attempt();
    crate::native::post_typing(target, "", true)?;
    std::thread::sleep(input_sim::input_settle_delay());
    // Only the text was read back, not what the key did.
    crate::delivery::observed(false);
    Ok(())
}

/// How background mode applies `clear` and `caret_position`: there is no caret
/// to place, so `idle` appends like `end`.
pub(crate) fn background_edit(clear: bool, caret: CaretPosition) -> crate::semantic::ValueEdit {
    use crate::semantic::ValueEdit;
    match (clear, caret) {
        (true, _) => ValueEdit::Replace,
        (false, CaretPosition::Start) => ValueEdit::Prepend,
        (false, _) => ValueEdit::Append,
    }
}

/// Most characters of a field's text quoted in an answer.
const SHOWN_CHARS: usize = 120;

/// `value` quoted as a Snapshot prints it, cut to [`SHOWN_CHARS`], and what was
/// cut off said so that a shortened quote is not taken for the whole text.
fn quoted(value: &str) -> (String, String) {
    let total = value.chars().count();
    let start: String = value.chars().take(SHOWN_CHARS).collect();
    let shown = super::snapshot::one_line(&start);
    let mut notes = Vec::new();
    if total > SHOWN_CHARS {
        notes.push(format!(
            "shortened here: the first {SHOWN_CHARS} of {total} characters; all {total} were \
             read back"
        ));
    }
    if shown != start {
        notes.push("␍, ␊ and ␉ stand for line breaks and tabs".to_string());
    }
    (
        format!("\"{shown}\"{}", if total > SHOWN_CHARS { "…" } else { "" }),
        if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        },
    )
}

/// Sets the value and describes what the field holds afterwards.
pub(crate) fn set_value_report(
    node: &crate::state::ElementNode,
    text: &str,
    edit: crate::semantic::ValueEdit,
) -> Result<String, String> {
    let written = semantic::set_value(node, text, edit)?;
    crate::delivery::observed(matches!(written, WrittenValue::Confirmed(_)));
    Ok(match written {
        WrittenValue::Confirmed(value) => {
            let (value, rest) = quoted(&value);
            format!("Field now holds {value}{rest}.")
        }
        WrittenValue::Different(value) => {
            let (value, rest) = quoted(&value);
            format!(
                "Input warning: the field reports {value}{rest}, which is not the text that was \
                 set."
            )
        }
        WrittenValue::Hidden => {
            "It is a password field, so the result was not read back.".to_string()
        }
    })
}

/// Core typing sequence shared by the `Type` tool and `MultiEdit`: focus via
/// click, position the caret, optionally clear, then send `text`.
pub fn type_at(
    x: i32,
    y: i32,
    text: &str,
    caret_position: CaretPosition,
    clear: bool,
    press_enter: bool,
) -> Result<(), String> {
    type_at_report(x, y, text, caret_position, clear, press_enter).map(|_| ())
}

pub(crate) fn type_at_report(
    x: i32,
    y: i32,
    text: &str,
    caret_position: CaretPosition,
    clear: bool,
    press_enter: bool,
) -> Result<Option<String>, String> {
    let host = window::root_window_at(x, y);
    let field = host.and_then(|host| crate::native::window_at(host, x, y).ok());
    click_to_focus(x, y)?;
    type_into_focused(field, text, caret_position, clear, press_enter)
}

/// [`type_at_report`] once `field` has the keyboard focus.
fn type_into_focused(
    field: Option<windows::Win32::Foundation::HWND>,
    text: &str,
    caret_position: CaretPosition,
    clear: bool,
    press_enter: bool,
) -> Result<Option<String>, String> {
    match caret_position {
        CaretPosition::Start => input_sim::key_tap(VK_HOME.0, KEY_WAIT)?,
        CaretPosition::End => input_sim::key_tap(VK_END.0, KEY_WAIT)?,
        CaretPosition::Idle => {}
    }

    if clear {
        clear_focused_text()?;
    }

    let outcome = if should_paste(text) {
        paste_text(text)?
    } else {
        PasteOutcome::NotLanded
    };
    let warning = match outcome {
        PasteOutcome::Landed => None,
        PasteOutcome::NotLanded => {
            return cells::type_entries(field, text, press_enter, TYPE_INTERVAL, KEY_WAIT);
        }
        PasteOutcome::Partial => {
            return Err(
                "Paste was only partially confirmed; text was not resent to avoid duplication."
                    .to_string(),
            );
        }
        PasteOutcome::Unverified => Some(
            "Input warning: paste delivery could not be verified; text was not resent.".to_string(),
        ),
    };

    if press_enter {
        input_sim::key_tap(VK_RETURN.0, KEY_WAIT)?;
    }
    Ok(warning)
}

/// How long the clicked window may take to become the active one.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(1);

/// Clicks the field and makes sure the keys will reach the window that was
/// clicked.
///
/// A floating button of another program can lie over the field. It takes the
/// click without becoming active, and the text would go to whatever was active
/// before.
fn click_to_focus(x: i32, y: i32) -> Result<(), String> {
    let clicked = window::root_window_at(x, y);
    let before = window::foreground_handle();
    input_sim::separate_from_last_click(x, y);
    input_sim::click_once(x, y, MouseButton::Left, input_sim::input_settle_delay())?;
    let Some(clicked) = clicked else {
        return Ok(());
    };
    let deadline = std::time::Instant::now() + ACTIVATION_TIMEOUT;
    // Another window becoming active is an answer to the click: the taskbar's
    // search box opens the search window.
    while window::foreground_handle() == before && !window::has_keyboard(clicked) {
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "The window at ({x},{y}) took the click but not the keyboard, so no text was \
                 typed. Another program's window may cover the field; call Snapshot and use the \
                 field's id."
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Empties the focused control before new text is typed into it.
///
/// Prefers the UIA `ValuePattern`, which asks the provider to set an empty
/// value. The keyboard route below only works when the control implements
/// select-all itself: a bare Win32 `EDIT` does not, so Ctrl+A selects nothing
/// and the Backspace removes one character, splicing the new text onto the
/// remains of the old. The chord stays as the fallback for controls that
/// expose no writable `ValuePattern`.
fn clear_focused_text() -> Result<(), String> {
    if crate::uia::clear_focused_element_value()? {
        return Ok(());
    }
    input_sim::chord(&[VK_CONTROL.0, b'A' as u16], KEY_WAIT)?;
    input_sim::key_tap(VK_BACK.0, KEY_WAIT)?;
    Ok(())
}

/// How long to keep checking for the pasted text to appear before giving up
/// and letting the caller type it instead.
const PASTE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(400);
const PASTE_CONFIRM_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, PartialEq, Eq)]
enum PasteOutcome {
    Landed,
    NotLanded,
    Partial,
    Unverified,
}

fn paste_text(text: &str) -> Result<PasteOutcome, String> {
    let before = crate::uia::focused_element_value();
    let Some(clipboard) = input_sim::PasteClipboard::prepare(text)? else {
        return Ok(PasteOutcome::NotLanded);
    };
    std::thread::sleep(PASTE_SETTLE_WAIT);
    let paste_result = input_sim::chord(&[VK_CONTROL.0, b'V' as u16], KEY_WAIT);
    let outcome = if paste_result.is_ok() {
        wait_for_pasted_text(
            text,
            before.as_deref(),
            PASTE_CONFIRM_TIMEOUT,
            crate::uia::focused_element_value,
        )
    } else {
        PasteOutcome::Unverified
    };
    let restored = clipboard.finish();
    paste_result?;
    restored?;
    Ok(outcome)
}

fn wait_for_pasted_text(
    text: &str,
    before: Option<&str>,
    timeout: Duration,
    mut read_value: impl FnMut() -> Option<String>,
) -> PasteOutcome {
    let deadline = std::time::Instant::now() + timeout;
    let previous_count = before.map_or(0, |value| value.matches(text).count());
    let mut changed = false;
    loop {
        let Some(value) = read_value() else {
            return PasteOutcome::Unverified;
        };
        if value.matches(text).count() > previous_count {
            return PasteOutcome::Landed;
        }
        changed |= Some(value.as_str()) != before;
        if std::time::Instant::now() >= deadline {
            return if changed {
                PasteOutcome::Partial
            } else if previous_count > 0 || before.is_none() {
                PasteOutcome::Unverified
            } else {
                PasteOutcome::NotLanded
            };
        }
        std::thread::sleep(
            PASTE_CONFIRM_INTERVAL
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_confirmation_does_not_trust_existing_or_partial_text() {
        let poll = |before, value: Option<&str>| {
            wait_for_pasted_text("hello", before, Duration::ZERO, || {
                value.map(str::to_string)
            })
        };
        assert_eq!(poll(Some("hello"), Some("hello")), PasteOutcome::Unverified);
        assert_eq!(
            poll(Some("hello"), Some("hellohello")),
            PasteOutcome::Landed
        );
        assert_eq!(poll(Some(""), Some("he")), PasteOutcome::Partial);
        assert_eq!(poll(Some(""), Some("")), PasteOutcome::NotLanded);
        assert_eq!(poll(Some(""), None), PasteOutcome::Unverified);
    }

    #[test]
    fn japanese_text_reaches_the_paste_path() {
        // 7 characters, 21 bytes. Counting characters kept strings like this
        // on the per-character route, where each character costs TYPE_INTERVAL.
        let text = "こんにちは世界";
        assert_eq!(text.chars().count(), 7);
        assert!(should_paste(text));
    }

    #[test]
    fn braces_do_not_force_the_slow_path() {
        // Brace escaping is a SendKeys constraint; this code pastes via
        // Ctrl+V and types via KEYEVENTF_UNICODE, where braces are ordinary.
        assert!(should_paste(r#"{"key": "value", "n": 1}"#));
    }

    #[test]
    fn newlines_and_tabs_keep_the_per_character_route() {
        // These go out as Enter/Tab key taps so form navigation still works,
        // which a clipboard paste cannot reproduce.
        assert!(!should_paste("a line that is plenty long\nand another"));
        assert!(!should_paste("a value that is plenty long\tnext field"));
    }

    #[test]
    fn background_edit_follows_clear_then_caret() {
        use crate::semantic::ValueEdit;
        assert_eq!(
            background_edit(true, CaretPosition::Start),
            ValueEdit::Replace
        );
        assert_eq!(
            background_edit(false, CaretPosition::Start),
            ValueEdit::Prepend
        );
        assert_eq!(
            background_edit(false, CaretPosition::Idle),
            ValueEdit::Append
        );
        assert_eq!(
            background_edit(false, CaretPosition::End),
            ValueEdit::Append
        );
    }

    #[test]
    fn short_text_is_typed_directly() {
        assert!(!should_paste("ok"));
        assert!(!should_paste("short"));
    }
}
