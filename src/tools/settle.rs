//! The `Settle` step of `Sequence`: waits until a window has stopped changing.
//!
//! A caller that cannot tell how long an application needs after an input
//! pauses for a guessed time, which is mostly too long and sometimes too
//! short. What it waits for is nearly always the same: the window has drawn
//! the result and takes the next input.

use std::time::{Duration, Instant};

use crate::tools::opened;
use crate::{capture, window};

/// How long the picture has to stay the same. Longer than an application
/// takes to begin drawing after an input, and shorter than the half second
/// between two blinks of a text caret.
const QUIET: Duration = Duration::from_millis(300);
/// Time between two looks.
const POLL: Duration = Duration::from_millis(40);

/// What one look at the screen gave.
#[derive(Clone, PartialEq, Eq)]
enum Look {
    /// The window and its picture.
    Shown(isize, Vec<u8>),
    /// Why the window cannot be still yet.
    Busy(&'static str),
}

/// Says when the same picture has been seen for [`QUIET`].
#[derive(Default)]
struct Stillness {
    last: Option<(Look, Duration)>,
}

impl Stillness {
    /// Takes in what was seen `at`, and says whether the window is still.
    fn see(&mut self, look: Look, at: Duration) -> bool {
        match &self.last {
            Some((last, since)) if *last == look => {
                matches!(look, Look::Shown(..)) && at.saturating_sub(*since) >= QUIET
            }
            _ => {
                self.last = Some((look, at));
                false
            }
        }
    }
}

fn target(name: Option<&str>) -> Result<isize, String> {
    match name {
        // In the background the window in front is the user's, not the one
        // the steps act on.
        None if crate::background::reason().is_some() => {
            Ok(crate::state::latest_target().unwrap_or_else(window::foreground_handle))
        }
        None => Ok(window::foreground_handle()),
        Some(_) if opened::is_reference(name) => opened::resolve(),
        Some(name) => Ok(window::find_by_name(name)?.map_or(0, |window| window.handle)),
    }
}

fn title(handle: isize) -> String {
    window::window_title(windows::Win32::Foundation::HWND(handle as *mut _))
}

fn look(name: Option<&str>) -> Result<Look, String> {
    let handle = target(name)?;
    if handle == 0 {
        return Ok(Look::Busy("no such window is shown"));
    }
    let handle = if window::is_enabled(handle) {
        handle
    } else {
        // What it waits on is what the next step has to do with.
        match window::owned_dialog_of(handle).or_else(|| window::waiting_dialog_of(handle)) {
            Some(dialog) => dialog.handle,
            None => return Ok(Look::Busy("the window takes no input")),
        }
    };
    if crate::win32_tree::is_progress_title(&title(handle)) {
        return Ok(Look::Busy("a progress dialog is up"));
    }
    Ok(match capture::capture_window_bounded(handle) {
        Ok((image, _, _)) => Look::Shown(handle, image.into_raw()),
        Err(_) => Look::Busy("the window does not draw itself"),
    })
}

/// Waits until the window `name`, or the one in front, has stopped changing,
/// `limit` at most. Running out of time is no error: the step stands where a
/// pause of that length would.
pub(crate) fn settle(name: Option<&str>, limit: Duration) -> Result<String, String> {
    let started = Instant::now();
    let mut stillness = Stillness::default();
    loop {
        let at = started.elapsed();
        if stillness.see(look(name)?, at) {
            let shown = match stillness.last {
                Some((Look::Shown(handle, _), _)) => title(handle),
                _ => String::new(),
            };
            let waits = match stillness.last {
                Some((Look::Shown(handle, _), _))
                    if name.is_some()
                        && !opened::is_reference(name)
                        && window::owner_of(handle)
                            .is_some_and(|owner| !window::is_enabled(owner)) =>
                {
                    " It holds another window until it is answered or closed."
                }
                _ => "",
            };
            return Ok(format!(
                "\"{shown}\" settled after {} ms.{waits}",
                at.as_millis()
            ));
        }
        let abandoned = crate::deadline::current().is_some_and(|call| call.is_abandoned());
        if started.elapsed() >= limit || abandoned {
            let why = match stillness.last {
                Some((Look::Busy(why), _)) => why,
                _ => "the window is still changing",
            };
            return Ok(format!(
                "Went on after {} ms: {why}.",
                started.elapsed().as_millis()
            ));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_same_picture_has_to_last() {
        let mut stillness = Stillness::default();
        let shown = |pixel| Look::Shown(1, vec![pixel]);
        assert!(!stillness.see(shown(0), at(0)));
        assert!(!stillness.see(shown(0), at(200)));
        // A change starts the time again.
        assert!(!stillness.see(shown(1), at(250)));
        assert!(!stillness.see(shown(1), at(500)));
        assert!(stillness.see(shown(1), at(550)));
    }

    #[test]
    fn another_window_or_a_busy_one_is_not_still() {
        let mut stillness = Stillness::default();
        assert!(!stillness.see(Look::Shown(1, vec![0]), at(0)));
        assert!(!stillness.see(Look::Shown(2, vec![0]), at(400)));
        assert!(!stillness.see(Look::Busy("busy"), at(500)));
        assert!(!stillness.see(Look::Busy("busy"), at(5000)));
    }
}
