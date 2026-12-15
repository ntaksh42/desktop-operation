//! A Snapshot step and its immediate verification describe one observation.
//! Counting capture generations detects a second provider walk without relying
//! on a wall-clock threshold or adding test instrumentation to production.
#![cfg(target_os = "windows")]

mod harness;

use desktop_operation::state;
use desktop_operation::tools::sequence::{SequenceParams, sequence};
use harness::{BUTTON_TEXT, CHECKBOX_TEXT, TestApp, desktop_lock};
use serde_json::json;
use std::time::Instant;

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn snapshot_and_its_verification_read_the_window_once() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence observation");
    let query = format!("pid:{} Sequence observation", std::process::id());
    let params: SequenceParams = serde_json::from_value(json!({"steps": [{
        "tool": "Snapshot", "window": query,
        "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 1}
    }]}))
    .unwrap();
    let report = sequence(params).expect("the visible button must verify");
    assert!(report.contains(BUTTON_TEXT), "{report}");
    assert!(report.contains("verified:"), "{report}");
    let captured = state::current_state().expect("Snapshot must publish its ids");
    assert!(
        captured
            .interactive_nodes
            .iter()
            .any(|node| node.name == BUTTON_TEXT)
    );
    assert_eq!(
        state::next_generation().wrapping_sub(captured.generation),
        1,
        "verification walked the provider again instead of using the Snapshot it verifies"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn narrowing_the_report_does_not_narrow_verification() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence narrowed observation");
    let query = format!("pid:{} Sequence narrowed observation", std::process::id());
    let report = sequence(
        serde_json::from_value(json!({"steps": [{
            "tool": "Snapshot", "window": query, "find": CHECKBOX_TEXT,
            "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 1}
        }]}))
        .unwrap(),
    )
    .unwrap();
    assert!(
        report.contains(CHECKBOX_TEXT) && report.contains("verified:"),
        "{report}"
    );
    let captured = state::current_state().unwrap();
    assert_eq!(
        state::next_generation().wrapping_sub(captured.generation),
        1
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn verification_after_a_wait_reads_again() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence observation after wait");
    let query = format!("pid:{} Sequence observation after wait", std::process::id());
    let report = sequence(
        serde_json::from_value(json!({"steps": [{
            "tool": "Snapshot", "window": query,
            "until": {"condition": "window_open", "window_name": query},
            "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 1}
        }]}))
        .unwrap(),
    )
    .unwrap();
    assert!(report.contains("verified:"), "{report}");
    let captured = state::current_state().unwrap();
    assert_eq!(
        state::next_generation().wrapping_sub(captured.generation),
        2,
        "a wait must invalidate the earlier observation for verification"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_missing_match_is_not_verified_from_an_incompatible_snapshot() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence metadata observation");
    let query = format!("pid:{} Sequence metadata observation", std::process::id());
    let report = sequence(serde_json::from_value(json!({"steps": [{
        "tool": "Snapshot", "window": query, "use_ui_tree": false,
        "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 0, "timeout": 0.15}
    }]})).unwrap()).expect_err("a metadata-only Snapshot cannot prove that a visible button is absent");
    assert!(
        report.contains("expected 0, last complete count 1"),
        "{report}"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_count_mismatch_still_retries_and_stops_the_batch() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence mismatched observation");
    let query = format!("pid:{} Sequence mismatched observation", std::process::id());
    let report = sequence(serde_json::from_value(json!({"steps": [{
        "tool": "Snapshot", "window": query,
        "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 2, "timeout": 0.15}
    }, {"tool": "Pause", "ms": 0}]})).unwrap()).expect_err("one button is not two");
    assert!(
        report.contains("expected 2, last complete count 1"),
        "{report}"
    );
    assert!(report.contains("steps 2-2 were not run"), "{report}");
    let captured = state::current_state().unwrap();
    assert!(
        state::next_generation().wrapping_sub(captured.generation) >= 2,
        "a mismatched observation must not replace fresh verification attempts"
    );
}

#[test]
#[ignore = "timing-sensitive; requires an interactive Windows desktop session"]
fn snapshot_verification_latency() {
    let _desktop = desktop_lock();
    let _app = TestApp::launch_behind("Sequence timing");
    let query = format!("pid:{} Sequence timing", std::process::id());
    let request = json!({"steps": [{
        "tool": "Snapshot", "window": query,
        "verify": {"window": query, "find": BUTTON_TEXT, "role": "button", "count": 1}
    }]});
    let mut times = Vec::new();
    for sample in 0..24 {
        let start = Instant::now();
        let report = sequence(serde_json::from_value(request.clone()).unwrap()).unwrap();
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        assert!(
            report.contains(BUTTON_TEXT) && report.contains("verified:"),
            "{report}"
        );
        if sample >= 3 {
            times.push(elapsed);
        }
    }
    times.sort_by(f64::total_cmp);
    eprintln!(
        "Sequence Snapshot+verify: samples=21 median_ms={:.3} p90_ms={:.3}",
        times[10], times[18]
    );
}
