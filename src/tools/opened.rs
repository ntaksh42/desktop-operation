//! `@opened`: the window a `Sequence` step opened, named by a later step.
//!
//! A caller writing a batch cannot know the title of a window that is not
//! there yet, and an input box or a drop-down may have none. The step that
//! opens it uses `opens_window` or `wait_for_window`, and the steps after it pass `@opened` where
//! they would pass a title. A call runs on one thread from start to finish,
//! so the window is kept for that thread while the batch runs.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Duration;

use crate::window;

/// What a step passes as `window` for the window opened last.
pub(crate) const REFERENCE: &str = "@opened";

/// Begins the error for a window that has closed since.
pub(crate) const CLOSED: &str = "The window that @opened names has closed";

/// How long a step looks for its control in that window: a window is shown
/// before its controls are.
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);

struct Opened {
    handle: isize,
    pid: u32,
    /// The windows that were shown before the step that opened it.
    before: HashSet<isize>,
}

thread_local! {
    static OPENED: RefCell<Option<Opened>> = const { RefCell::new(None) };
}

/// Whether `name` is the reference rather than a title.
pub(crate) fn is_reference(name: Option<&str>) -> bool {
    name.is_some_and(|name| name.trim().eq_ignore_ascii_case(REFERENCE))
}

/// Forgets the window when the batch ends, so that it never reaches a later
/// call on the same thread.
pub(crate) struct Batch(());

impl Batch {
    pub fn begin() -> Self {
        forget();
        Self(())
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        forget();
    }
}

/// Leaves [`REFERENCE`] naming no window.
pub(crate) fn forget() {
    OPENED.with(|opened| opened.borrow_mut().take());
}

/// Makes [`REFERENCE`] name `handle`, which was not among the windows
/// `before`.
pub(crate) fn set(handle: isize, before: HashSet<isize>) {
    let pid = window::process_id(handle);
    OPENED.with(|opened| {
        *opened.borrow_mut() = Some(Opened {
            handle,
            pid,
            before,
        });
    });
}

/// The window [`REFERENCE`] names, while it is still shown.
pub(crate) fn resolve() -> Result<isize, String> {
    OPENED.with(|opened| {
        let opened = opened.borrow();
        let Some(opened) = opened.as_ref() else {
            return Err(format!(
                "{REFERENCE} names no window: it is the one that an earlier step of the same \
                 Sequence opened with opens_window=true or wait_for_window or wait_for_window"
            ));
        };
        if !window::is_shown(opened.handle) || window::process_id(opened.handle) != opened.pid {
            return Err(CLOSED.to_string());
        }
        Ok(opened.handle)
    })
}

/// How long a window that has just opened gets to answer UI Automation before
/// it is read. One is shown before the application is through with opening it.
const READY_TIMEOUT: Duration = Duration::from_millis(1500);

/// Said when it did not: the window may well be read later, which one that UI
/// Automation never reads is not.
pub(crate) const NOT_READY: &str = "The window has only just opened and did not answer yet, so \
     more of it may be read a moment later: take another Snapshot of it.";

/// Waits until the window `handle`, just opened, answers, and says whether it
/// did. UI Automation is not asked while a call that opened the window from
/// inside of it is open: that returns only once the window is closed, and the
/// window is read through its messages until then.
pub(crate) fn is_ready(handle: isize) -> bool {
    if crate::semantic::has_unfinished_call(window::process_id(handle)) {
        window::is_responding(handle, READY_TIMEOUT)
    } else {
        crate::semantic::answers_ui_automation(handle, READY_TIMEOUT)
    }
}

/// Whether the window `owner` came up with the one [`REFERENCE`] names: it,
/// or a popup shown since. The application's other windows are read along with
/// it, and a control of theirs is not one the caller means.
pub(crate) fn includes(owner: isize) -> bool {
    let root = window::root_window(owner);
    OPENED.with(|opened| {
        opened
            .borrow()
            .as_ref()
            .is_some_and(|opened| root == opened.handle || !opened.before.contains(&root))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reference_itself_is_one() {
        assert!(is_reference(Some("@opened")));
        assert!(is_reference(Some(" @Opened ")));
        assert!(!is_reference(Some("opened")));
        assert!(!is_reference(Some("@opened files")));
        assert!(!is_reference(None));
    }

    #[test]
    fn a_window_that_is_gone_is_not_named_and_the_batch_ending_forgets_it() {
        let batch = Batch::begin();
        assert!(resolve().unwrap_err().contains("names no window"));
        set(isize::MAX, HashSet::from([1]));
        assert!(resolve().unwrap_err().contains("has closed"));
        drop(batch);
        assert!(resolve().unwrap_err().contains("names no window"));
    }
}
