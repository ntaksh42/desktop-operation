//! Whether an action tool's input reached the application, so that a caller
//! knows whether repeating the call is safe.
//!
//! A tool runs on one thread from start to finish. The places that send
//! something to an application ([`attempt`]) and the places that read the
//! result back ([`observed`]) record it here, and [`track`] turns that record
//! and the tool's result into a [`Disposition`].

use std::cell::Cell;
use std::time::Instant;

use serde::Serialize;

use crate::semantic::{NOT_SENT, WAS_SENT};

/// What became of a call's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Nothing reached the application. Repeating the call is safe.
    NotDelivered,
    /// It reached the application and the result was read back.
    DeliveredVerified,
    /// It reached the application; the result was not read back, or did not
    /// show what was asked for.
    DeliveredUnverified,
    /// Some of a call's actions reached the application before one failed.
    PartiallyDelivered,
    /// It may or may not have reached the application.
    DeliveryUncertain,
}

impl Disposition {
    pub fn name(self) -> &'static str {
        match self {
            Self::NotDelivered => "not_delivered",
            Self::DeliveredVerified => "delivered_verified",
            Self::DeliveredUnverified => "delivered_unverified",
            Self::PartiallyDelivered => "partially_delivered",
            Self::DeliveryUncertain => "delivery_uncertain",
        }
    }

    /// Whether the same call can be made again without doing anything twice.
    pub fn retry_safe(self) -> bool {
        self == Self::NotDelivered
    }

    /// The line a tool's text starts with.
    pub fn line(self) -> String {
        format!(
            "disposition: {} (retry: {})",
            self.name(),
            if self.retry_safe() { "safe" } else { "unsafe" }
        )
    }

    /// The same as data, for `structuredContent`.
    pub fn data(self) -> serde_json::Value {
        serde_json::json!({
            "disposition": self.name(),
            "retry_safe": self.retry_safe(),
        })
    }

    /// Judges a finished call from its result and what was recorded while it
    /// ran.
    fn judge(result: &Result<String, String>, record: Record) -> Self {
        match result {
            Ok(_) if record.attempts == 0 => Self::NotDelivered,
            Ok(_) if record.confirmed && !record.unconfirmed => Self::DeliveredVerified,
            Ok(_) => Self::DeliveredUnverified,
            Err(error) => {
                let error = error.trim_end();
                // An error names what became of the last action only; the
                // ones before it went out.
                let earlier_sent = record.attempts > 1;
                if error.ends_with(NOT_SENT) || record.attempts == 0 {
                    if earlier_sent {
                        Self::PartiallyDelivered
                    } else {
                        Self::NotDelivered
                    }
                } else if error.ends_with(WAS_SENT) {
                    Self::DeliveredUnverified
                } else {
                    // MAYBE_SENT, or an error that does not say.
                    Self::DeliveryUncertain
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Record {
    /// Actions that were started. Each may have reached the application.
    attempts: u32,
    /// Some action's result was read back and showed what was asked for.
    confirmed: bool,
    /// Some action's result was not read back, or showed something else.
    unconfirmed: bool,
    /// When the latest action had gone out in full, where its sender says so.
    landed: Option<Instant>,
    /// The application was seen to be through with the latest action.
    answered: bool,
}

thread_local! {
    static RECORD: Cell<Option<Record>> = const { Cell::new(None) };
}

fn update(change: impl FnOnce(&mut Record)) {
    RECORD.with(|cell| {
        if let Some(mut record) = cell.get() {
            change(&mut record);
            cell.set(Some(record));
        }
    });
}

/// Records that an action is about to go out. Call it before anything that can
/// reach an application: an input event, a UI Automation pattern call, a
/// window message, a process launch.
pub fn attempt() {
    update(|record| {
        record.attempts += 1;
        record.landed = None;
        record.answered = false;
    });
}

/// Records that the action under way has gone out in full. A sender that does
/// not say so leaves the time of the latest input unknown.
pub fn landed() {
    update(|record| record.landed = Some(Instant::now()));
}

/// When the latest input of the running call had gone out, if that is known.
pub fn latest_input() -> Option<Instant> {
    RECORD.with(|cell| cell.get().and_then(|record| record.landed))
}

/// Records that the application was seen to take the latest action and to be
/// through with it, so that nothing of it is left to wait for.
pub fn answered() {
    update(|record| record.answered = true);
}

/// Whether the latest action of the running call was [`answered`].
pub fn latest_answered() -> bool {
    RECORD.with(|cell| cell.get().is_some_and(|record| record.answered))
}

/// How many actions the running call has started so far.
pub fn attempts() -> u32 {
    RECORD.with(|cell| cell.get().map_or(0, |record| record.attempts))
}

/// [`attempt`] for input that replaces an earlier way that sent nothing: the
/// two are one attempt, so that a failure of both still reads as not sent.
pub fn attempt_instead() {
    update(|record| {
        record.attempts = record.attempts.max(1);
        record.landed = None;
        record.answered = false;
    });
}

/// Records whether the result of an action was read back and showed what was
/// asked for.
pub fn observed(confirmed: bool) {
    update(|record| {
        if confirmed {
            record.confirmed = true;
        } else {
            record.unconfirmed = true;
        }
    });
}

/// Records that the result of an action [`observed`] without one showed after
/// all, and with it that those before it took, which had to come first.
pub fn seen_after_all() {
    update(|record| {
        record.confirmed = true;
        record.unconfirmed = false;
    });
}

/// Where the record of the running call stands, for [`seen_since`].
#[derive(Debug, Clone, Copy)]
pub struct Mark {
    attempts: u32,
    unconfirmed: bool,
}

/// Notes where the record stands before an action of a call that takes
/// several.
pub fn mark() -> Mark {
    let record = RECORD.with(Cell::get).unwrap_or_default();
    Mark {
        attempts: record.attempts,
        unconfirmed: record.unconfirmed,
    }
}

/// Records that what was sent since `mark` showed its result after all. What
/// went out before it stays as it was. Says whether anything was sent.
pub fn seen_since(mark: Mark) -> bool {
    let sent = attempts() > mark.attempts;
    if sent {
        update(|record| {
            record.confirmed = true;
            record.unconfirmed = mark.unconfirmed;
        });
    }
    sent
}

/// Records what a UI Automation action did: an element that was in the
/// requested state already was sent nothing, and a state read back, a window
/// that opened or a dialog that waits all answer the action.
pub fn performed(performed: &crate::semantic::Performed) {
    if performed.already {
        update(|record| record.attempts = record.attempts.saturating_sub(1));
    }
    observed(performed.state.is_some() || performed.blocked || !performed.opened.is_empty());
}

/// Runs one action of a call that takes several, and judges what became of
/// that one alone. The call's own record counts it like any other.
pub fn track_part(
    part: impl FnOnce() -> Result<String, String>,
) -> (Result<String, String>, Disposition) {
    let Some(outer) = RECORD.with(|cell| cell.replace(Some(Record::default()))) else {
        RECORD.with(|cell| cell.set(None));
        return track(part);
    };
    struct Merge(Record);
    impl Drop for Merge {
        fn drop(&mut self) {
            let part = RECORD.with(Cell::get).unwrap_or_default();
            let mut whole = self.0;
            whole.attempts += part.attempts;
            whole.confirmed |= part.confirmed;
            whole.unconfirmed |= part.unconfirmed;
            if part.attempts > 0 {
                whole.landed = part.landed;
                whole.answered = part.answered;
            }
            RECORD.with(|cell| cell.set(Some(whole)));
        }
    }
    let _merge = Merge(outer);
    let result = part();
    let record = RECORD.with(Cell::get).unwrap_or_default();
    let disposition = Disposition::judge(&result, record);
    (result, disposition)
}

/// Runs `tool` and judges what became of its input.
pub fn track(
    tool: impl FnOnce() -> Result<String, String>,
) -> (Result<String, String>, Disposition) {
    struct Restore(Option<Record>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECORD.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(RECORD.with(|cell| cell.replace(Some(Record::default()))));
    let result = tool();
    let record = RECORD.with(Cell::get).unwrap_or_default();
    let disposition = Disposition::judge(&result, record);
    (result, disposition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::MAYBE_SENT;

    fn run(tool: impl FnOnce() -> Result<String, String>) -> Disposition {
        track(tool).1
    }

    #[test]
    fn the_time_of_an_input_is_known_only_once_it_went_out() {
        let _ = track(|| {
            assert!(latest_input().is_none());
            attempt();
            assert!(latest_input().is_none());
            landed();
            assert!(latest_input().is_some());
            assert!(!latest_answered());
            answered();
            assert!(latest_answered());
            attempt();
            assert!(latest_input().is_none());
            assert!(!latest_answered());
            Ok(String::new())
        });
        assert!(latest_input().is_none());
    }

    #[test]
    fn a_call_that_sent_nothing_is_safe_to_repeat() {
        assert_eq!(
            run(|| Err("bad argument".into())),
            Disposition::NotDelivered
        );
        assert_eq!(
            run(|| Ok("nothing to do".into())),
            Disposition::NotDelivered
        );
        assert!(Disposition::NotDelivered.retry_safe());
    }

    #[test]
    fn an_error_after_sending_is_uncertain_unless_it_says_otherwise() {
        let failed = |error: String| {
            run(move || {
                attempt();
                Err(error)
            })
        };
        assert_eq!(
            failed("SendInput failed".into()),
            Disposition::DeliveryUncertain
        );
        assert_eq!(
            failed(format!("Refused. {NOT_SENT}")),
            Disposition::NotDelivered
        );
        assert_eq!(
            failed(format!("No. {WAS_SENT}")),
            Disposition::DeliveredUnverified
        );
        assert_eq!(
            failed(format!("Hm. {MAYBE_SENT}")),
            Disposition::DeliveryUncertain
        );
        assert!(!Disposition::DeliveryUncertain.retry_safe());
    }

    #[test]
    fn a_refusal_after_earlier_actions_went_out_is_partial() {
        let disposition = run(|| {
            attempt();
            attempt();
            Err(format!("Completed 1 of 2 selections: Refused. {NOT_SENT}"))
        });
        assert_eq!(disposition, Disposition::PartiallyDelivered);
    }

    #[test]
    fn a_part_is_judged_alone_and_counted_in_the_whole() {
        let mut parts = Vec::new();
        let whole = run(|| {
            for confirmed in [true, false] {
                let (result, disposition) = track_part(|| {
                    attempt();
                    observed(confirmed);
                    Ok(String::new())
                });
                parts.push(disposition);
                result?;
            }
            let (_, read) = track_part(|| Err(format!("No such window. {NOT_SENT}")));
            parts.push(read);
            assert_eq!(attempts(), 2);
            Ok(String::new())
        });
        assert_eq!(
            parts,
            [
                Disposition::DeliveredVerified,
                Disposition::DeliveredUnverified,
                Disposition::NotDelivered
            ]
        );
        assert_eq!(whole, Disposition::DeliveredUnverified);
    }

    #[test]
    fn a_result_seen_later_confirms_its_own_action_only() {
        let batch = |first: bool| {
            run(move || {
                let _ = track_part(|| {
                    attempt();
                    observed(first);
                    Ok(String::new())
                });
                let before = mark();
                let _ = track_part(|| {
                    attempt();
                    observed(false);
                    Ok(String::new())
                });
                assert!(seen_since(before));
                assert!(!seen_since(mark()));
                Ok(String::new())
            })
        };
        assert_eq!(batch(true), Disposition::DeliveredVerified);
        assert_eq!(batch(false), Disposition::DeliveredUnverified);
    }

    #[test]
    fn verified_needs_every_action_read_back() {
        let ok = |confirms: &'static [bool]| {
            run(move || {
                for &confirmed in confirms {
                    attempt();
                    observed(confirmed);
                }
                Ok(String::new())
            })
        };
        assert_eq!(ok(&[true, true]), Disposition::DeliveredVerified);
        assert_eq!(ok(&[true, false]), Disposition::DeliveredUnverified);
        assert_eq!(
            run(|| {
                attempt();
                Ok(String::new())
            }),
            Disposition::DeliveredUnverified
        );
    }

    #[test]
    fn records_outside_a_tracked_call_are_ignored() {
        attempt();
        observed(true);
        assert_eq!(run(|| Ok(String::new())), Disposition::NotDelivered);
    }
}
