//! Typing that runs over several cells of a grid.
//!
//! A grid opens a small editor over the cell for the first character and
//! closes it on Enter or Tab, then moves on to the next cell. Keys sent before
//! that is done land in the wrong cell. The editor taking the focus is how a
//! grid is told from a field, so nothing here knows any particular grid.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RETURN, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::WM_NULL;

use crate::{input_sim, native, win32_tree, window};

/// How long a grid may take to open its editor after the first entry was
/// typed. Anything but a field with a caret waits this long once.
const EDITOR_TIMEOUT: Duration = Duration::from_millis(100);
/// How long a known grid may take to open an editor, show the typed text in
/// it, or close it again.
const ENTRY_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Unknown,
    Field,
    Grid,
}

/// The window the next keys go to.
pub(crate) fn focused_field() -> Option<HWND> {
    native::thread_focus(HWND(window::foreground_handle() as *mut _))
}

fn is_edit(window: HWND) -> bool {
    let class = win32_tree::class_name(window).to_ascii_lowercase();
    class == "edit" || class.starts_with("windowsforms10.edit.")
}

/// Splits `text` into entries, each with the key that ends it.
fn entries(text: &str, enter: bool) -> Vec<(String, Option<u16>)> {
    let mut entries = Vec::new();
    let mut entry = String::new();
    for ch in text.chars() {
        match ch {
            '\n' => entries.push((std::mem::take(&mut entry), Some(VK_RETURN.0))),
            '\t' => entries.push((std::mem::take(&mut entry), Some(VK_TAB.0))),
            '\r' => {}
            other => entry.push(other),
        }
    }
    if enter {
        entries.push((entry, Some(VK_RETURN.0)));
    } else if !entry.is_empty() {
        entries.push((entry, None));
    }
    entries
}

/// Types `text` into the focused `field`, and Enter after it when `enter`.
/// Line breaks and tabs go out as their keys. Where `field` turns out to be a
/// grid, each entry is in its cell and the cell closed before the next key.
/// Returns what the caller should know about the cells.
pub(crate) fn type_entries(
    field: Option<HWND>,
    text: &str,
    enter: bool,
    interval: Duration,
    wait_after: Duration,
) -> Result<Option<String>, String> {
    let entries = entries(text, enter);
    let root = window::foreground_handle();
    let mut target = match field {
        Some(field) if entries.iter().any(|(_, key)| key.is_some()) && !is_edit(field) => {
            Target::Unknown
        }
        _ => Target::Field,
    };
    let total = entries.len();
    let (mut confirmed, mut doubtful) = (0, Vec::new());
    for (index, (entry, key)) in entries.into_iter().enumerate() {
        if target == Target::Grid {
            ready(root, index, total)?;
        }
        for ch in entry.chars() {
            input_sim::send_unicode_char(ch)?;
            std::thread::sleep(interval);
        }
        let Some(key) = key else {
            std::thread::sleep(wait_after);
            break;
        };
        let last = index + 1 == total;
        let editor = match (target, field) {
            (Target::Unknown | Target::Grid, Some(grid)) if !entry.is_empty() => {
                open_editor(grid, target == Target::Grid)
            }
            _ => None,
        };
        let Some(editor) = editor else {
            if target == Target::Unknown && !entry.is_empty() {
                target = Target::Field;
            }
            if last && enter {
                std::thread::sleep(wait_after);
            }
            input_sim::key_tap(key, Duration::ZERO)?;
            std::thread::sleep(if last { wait_after } else { interval });
            continue;
        };
        target = Target::Grid;
        // A field that shows its text in another form is committed all the
        // same; the caller is told to look.
        let shown = !is_edit(editor)
            || until(ENTRY_TIMEOUT, || {
                win32_tree::window_text(editor).as_deref() == Some(entry.as_str())
            });
        ready(root, index, total)?;
        let place = window::get_window_rect(editor.0 as isize);
        let held = win32_tree::window_text(editor);
        input_sim::key_tap(key, Duration::ZERO)?;
        let closed = until(ENTRY_TIMEOUT, || {
            native::thread_focus(editor) != Some(editor)
                || window::get_window_rect(editor.0 as isize) != place
                || win32_tree::window_text(editor) != held
        });
        // Answered once the grid is through with the key.
        let answers = win32_tree::send(field.unwrap_or(editor), WM_NULL, 0, 0).is_some();
        if shown && closed {
            confirmed += 1;
            if answers {
                crate::delivery::answered();
            }
        } else {
            doubtful.push(entry);
        }
    }
    if target != Target::Grid {
        return Ok(None);
    }
    let mut note = format!("Entered as grid cells, {confirmed} taken one by one.");
    if !doubtful.is_empty() {
        note.push_str(&format!(
            " Input warning: the cell did not show or did not take {doubtful:?}."
        ));
    }
    note.push_str(" Check the rendered rows.");
    Ok(Some(note))
}

/// Refuses to type on once another window took the keyboard, such as a dialog
/// that rejects an entry: the keys would answer it.
fn ready(root: isize, index: usize, total: usize) -> Result<(), String> {
    if crate::deadline::current().is_some_and(|call| call.is_abandoned())
        || window::foreground_handle() != root
        || !window::is_enabled(root)
    {
        return Err(format!(
            "Stopped at entry {} of {total}: another window, such as a dialog, took the keyboard. \
             The entries before it were sent and the ones after it were not. Look before going on.",
            index + 1
        ));
    }
    Ok(())
}

/// The editor `grid` opened for the entry just typed.
fn open_editor(grid: HWND, known: bool) -> Option<HWND> {
    let mut found = None;
    let timeout = if known { ENTRY_TIMEOUT } else { EDITOR_TIMEOUT };
    until(timeout, || {
        let focus = native::thread_focus(grid);
        found = focus.filter(|&focus| focus != grid && native::is_within(focus, grid));
        // A caret in the window itself, or the focus gone elsewhere: no grid.
        found.is_some()
            || (!known && (native::has_caret(grid) || focus.is_some_and(|focus| focus != grid)))
    });
    found
}

fn until(timeout: Duration, mut holds: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if holds() {
            return true;
        }
        if start.elapsed() >= timeout
            || crate::deadline::current().is_some_and(|call| call.is_abandoned())
        {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_splits_at_the_keys_that_leave_a_cell() {
        let key = |text: &str, key| (text.to_string(), key);
        assert_eq!(
            entries("a\tb\r\nc", false),
            [
                key("a", Some(VK_TAB.0)),
                key("b", Some(VK_RETURN.0)),
                key("c", None)
            ]
        );
        assert_eq!(entries("a\n", false), [key("a", Some(VK_RETURN.0))]);
        assert_eq!(entries("a", true), [key("a", Some(VK_RETURN.0))]);
        assert_eq!(entries("", true), [key("", Some(VK_RETURN.0))]);
        assert!(entries("", false).is_empty());
    }
}
