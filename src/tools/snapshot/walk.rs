//! Reads the windows of a capture through UI Automation, on threads of their
//! own and within its deadline.

use super::*;

/// What became of one window's walk.
#[allow(clippy::large_enum_variant)] // short-lived result; avoid an allocation on each window walk
pub(super) enum WalkWindowResult {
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
pub(super) const SINGLE_WINDOW_GRACE: Duration = Duration::from_millis(2500);

/// Maximum time a window gets to answer the responsiveness probe.
pub(super) const MAX_RESPONSE_WAIT: Duration = Duration::from_millis(500);

pub(super) const STALLED_RESPONSE_WAIT: Duration = Duration::from_millis(300);

/// How long a dialog, or a window one blocks, gets to answer UI Automation
/// before its controls are read through their window messages instead.
pub(super) const MODAL_PROBE_WAIT: Duration = Duration::from_millis(600);

/// The share of what is left of the scan that UI Automation gets for such a
/// window once it answered the probe; the rest is for its window messages.
pub(super) const MODAL_UIA_SHARE: f32 = 0.6;

/// The share of what is left of the scan that UI Automation gets for any
/// other window; the rest is for its window messages when it takes longer.
pub(super) const UIA_SHARE: f32 = 0.9;

/// Most time a walk may run past the scan's deadline when the capture is
/// about one application (see [`SINGLE_WINDOW_GRACE`]), so that the call
/// still answers within three seconds.
pub(super) const GRACE_PAST_DEADLINE: Duration = Duration::from_millis(400);

/// The share of a walk's wait after which a window read one level at a time
/// stops asking, so that what it read arrives before the wait ends.
pub(super) const LEVEL_WALK_SHARE: f32 = 0.9;

/// How long an application whose walk did not come back gets to answer
/// another request, before its windows are read through their messages.
pub(super) const UNANSWERED_PROBE: Duration = Duration::from_millis(300);

/// How a capture walks its windows. Each walk builds its own UIA objects on a
/// thread of its own (see [`walk_window_with_retry`]).
pub(super) struct Walker {
    pub(super) mode: uia::ReadMode,
    pub(super) allow_native_fallback: bool,
    pub(super) collect_text: bool,
    /// Whether a browser's window is walked through its whole DOM subtree.
    pub(super) use_dom: bool,
    /// The element the walk is limited to.
    pub(super) part: Option<Arc<state::ElementNode>>,
}

impl Walker {
    pub(super) fn new(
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
            part: None,
        }
    }

    /// Walks the window `handle` — through the DOM condition when `browser`
    /// and the capture asked for it — and says whether the walk finished past
    /// `deadline`.
    pub(super) fn walk(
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
pub(super) const MAX_WALK_THREADS: usize = 8;

/// Walks every window in `ordered`, returning the results in the same order.
///
/// Each window's walk is one cross-process cache build answered by that
/// window's own UI thread, so walking them one after another left every other
/// provider idle: a foreground application's three windows took three
/// providers' time back to back, and a `scope=all` sweep the sum of every
/// window on the desktop. The windows are walked on several threads instead,
/// each with its own UIA objects in its own apartment.
pub(super) fn walk_scan_targets(
    ordered: &[&window::SnapshotWindow],
    walker: &Walker,
    deadline: Instant,
    grace: Duration,
    max_retries: u32,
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

pub(super) fn bounded_retry_delay(
    now: Instant,
    deadline: Instant,
    requested: Duration,
) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.min(requested))
}

/// Runs `uia::walk_window` with up to `max_retries` retries and exponential
/// backoff (0.5s, 1s, 2s — docs/SPEC.md "Snapshot 性能設計").
pub(super) fn walk_window_with_retry(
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
        let part = walker.part.clone();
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
                        (window, part.as_deref()),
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
            Some(Ok(Some(_))) if progress.missing().is_some() => {
                return WalkWindowResult::Failed(progress.missing().unwrap_or_default());
            }
            Some(Ok(Some((read, true)))) => {
                // Inspect the raw tree before any caller-supplied name/role filter.
                // Some modal providers return only empty layout containers.
                if !dom
                    && walker.part.is_none()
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
                        // Without a child window there is nothing it could
                        // have left out.
                        _ if !crate::native::has_usable_child(hwnd) => {
                            WalkWindowResult::Success(read)
                        }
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
