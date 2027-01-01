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

/// How long a call may take beyond the waits its caller asked for. An
/// application that has not answered by then is treated as stuck: with
/// [`READ_LIMIT`] for reading its dialogs, the caller hears so within 3s.
pub const BASE_LIMIT: Duration = Duration::from_secs(2);

/// One tool call running on a blocking thread.
#[derive(Debug)]
pub struct Call {
    id: u64,
    abandoned: AtomicBool,
    /// Processes the call reads or acts on.
    involved: Mutex<Vec<u32>>,
    /// Whether the caller let the call bring windows to the front.
    headed: AtomicBool,
    /// What a call that reports its actions ([`track_sending`]) has sent.
    progress: Mutex<Option<Progress>>,
    /// What a call of several steps has finished so far.
    steps: Mutex<Steps>,
    /// Whether a later step of the call waits out work the application shows
    /// progress of.
    waits_out_progress: AtomicBool,
}

/// The finished steps of a batch, for the answer to a call abandoned in the
/// middle of one: without them the caller would not know how far it got.
#[derive(Debug, Default, Clone)]
pub struct Steps {
    /// One report per finished step.
    pub reports: Vec<String>,
    /// The step under way.
    pub running: Option<String>,
    /// Pictures the finished steps took.
    pub pictures: Vec<(Vec<u8>, &'static str)>,
}

impl Steps {
    /// What to add to the answer, empty when the call has no steps.
    pub fn text(&self) -> String {
        let mut lines = Vec::new();
        if !self.reports.is_empty() {
            lines.push("Steps finished before that:".to_string());
            lines.extend(self.reports.iter().cloned());
        }
        if let Some(running) = &self.running {
            lines.push(format!(
                "{running} was under way. The steps after it were not run and will not be."
            ));
        }
        lines.join("\n")
    }
}

/// What a call that sends its actions one at a time has sent so far.
#[derive(Debug, Default, Clone, Copy)]
struct Progress {
    sent: bool,
    unknown: bool,
    sending: bool,
}

/// What an abandoned call had sent when it was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// None of its actions began, and none will.
    Nothing,
    /// Actions reached the application, and no more will be sent.
    Delivered,
    /// An action was under way, or did not say whether it arrived.
    Unknown,
}

impl Progress {
    fn sent(self) -> Sent {
        if self.sending || self.unknown {
            Sent::Unknown
        } else if self.sent {
            Sent::Delivered
        } else {
            Sent::Nothing
        }
    }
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

/// Notes that the call this thread runs reports each action it sends with
/// [`may_send`] and [`sent`], so that it can be answered with what it sent
/// when it is abandoned.
pub fn track_sending() {
    if let Some(call) = current() {
        *call.progress.lock().unwrap_or_else(PoisonError::into_inner) = Some(Progress::default());
    }
}

/// Notes that the call this thread runs is about to send an action. `false`
/// when the call was abandoned: it was answered as having sent what it had,
/// so it must send nothing more.
pub fn may_send() -> bool {
    let Some(call) = current() else {
        return true;
    };
    let mut progress = call.progress.lock().unwrap_or_else(PoisonError::into_inner);
    if call.is_abandoned() {
        return false;
    }
    if let Some(progress) = progress.as_mut() {
        progress.sending = true;
    }
    true
}

/// Notes what became of the action [`may_send`] let through: `Some(true)`
/// reached the application, `Some(false)` did not, `None` may have.
pub fn sent(delivered: Option<bool>) {
    if let Some(call) = current()
        && let Some(progress) = call
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
    {
        progress.sending = false;
        match delivered {
            Some(true) => progress.sent = true,
            Some(false) => {}
            None => progress.unknown = true,
        }
    }
}

/// Notes that the call this thread runs waits out work the application shows
/// progress of, so a progress dialog does not end the call early.
pub fn allow_progress() {
    if let Some(call) = current() {
        call.waits_out_progress.store(true, Ordering::Relaxed);
    }
}

/// Notes the step the call this thread runs is about to begin, and whether
/// that or a later one waits out work the application shows progress of, so
/// that a progress dialog does not end the call.
pub fn step_begins(step: String, waits_out_progress: bool) {
    if let Some(call) = current() {
        call.waits_out_progress
            .store(waits_out_progress, Ordering::Relaxed);
        call.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running = Some(step);
    }
}

/// Notes that the step under way finished with `report`, and the pictures
/// taken up to now.
pub fn step_ends(report: &str, pictures: &[(Vec<u8>, &'static str)]) {
    if let Some(call) = current() {
        let mut steps = call.steps.lock().unwrap_or_else(PoisonError::into_inner);
        steps.running = None;
        steps.reports.push(report.to_string());
        let have = steps.pictures.len();
        steps.pictures.extend(pictures.iter().skip(have).cloned());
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
const READ_LIMIT: Duration = Duration::from_millis(900);

/// How often a running call is checked for a dialog that blocks it.
const DIALOG_POLL: Duration = Duration::from_millis(250);

/// How long a call gets to end on its own once a dialog it brought up is
/// found.
const DIALOG_FINISH: Duration = Duration::from_millis(500);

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
        progress: Mutex::new(None),
        steps: Mutex::default(),
        waits_out_progress: AtomicBool::new(false),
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
                let progress_is_fine = call.waits_out_progress.load(Ordering::Relaxed);
                let blocked = !involved.is_empty()
                    && tokio::task::spawn_blocking(move || {
                        crate::win32_tree::has_dialog(&involved, &open_before, progress_is_fine)
                    })
                    .await
                    .unwrap_or(false);
                if blocked {
                    // The call may have done its part already and be reading
                    // the window after it, which the dialog does not hold up:
                    // its own answer says more than one read from outside.
                    let finish = (tokio::time::Instant::now() + DIALOG_FINISH).min(deadline);
                    match tokio::time::timeout_at(finish, &mut task).await {
                        Ok(Ok(result)) => return Outcome::Done(result),
                        Ok(Err(error)) => return Outcome::Panicked(error.to_string()),
                        Err(_) => break Waited::Dialog(started.elapsed()),
                    }
                }
            }
        }
    };
    // Under the lock `may_send` takes, so that no action begins after what was
    // sent is read.
    let sent = {
        let progress = call.progress.lock().unwrap_or_else(PoisonError::into_inner);
        call.abandoned.store(true, Ordering::Release);
        progress.map(Progress::sent)
    };
    let id = call.id;
    let involved = call
        .involved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let headed = call.headed.load(Ordering::Relaxed);
    let read = tokio::task::spawn_blocking(move || {
        Stall::read(waited, sent, id, &involved, headed, &open_before)
    });
    let mut stall = match tokio::time::timeout(READ_LIMIT, read).await {
        Ok(Ok(stall)) => stall,
        _ => Stall::without_dialogs(waited, sent),
    };
    let steps = std::mem::take(&mut *call.steps.lock().unwrap_or_else(PoisonError::into_inner));
    let finished = steps.text();
    if !finished.is_empty() {
        stall.text = format!("{}\n{finished}", stall.text.trim_end());
    }
    stall.pictures = steps.pictures;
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
    /// A new progress dialog corroborates delivery, not completion.
    pub processing: bool,
    pub text: String,
    /// A picture of the first dialog found.
    pub png: Option<Vec<u8>>,
    /// What the call had sent, when it reports that.
    pub sent: Option<Sent>,
    /// Pictures that steps of the call took before it was abandoned.
    pub pictures: Vec<(Vec<u8>, &'static str)>,
}

fn processing_title<'a>(
    sent: Option<Sent>,
    dialogs: &'a [crate::win32_tree::Dialog],
    involved: &[u32],
    before: &[isize],
) -> Option<&'a str> {
    if sent != Some(Sent::Delivered) {
        return None;
    }
    let mut new = dialogs
        .iter()
        .filter(|d| involved.contains(&d.pid) && !before.contains(&d.handle));
    let dialog = new.next()?;
    if new.next().is_some() || !dialog.buttons.is_empty() {
        return None;
    }
    // A buttonless window alone could also be a custom prompt.
    let title = dialog.title.trim();
    crate::win32_tree::is_progress_title(title).then_some(title)
}

impl Stall {
    fn without_dialogs(waited: Waited, sent: Option<Sent>) -> Self {
        Self {
            processing: false,
            pictures: Vec::new(),
            text: format!(
                "{} Whether a dialog is open could not be read in time; Screenshot shows what the \
                 application is doing.",
                lead(waited, sent)
            ),
            png: None,
            sent,
        }
    }

    /// Reads the dialogs the call may wait on. Only a `headed` call's window
    /// is brought to the front for a picture; otherwise the caller is told
    /// how to look at it.
    fn read(
        waited: Waited,
        sent: Option<Sent>,
        call: u64,
        involved: &[u32],
        headed: bool,
        open_before: &[isize],
    ) -> Self {
        let mut dialogs = crate::win32_tree::dialogs(Duration::from_millis(700));
        // Another application's dialog is not what this call waits for, unless
        // the call is not known to involve any.
        let elsewhere = if involved.is_empty() {
            Vec::new()
        } else {
            let (own, others): (Vec<_>, Vec<_>) = dialogs
                .into_iter()
                .partition(|dialog| involved.contains(&dialog.pid));
            dialogs = own;
            others
        };
        stall(call, dialogs.iter().map(|dialog| dialog.pid));
        if dialogs.is_empty() {
            let (look, png) = involved
                .iter()
                .find_map(|&pid| crate::window::titled_windows_of(pid).into_iter().next())
                .map_or_else(
                    || {
                        let look = "Screenshot shows what the application is doing.";
                        (look.to_string(), None)
                    },
                    |window| picture(window.handle, &window.title, headed),
                );
            // Windows were looked through, so this is known rather than unread.
            let mut text = format!(
                "{} The application shows no dialog: it is busy. {look}",
                lead(waited, sent)
            );
            if !elsewhere.is_empty() {
                let titles: Vec<String> = elsewhere
                    .iter()
                    .take(3)
                    .map(|dialog| format!("{:?}", dialog.title))
                    .collect();
                text += &format!(
                    " Other applications have dialogs open: {}.",
                    titles.join(", ")
                );
            }
            return Self {
                processing: false,
                pictures: Vec::new(),
                text,
                png,
                sent,
            };
        }
        if let Some(title) = processing_title(sent, &dialogs, involved, open_before) {
            return Self {
                processing: true,
                pictures: Vec::new(),
                sent,
                png: None,
                text: format!(
                    "Action delivered. The application showed a progress dialog ({title}). Completion is unverified. Do not repeat the action; check the result with WaitFor or Snapshot."
                ),
            };
        }
        let mut text = lead(waited, sent);
        text.push_str(&describe_stall_dialogs(&dialogs));
        let dialog = dialogs
            .iter()
            .find(|dialog| involved.contains(&dialog.pid))
            .unwrap_or(&dialogs[0]);
        let (look, png) = picture(dialog.handle, &dialog.title, headed);
        text.push('\n');
        text.push_str(&look);
        Self {
            text,
            png,
            sent,
            processing: false,
            pictures: Vec::new(),
        }
    }
}

fn describe_stall_dialogs(dialogs: &[crate::win32_tree::Dialog]) -> String {
    let mut text = String::new();
    let mut any_asks = false;
    for dialog in dialogs {
        // A dialog whose own thread stopped is not what the call waits
        // for: its application is busy, and answering it does nothing.
        if crate::window::is_hung(dialog.handle) {
            text.push_str(&format!(
                "\nDialog \"{}\" is open but not responding: its application is busy.",
                dialog.title
            ));
            continue;
        }
        let asks = dialog.asks() || dialog.unread;
        any_asks |= asks;
        if asks {
            text.push_str(&format!(
                "\nA dialog is waiting for an answer: \"{}\"",
                dialog.title
            ));
        } else {
            text.push_str(&format!(
                "\nDialog \"{}\" is open (it may be showing progress, not asking a question)",
                dialog.title
            ));
        }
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
        if dialog.unread {
            text.push_str(" (a part of it did not answer, so it may say more)");
        }
        if asks {
            text.push('.');
        } else {
            text.push_str(". Do not press its button unless the user asks to cancel.");
        }
    }
    if any_asks {
        text.push_str(
            "\nWhen the task says which answer to give, press that button with InvokeElement \
             (window=<dialog title>, find=<button>, role=button); otherwise ask the user.",
        );
    }
    text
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

/// `limit` as seconds, with a decimal only when it has one: "2s", "2.5s".
fn seconds(limit: Duration) -> String {
    let tenths = (limit.as_millis() + 50) / 100;
    if tenths.is_multiple_of(10) {
        format!("{}s", tenths / 10)
    } else {
        format!("{}.{}s", tenths / 10, tenths % 10)
    }
}

fn lead(waited: Waited, sent: Option<Sent>) -> String {
    let why = match waited {
        Waited::Limit(limit) => format!("The call did not finish within {}", seconds(limit)),
        Waited::Dialog(after) => format!(
            "After {:.1}s the application showed a dialog and answers nothing else until it is \
             answered",
            after.as_secs_f64()
        ),
    };
    let what = match sent {
        Some(Sent::Nothing) => "It had sent nothing yet, and sends nothing more.",
        Some(Sent::Delivered) => {
            "What it sent reached the application, and it sends nothing more; its result was not \
             read: look before repeating it."
        }
        Some(Sent::Unknown) | None => {
            "What it sent may still take effect: look before repeating it."
        }
    };
    format!("{why}, so the call was answered without its result and left running. {what}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_needs_delivery_and_a_new_buttonless_dialog_of_the_target() {
        let mut dialogs = [crate::win32_tree::Dialog {
            handle: 5,
            pid: 7,
            title: "変更の適用中".into(),
            text: String::new(),
            buttons: vec![],
            choices: Vec::new(),
            progress: false,
            unread: false,
        }];
        let sent = Some(Sent::Delivered);
        assert_eq!(
            processing_title(sent, &dialogs, &[7], &[]),
            Some("変更の適用中")
        );
        assert_eq!(
            processing_title(Some(Sent::Unknown), &dialogs, &[7], &[]),
            None
        );
        assert_eq!(processing_title(sent, &dialogs, &[8], &[]), None);
        assert_eq!(processing_title(sent, &dialogs, &[7], &[5]), None);
        dialogs[0].buttons.push("OK".into());
        assert_eq!(processing_title(sent, &dialogs, &[7], &[]), None);
        dialogs[0].buttons.clear();
        dialogs[0].title = "Confirm".into();
        assert_eq!(processing_title(sent, &dialogs, &[7], &[]), None);
    }

    #[test]
    fn limits_read_as_seconds() {
        assert_eq!(seconds(Duration::from_secs(2)), "2s");
        assert_eq!(seconds(Duration::from_millis(2500)), "2.5s");
        assert_eq!(seconds(Duration::from_millis(3020)), "3s");
    }

    #[test]
    fn a_stuck_call_is_answered_within_three_seconds() {
        assert!(BASE_LIMIT + READ_LIMIT <= Duration::from_secs(3));
    }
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

    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_call_says_what_it_sent_and_sends_no_more() {
        let (tx, rx) = std::sync::mpsc::channel();
        let outcome = run(Duration::from_millis(200), move || {
            track_sending();
            assert!(may_send());
            sent(Some(true));
            std::thread::sleep(Duration::from_millis(400));
            tx.send(may_send()).unwrap();
        })
        .await;
        let Outcome::TimedOut(stall) = outcome else {
            panic!("the call should have been answered without its result");
        };
        assert_eq!(stall.sent, Some(Sent::Delivered));
        assert!(stall.text.contains("reached the application"));
        assert!(!rx.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_batch_is_answered_with_the_steps_it_finished() {
        let outcome = run(Duration::from_millis(200), || {
            step_begins("1. Screenshot".into(), false);
            step_ends("1. Screenshot (9 ms): taken", &[(vec![7], "image/png")]);
            step_begins("2. InvokeElement".into(), false);
            std::thread::sleep(Duration::from_millis(400));
        })
        .await;
        let Outcome::TimedOut(stall) = outcome else {
            panic!("the call should have been answered without its result");
        };
        assert!(
            stall.text.contains("1. Screenshot (9 ms): taken")
                && stall.text.contains("2. InvokeElement was under way"),
            "{}",
            stall.text
        );
        assert_eq!(stall.pictures, [(vec![7], "image/png")]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_abandoned_mid_action_may_have_sent_it() {
        let outcome = run(Duration::from_millis(200), || {
            track_sending();
            assert!(may_send());
            std::thread::sleep(Duration::from_millis(400));
        })
        .await;
        let Outcome::TimedOut(stall) = outcome else {
            panic!("the call should have been answered without its result");
        };
        assert_eq!(stall.sent, Some(Sent::Unknown));
    }

    #[test]
    fn processes_of_a_call_that_ended_first_are_not_kept() {
        let call = Call {
            id: u64::MAX,
            abandoned: AtomicBool::new(true),
            involved: Mutex::new(Vec::new()),
            headed: AtomicBool::new(false),
            progress: Mutex::new(None),
            steps: Mutex::default(),
            waits_out_progress: AtomicBool::new(false),
        };
        end(&call);
        stall(call.id, [u32::MAX - 1]);
        assert!(!is_stalled(u32::MAX - 1));

        let call = Call {
            id: u64::MAX - 1,
            abandoned: AtomicBool::new(true),
            involved: Mutex::new(Vec::new()),
            headed: AtomicBool::new(false),
            progress: Mutex::new(None),
            steps: Mutex::default(),
            waits_out_progress: AtomicBool::new(false),
        };
        stall(call.id, [u32::MAX - 2]);
        assert!(is_stalled(u32::MAX - 2));
        end(&call);
        assert!(!is_stalled(u32::MAX - 2));
    }

    #[test]
    fn describe_stall_dialogs_does_not_prompt_to_cancel_progress_dialog() {
        let cancel_only = crate::win32_tree::Dialog {
            handle: 0,
            pid: 7,
            title: "Data transfer [sending]".to_string(),
            text: "Sending data...".to_string(),
            buttons: vec!["Cancel".to_string()],
            choices: Vec::new(),
            progress: false,
            unread: false,
        };
        let text = describe_stall_dialogs(&[cancel_only]);
        assert!(text.contains("may be showing progress"), "{text}");
        assert!(!text.contains("waiting for an answer"), "{text}");
        assert!(!text.contains("press that button"), "{text}");

        let question = crate::win32_tree::Dialog {
            handle: 0,
            pid: 7,
            title: "Confirm".to_string(),
            text: "Overwrite?".to_string(),
            buttons: vec!["OK".to_string(), "Cancel".to_string()],
            choices: Vec::new(),
            progress: false,
            unread: false,
        };
        let text = describe_stall_dialogs(&[question]);
        assert!(text.contains("waiting for an answer"), "{text}");
        assert!(text.contains("press that button"), "{text}");
    }
}
