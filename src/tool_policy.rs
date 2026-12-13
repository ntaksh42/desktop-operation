//! Cross-cutting tool configuration and audit logging.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, TryLockError};
use std::time::Duration;

use crate::deadline::{self, Call};

static AUDIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static INPUT_LOCK: Mutex<()> = Mutex::new(());
/// The call holding the input lock, when it runs under `deadline::run`.
static INPUT_HOLDER: Mutex<Option<Arc<Call>>> = Mutex::new(None);
/// Taken by the tests that hold the input lock, so that one leaving a call
/// stuck with it does not let the others' calls past it.
#[cfg(test)]
pub(crate) static SERIAL_TESTS: Mutex<()> = Mutex::new(());
/// Processes whose reaction to an action is still being read, with the call
/// reading it.
static OBSERVED: Mutex<Vec<(u32, Option<Arc<Call>>)>> = Mutex::new(Vec::new());
static OBSERVED_LESS: Condvar = Condvar::new();

/// How often a call waiting on another rechecks whether that one was abandoned.
const ABANDON_POLL: Duration = Duration::from_millis(50);

fn abandoned(call: &Option<Arc<Call>>) -> bool {
    call.as_ref().is_some_and(|call| call.is_abandoned())
}

/// Serialize complete MCP input operations, without locking their nested helpers.
///
/// A call holding the lock past its limit is stuck in an application, not
/// sending input, so the calls after it go ahead without the lock: one of
/// them may be what answers the dialog it waits on.
pub fn with_input_lock<T>(operation: impl FnOnce() -> T) -> T {
    loop {
        let guard = match INPUT_LOCK.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(_guard) = guard {
            *INPUT_HOLDER.lock().unwrap_or_else(PoisonError::into_inner) = deadline::current();
            struct Release;
            impl Drop for Release {
                fn drop(&mut self) {
                    *INPUT_HOLDER.lock().unwrap_or_else(PoisonError::into_inner) = None;
                }
            }
            let _release = Release;
            return operation();
        }
        if abandoned(&INPUT_HOLDER.lock().unwrap_or_else(PoisonError::into_inner)) {
            return operation();
        }
        std::thread::sleep(ABANDON_POLL);
    }
}

/// Keeps other calls from acting on some processes until it is dropped, so that
/// what they change is not taken for the result of the action being read. It
/// is taken under the input lock and outlives it: a call that waits for one
/// application's answer does not hold up calls to the others.
#[derive(Debug)]
pub struct Observation(Vec<u32>, Option<Arc<Call>>);

impl Observation {
    pub fn begin(processes: Vec<u32>) -> Self {
        let call = deadline::current();
        processes
            .iter()
            .for_each(|&process| deadline::involve(process));
        OBSERVED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(processes.iter().map(|&process| (process, call.clone())));
        Self(processes, call)
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let mut observed = OBSERVED.lock().unwrap_or_else(PoisonError::into_inner);
        for process in &self.0 {
            if let Some(index) = observed.iter().position(|(known, call)| {
                known == process
                    && match (call, &self.1) {
                        (Some(call), Some(mine)) => Arc::ptr_eq(call, mine),
                        (None, None) => true,
                        _ => false,
                    }
            }) {
                observed.swap_remove(index);
            }
        }
        OBSERVED_LESS.notify_all();
    }
}

/// Waits until `process` may be acted on, or with `None` every process, for
/// input that can reach any of them. A call abandoned past its limit holds
/// up nothing.
pub fn wait_for_observers(process: Option<u32>) {
    let mut observed = OBSERVED.lock().unwrap_or_else(PoisonError::into_inner);
    while observed
        .iter()
        .any(|(known, call)| process.is_none_or(|process| *known == process) && !abandoned(call))
    {
        observed = OBSERVED_LESS
            .wait_timeout(observed, ABANDON_POLL)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

#[derive(Debug)]
pub struct ToolCall {
    name: &'static str,
    started: std::time::Instant,
    finished: bool,
    _badge: crate::badge::BadgeGuard,
}

impl ToolCall {
    pub fn begin(name: &'static str) -> Result<Self, String> {
        if tool_is_disabled(name) {
            write_audit(name, false, None);
            return Err(format!("Tool '{name}' is disabled by configuration."));
        }
        Ok(Self {
            name,
            started: std::time::Instant::now(),
            finished: false,
            _badge: crate::badge::begin(name),
        })
    }

    pub fn finish(mut self, ok: bool) {
        write_audit(self.name, ok, Some(self.started.elapsed()));
        self.finished = true;
    }
}

impl Drop for ToolCall {
    fn drop(&mut self) {
        if !self.finished {
            write_audit(self.name, false, Some(self.started.elapsed()));
        }
    }
}

pub fn tool_is_disabled(name: &str) -> bool {
    std::env::var("WINDOWS_MCP_DISABLED_TOOLS")
        .ok()
        .is_some_and(|configured| {
            configured
                .split(',')
                .map(str::trim)
                .any(|candidate| candidate.eq_ignore_ascii_case(name))
        })
}

/// `took` is missing for a call that was refused before it began.
fn write_audit(tool: &str, ok: bool, took: Option<std::time::Duration>) {
    let Ok(path) = std::env::var("WINDOWS_MCP_AUDIT_LOG") else {
        return;
    };
    let Ok(_lock) = AUDIT_LOCK.get_or_init(|| Mutex::new(())).lock() else {
        return;
    };
    let record = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "session": crate::badge::session_label(),
        "tool": tool,
        "ok": ok,
        "duration_ms": took.map(|took| took.as_millis() as u64),
    });
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{record}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_operations_do_not_overlap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _serial = SERIAL_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        // A call another test left stuck may still be letting go of the lock.
        while matches!(INPUT_LOCK.try_lock(), Err(TryLockError::WouldBlock)) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let active = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    with_input_lock(|| {
                        assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        assert_eq!(active.fetch_sub(1, Ordering::SeqCst), 1);
                    })
                });
            }
        });
    }

    #[test]
    fn an_observed_process_is_not_acted_on_and_others_are() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // No real process has these ids.
        let (observed, other) = (u32::MAX, u32::MAX - 1);
        let observation = Observation::begin(vec![observed]);
        wait_for_observers(Some(other));
        let ended = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for process in [Some(observed), None] {
                let ended = &ended;
                scope.spawn(move || {
                    wait_for_observers(process);
                    assert!(ended.load(Ordering::SeqCst));
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            ended.store(true, Ordering::SeqCst);
            drop(observation);
        });
    }

    #[test]
    fn disabled_names_are_case_insensitive_and_trimmed() {
        unsafe { std::env::set_var("WINDOWS_MCP_DISABLED_TOOLS", " Click,SCROLL ") };
        assert!(tool_is_disabled("click"));
        assert!(tool_is_disabled("Scroll"));
        assert!(!tool_is_disabled("Move"));
        unsafe { std::env::remove_var("WINDOWS_MCP_DISABLED_TOOLS") };
    }

    #[test]
    fn audit_log_contains_only_required_fields() {
        let path = std::env::temp_dir().join(format!(
            "desktop-operation-audit-test-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        unsafe { std::env::set_var("WINDOWS_MCP_AUDIT_LOG", &path) };
        ToolCall::begin("CursorPosition").unwrap().finish(true);
        unsafe { std::env::remove_var("WINDOWS_MCP_AUDIT_LOG") };

        let line = std::fs::read_to_string(&path).unwrap();
        let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(record["tool"], "CursorPosition");
        assert_eq!(record["ok"], true);
        assert!(record["ts"].is_string());
        assert!(record["session"].is_string());
        assert!(record["duration_ms"].is_u64());
        assert_eq!(record.as_object().unwrap().len(), 5);
        std::fs::remove_file(path).unwrap();
    }
}
