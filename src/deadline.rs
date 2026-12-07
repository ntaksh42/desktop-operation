//! A hard limit on how long one tool call may take.
//!
//! A call can block inside an application that stopped answering, typically
//! because it shows a modal dialog, and nothing below the call can cut such a
//! wait short. Past its limit the call is answered without its result and left
//! running on its own thread; the locks it holds stop holding up later calls
//! (see `tool_policy`), and the processes whose dialogs were found are read
//! through window messages until it ends, so that the dialog can be answered.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// How long a call may take beyond the waits its caller asked for.
pub const BASE_LIMIT: Duration = Duration::from_secs(10);

/// One tool call running on a blocking thread.
#[derive(Debug)]
pub struct Call {
    id: u64,
    abandoned: AtomicBool,
    /// Processes the call reads or acts on.
    involved: Mutex<Vec<u32>>,
    /// Whether the caller let the call bring windows to the front.
    headed: AtomicBool,
}

impl Call {
    /// Whether the call outlived its limit and was answered without it.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn involves(&self, pid: u32) -> bool {
        self.involved.lock().unwrap().contains(&pid)
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Call>>> = const { RefCell::new(None) };
}

/// The call this thread is running, when it runs one under [`run`].
pub fn current() -> Option<Arc<Call>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Notes that the caller let the call this thread runs bring windows to the
/// front, which a picture of a stalled call may then do too.
pub fn note_headed() {
    if let Some(call) = current() {
        call.headed.store(true, Ordering::Relaxed);
    }
}

/// Notes that the call this thread runs reads or acts on process `pid`, so
/// that a dialog of that process ends the wait for it early.
pub fn involve(pid: u32) {
    if pid == 0 {
        return;
    }
    if let Some(call) = current() {
        let mut involved = call.involved.lock().unwrap_or_else(PoisonError::into_inner);
        if !involved.contains(&pid) {
            involved.push(pid);
        }
    }
}

/// Processes found showing a dialog when a call was abandoned, by call, and
/// the calls that have ended. Guarded together so that a call ending as it is
/// abandoned leaves no process behind.
struct Stalls {
    processes: Vec<(u64, u32)>,
    ended: Vec<u64>,
}

static STALLS: Mutex<Stalls> = Mutex::new(Stalls {
    processes: Vec::new(),
    ended: Vec::new(),
});

/// Whether an abandoned call may still be waiting on process `pid`, which
/// then answers no UI Automation request until that call ends.
pub fn is_stalled(pid: u32) -> bool {
    STALLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .processes
        .iter()
        .any(|&(_, each)| each == pid)
}

fn stall(call: u64, processes: impl IntoIterator<Item = u32>) {
    let mut stalls = STALLS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(index) = stalls.ended.iter().position(|&each| each == call) {
        stalls.ended.swap_remove(index);
        return;
    }
    stalls
        .processes
        .extend(processes.into_iter().map(|pid| (call, pid)));
}

fn end(call: &Call) {
    let mut stalls = STALLS.lock().unwrap_or_else(PoisonError::into_inner);
    let before = stalls.processes.len();
    stalls.processes.retain(|&(each, _)| each != call.id);
    // An abandoned call whose processes are not recorded yet: keep its end
    // until they would be, so that they are not.
    if stalls.processes.len() == before && call.is_abandoned() {
        stalls.ended.push(call.id);
    }
}

/// How a call under [`run`] ended.
pub enum Outcome<R> {
    Done(R),
    Panicked(String),
    /// Past its limit; it keeps running, and what it sent may still arrive.
    TimedOut(Stall),
}

/// How long reading the desktop after a call is abandoned may take; a busy
/// application answers each message only after a timeout.
const READ_LIMIT: Duration = Duration::from_secs(3);

/// How often a running call is checked for a dialog that blocks it.
const DIALOG_POLL: Duration = Duration::from_millis(250);

/// Runs `work` on a blocking thread and waits for it up to `limit`.
pub async fn run<R: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> R + Send + 'static,
) -> Outcome<R> {
    run_watched(limit, None, work).await
}

/// [`run`], and once the call has taken `early`, stops waiting for it as soon
/// as a process it involves shows a standard dialog that was not open when the
/// call began: the application then
/// answers nothing else until the dialog is answered, so the rest of the limit
/// would be spent waiting for nothing.
pub async fn run_watched<R: Send + 'static>(
    limit: Duration,
    early: Option<Duration>,
    work: impl FnOnce() -> R + Send + 'static,
) -> Outcome<R> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let call = Arc::new(Call {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        abandoned: AtomicBool::new(false),
        involved: Mutex::new(Vec::new()),
        headed: AtomicBool::new(false),
    });
    // A dialog already open is not one this call brought up: the call may be
    // there to answer it, and reading its owner windows can take a while.
    // Read before the call starts, so that a dialog it opens at once is new.
    let open_before = match early {
        Some(_) => tokio::task::spawn_blocking(crate::win32_tree::open_dialogs)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let worker = Arc::clone(&call);
    let task = tokio::task::spawn_blocking(move || {
        struct Ending(Arc<Call>);
        impl Drop for Ending {
            fn drop(&mut self) {
                CURRENT.with(|current| *current.borrow_mut() = None);
                end(&self.0);
            }
        }
        CURRENT.with(|current| *current.borrow_mut() = Some(Arc::clone(&worker)));
        let _ending = Ending(worker);
        work()
    });
    let started = tokio::time::Instant::now();
    let deadline = started + limit;
    tokio::pin!(task);
    let waited = loop {
        let tick = match early {
            Some(early) => (tokio::time::Instant::now() + DIALOG_POLL)
                .max(started + early)
                .min(deadline),
            None => deadline,
        };
        match tokio::time::timeout_at(tick, &mut task).await {
            Ok(Ok(result)) => return Outcome::Done(result),
            Ok(Err(error)) => return Outcome::Panicked(error.to_string()),
            Err(_) if tokio::time::Instant::now() >= deadline => break Waited::Limit(limit),
            Err(_) => {
                let involved = call
                    .involved
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let open_before = open_before.clone();
                let blocked = !involved.is_empty()
                    && tokio::task::spawn_blocking(move || {
                        crate::win32_tree::has_dialog(&involved, &open_before)
                    })
                    .await
                    .unwrap_or(false);
                if blocked {
                    break Waited::Dialog(started.elapsed());
                }
            }
        }
    };
    call.abandoned.store(true, Ordering::Release);
    let id = call.id;
    let involved = call
        .involved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let headed = call.headed.load(Ordering::Relaxed);
    let read = tokio::task::spawn_blocking(move || Stall::read(waited, id, &involved, headed));
    let stall = match tokio::time::timeout(READ_LIMIT, read).await {
        Ok(Ok(stall)) => stall,
        _ => Stall::without_dialogs(waited),
    };
    Outcome::TimedOut(stall)
}

/// Why a call was answered without its result.
#[derive(Clone, Copy)]
enum Waited {
    /// It took its whole limit.
    Limit(Duration),
    /// A process it involves showed a dialog after this long.
    Dialog(Duration),
}

/// What the desktop showed when a call was abandoned.
pub struct Stall {
    pub text: String,
    /// A picture of the first dialog found.
    pub png: Option<Vec<u8>>,
}

impl Stall {
    fn without_dialogs(waited: Waited) -> Self {
        Self {
            text: format!(
                "{} No dialog was found; Screenshot shows what the application is doing.",
                lead(waited)
            ),
            png: None,
        }
    }

    /// Reads the dialogs the call may wait on. Only a `headed` call's window
    /// is brought to the front for a picture; otherwise the caller is told
    /// how to look at it.
    fn read(waited: Waited, call: u64, involved: &[u32], headed: bool) -> Self {
        let dialogs = crate::win32_tree::dialogs(Duration::from_secs(1));
        stall(call, dialogs.iter().map(|dialog| dialog.pid));
        if dialogs.is_empty() {
            let Some(window) = involved
                .iter()
                .find_map(|&pid| crate::window::titled_windows_of(pid).into_iter().next())
            else {
                return Self::without_dialogs(waited);
            };
            let (look, png) = picture(window.handle, &window.title, headed);
            return Self {
                text: format!("{} No dialog was found. {look}", lead(waited)),
                png,
            };
        }
        let mut text = lead(waited);
        for dialog in &dialogs {
            text.push_str(&format!(
                "\nA dialog is waiting for an answer: \"{}\"",
                dialog.title
            ));
            if !dialog.text.is_empty() {
                text.push_str(&format!(", saying \"{}\"", dialog.text));
            }
            if !dialog.buttons.is_empty() {
                let buttons: Vec<String> = dialog
                    .buttons
                    .iter()
                    .map(|button| format!("\"{button}\""))
                    .collect();
                text.push_str(&format!(", with buttons {}", buttons.join(", ")));
            }
            text.push('.');
        }
        text.push_str(
            "\nWhen the task says which answer to give, press that button with InvokeElement \
             (window=<dialog title>, find=<button>, role=button); otherwise ask the user.",
        );
        let dialog = dialogs
            .iter()
            .find(|dialog| involved.contains(&dialog.pid))
            .unwrap_or(&dialogs[0]);
        let (look, png) = picture(dialog.handle, &dialog.title, headed);
        text.push('\n');
        text.push_str(&look);
        Self { text, png }
    }
}

/// What to say about the window `handle` titled `title`, and a picture of it
/// when the call may bring it to the front.
fn picture(handle: isize, title: &str, headed: bool) -> (String, Option<Vec<u8>>) {
    if headed {
        let png = picture_in_front(handle);
        return (
            format!("\"{title}\" was brought to the front; the picture shows it."),
            png,
        );
    }
    (
        format!("Screenshot with window=\"{title}\" shows it without bringing it to the front."),
        None,
    )
}

/// Brings `handle` to the front and copies it from the screen, which needs
/// nothing from its application, unlike asking the window to draw itself.
fn picture_in_front(handle: isize) -> Option<Vec<u8>> {
    crate::window::switch_to(handle);
    std::thread::sleep(Duration::from_millis(200));
    let (x, y, width, height) = crate::window::get_window_rect(handle)?;
    let rect = windows::Win32::Foundation::RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    };
    let (image, _) =
        crate::capture::capture_rect_with_backend(rect, crate::capture::Backend::Gdi).ok()?;
    crate::tools::screenshot::encode_png(&image).ok()
}

fn lead(waited: Waited) -> String {
    let why = match waited {
        Waited::Limit(limit) => format!("The call did not finish within {}s", limit.as_secs()),
        Waited::Dialog(after) => format!(
            "After {:.1}s the application showed a dialog and answers nothing else until it is \
             answered",
            after.as_secs_f64()
        ),
    };
    format!(
        "{why}, so the call was answered without its result and left running. What it sent may \
         still take effect: look before repeating it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_policy::{Observation, wait_for_observers, with_input_lock};

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn a_call_past_its_limit_holds_up_no_other() {
        let _serial = crate::tool_policy::SERIAL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let outcome = run(Duration::from_millis(200), move || {
            with_input_lock(|| {
                let _observation = Observation::begin(vec![u32::MAX]);
                let _ = stuck.recv();
            })
        })
        .await;
        let Outcome::TimedOut(stall) = outcome else {
            panic!("the stuck call was not cut short");
        };
        assert!(
            stall.text.contains("did not finish within"),
            "{}",
            stall.text
        );

        let next = run(Duration::from_secs(5), || {
            with_input_lock(|| {
                wait_for_observers(Some(u32::MAX));
                wait_for_observers(None);
                7
            })
        })
        .await;
        assert!(matches!(next, Outcome::Done(7)));
        drop(release);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    async fn a_dialog_of_the_application_ends_the_wait_early() {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{MB_OK, MessageBoxW, PostMessageW, WM_CLOSE};
        use windows::core::w;
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let outcome = run_watched(
            Duration::from_secs(30),
            Some(Duration::from_millis(300)),
            move || {
                involve(std::process::id());
                let shown = std::thread::spawn(|| unsafe {
                    MessageBoxW(None, w!("Overwrite it?"), w!("Early return test"), MB_OK)
                });
                let _ = stuck.recv();
                shown.join().unwrap();
            },
        )
        .await;
        let elapsed = started.elapsed();
        let dialog = crate::win32_tree::dialogs(Duration::from_secs(5))
            .into_iter()
            .find(|dialog| dialog.title == "Early return test");
        if let Some(dialog) = &dialog {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(dialog.handle as *mut core::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        drop(release);
        let Outcome::TimedOut(stall) = outcome else {
            panic!("the call blocked by a dialog was waited for");
        };
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(stall.text.contains("showed a dialog"), "{}", stall.text);
        assert!(stall.text.contains("Overwrite it?"), "{}", stall.text);
        assert!(dialog.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    async fn a_dialog_open_before_the_call_does_not_end_the_wait() {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{MB_OK, MessageBoxW, PostMessageW, WM_CLOSE};
        use windows::core::w;
        let shown = std::thread::spawn(|| unsafe {
            MessageBoxW(None, w!("Answer me"), w!("Already open test"), MB_OK)
        });
        let dialog = loop {
            if let Some(dialog) = crate::win32_tree::dialogs(Duration::from_secs(1))
                .into_iter()
                .find(|dialog| dialog.title == "Already open test")
            {
                break dialog;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let outcome = run_watched(
            Duration::from_secs(30),
            Some(Duration::from_millis(300)),
            move || {
                involve(std::process::id());
                std::thread::sleep(Duration::from_millis(1200));
                "answered"
            },
        )
        .await;
        unsafe {
            let _ = PostMessageW(
                Some(HWND(dialog.handle as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        shown.join().unwrap();
        let Outcome::Done(result) = outcome else {
            panic!("the wait ended early for a dialog that was already open");
        };
        assert_eq!(result, "answered");
    }

    #[test]
    fn a_call_not_headed_names_the_window_instead_of_bringing_it_forward() {
        let (text, png) = picture(0, "Replace", false);
        assert!(png.is_none());
        assert!(
            text.contains("Screenshot with window=\"Replace\""),
            "{text}"
        );
        assert!(!text.contains("brought to the front"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_within_its_limit_answers_with_its_result() {
        assert!(matches!(
            run(Duration::from_secs(5), || 3).await,
            Outcome::Done(3)
        ));
        assert!(current().is_none());
    }

    #[test]
    fn processes_of_a_call_that_ended_first_are_not_kept() {
        let call = Call {
            id: u64::MAX,
            abandoned: AtomicBool::new(true),
            involved: Mutex::new(Vec::new()),
            headed: AtomicBool::new(false),
        };
        end(&call);
        stall(call.id, [u32::MAX - 1]);
        assert!(!is_stalled(u32::MAX - 1));

        let call = Call {
            id: u64::MAX - 1,
            abandoned: AtomicBool::new(true),
            involved: Mutex::new(Vec::new()),
            headed: AtomicBool::new(false),
        };
        stall(call.id, [u32::MAX - 2]);
        assert!(is_stalled(u32::MAX - 2));
        end(&call);
        assert!(!is_stalled(u32::MAX - 2));
    }
}
