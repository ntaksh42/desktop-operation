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
pub const BASE_LIMIT: Duration = Duration::from_secs(20);

/// One tool call running on a blocking thread.
#[derive(Debug)]
pub struct Call {
    id: u64,
    abandoned: AtomicBool,
}

impl Call {
    /// Whether the call outlived its limit and was answered without it.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Call>>> = const { RefCell::new(None) };
}

/// The call this thread is running, when it runs one under [`run`].
pub fn current() -> Option<Arc<Call>> {
    CURRENT.with(|current| current.borrow().clone())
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

/// Runs `work` on a blocking thread and waits for it up to `limit`.
pub async fn run<R: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> R + Send + 'static,
) -> Outcome<R> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let call = Arc::new(Call {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        abandoned: AtomicBool::new(false),
    });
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
    match tokio::time::timeout(limit, task).await {
        Ok(Ok(result)) => Outcome::Done(result),
        Ok(Err(error)) => Outcome::Panicked(error.to_string()),
        Err(_) => {
            call.abandoned.store(true, Ordering::Release);
            let id = call.id;
            let stall = tokio::task::spawn_blocking(move || Stall::read(limit, id))
                .await
                .unwrap_or_else(|_| Stall::without_dialogs(limit));
            Outcome::TimedOut(stall)
        }
    }
}

/// What the desktop showed when a call was abandoned.
pub struct Stall {
    pub text: String,
    /// A picture of the first dialog found.
    pub png: Option<Vec<u8>>,
}

impl Stall {
    fn without_dialogs(limit: Duration) -> Self {
        Self {
            text: format!(
                "{} No dialog was found; Screenshot shows what the application is doing.",
                lead(limit)
            ),
            png: None,
        }
    }

    fn read(limit: Duration, call: u64) -> Self {
        let dialogs = crate::win32_tree::dialogs();
        stall(call, dialogs.iter().map(|dialog| dialog.pid));
        if dialogs.is_empty() {
            return Self::without_dialogs(limit);
        }
        let mut text = lead(limit);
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
        let png = dialogs.first().and_then(|dialog| {
            let (image, _, _) = crate::capture::capture_window_bounded(dialog.handle).ok()?;
            crate::tools::screenshot::encode_png(&image).ok()
        });
        Self { text, png }
    }
}

fn lead(limit: Duration) -> String {
    format!(
        "The call did not finish within {}s, so it was answered without its result and left \
         running. What it sent may still take effect: look before repeating it.",
        limit.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_policy::{Observation, wait_for_observers, with_input_lock};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_past_its_limit_holds_up_no_other() {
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
        };
        end(&call);
        stall(call.id, [u32::MAX - 1]);
        assert!(!is_stalled(u32::MAX - 1));

        let call = Call {
            id: u64::MAX - 1,
            abandoned: AtomicBool::new(true),
        };
        stall(call.id, [u32::MAX - 2]);
        assert!(is_stalled(u32::MAX - 2));
        end(&call);
        assert!(!is_stalled(u32::MAX - 2));
    }
}
