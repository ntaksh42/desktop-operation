//! What the tools do when the window they were told about is gone.
//!
//! A capture is a description of a moment. By the time the caller acts on it
//! the application may have closed the window, crashed, or replaced it — and
//! the element ids still look perfectly valid. Acting on them then has to
//! fail in a way the caller can understand, not click through to whatever
//! took the window's place.

#![cfg(target_os = "windows")]

mod harness;

use std::time::Duration;

use harness::{BUTTON_TEXT, MODAL_BUTTON_TEXT, MODAL_TITLE, TestApp, desktop_lock, layout};

use desktop_operation::delivery::Disposition;
use desktop_operation::params::{BoolOrString, ListOrString};
use desktop_operation::state::{self, ElementNode};
use desktop_operation::tools::click::{ClickParams, click};
use desktop_operation::tools::invoke_element::{InvokeElementParams, act, invoke_element};
use desktop_operation::tools::snapshot::{SnapshotParams, snapshot};
use desktop_operation::tools::typing::{TypeParams, type_text};
use desktop_operation::window;

/// Captures the harness and returns the button's node, then lets the caller
/// close the window before acting on it.
fn capture_button(app: &TestApp) -> ElementNode {
    snapshot(&SnapshotParams {
        use_vision: Some(BoolOrString::Bool(false)),
        ..Default::default()
    })
    .expect("Snapshot failed");
    let published = state::current_state().expect("Snapshot published no state");
    published
        .interactive_nodes
        .iter()
        .find(|node| node.owner_handle == app.hwnd() && node.name == BUTTON_TEXT)
        .cloned()
        .unwrap_or_else(|| panic!("the button was not captured"))
}

/// Waits until the window is really gone from the desktop.
fn wait_until_gone(handle: isize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !window::list_current_windows()
            .iter()
            .any(|candidate| candidate.handle == handle)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Invoking an element whose window has closed has to say the window is
/// gone, not report success or reach for whatever is at those coordinates.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn invoking_into_a_closed_window_is_refused() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Invoke");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    let button = capture_button(&app);
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    let error = invoke_element(InvokeElementParams {
        element_id: Some(button.element_id),
        fallback_to_click: None,
        ..Default::default()
    })
    .expect_err("invoking into a closed window should fail");
    assert!(
        error.to_lowercase().contains("closed")
            || error.to_lowercase().contains("window")
            || error.to_lowercase().contains("matched 0"),
        "the refusal should explain the window is gone: {error}"
    );
}

/// The coordinate fallback must not paper over it: those coordinates now
/// belong to whatever is behind.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn the_click_fallback_into_a_closed_window_is_refused() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Fallback");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    let button = capture_button(&app);
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    let error = invoke_element(InvokeElementParams {
        element_id: Some(button.element_id),
        fallback_to_click: Some(BoolOrString::Bool(true)),
        ..Default::default()
    })
    .expect_err("the fallback should not click into a closed window");
    assert!(
        error.to_lowercase().contains("closed") || error.to_lowercase().contains("window"),
        "the refusal should explain the window is gone: {error}"
    );
}

/// Clicking by label has the same obligation.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn clicking_a_label_from_a_closed_window_is_refused() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Click");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    let button = capture_button(&app);
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    let error = click(ClickParams {
        window: None,
        loc: None,
        label: Some(button.element_id as i64),
        button: None,
        clicks: Some(1),
        modifier: None,
    })
    .expect_err("clicking into a closed window should fail");
    assert!(
        error.to_lowercase().contains("closed") || error.to_lowercase().contains("window"),
        "the refusal should explain the window is gone: {error}"
    );
}

/// Typing has to refuse too — text sent to a closed window's coordinates
/// lands in whatever now has focus, which could be anything.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn typing_into_a_closed_window_is_refused() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Type");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    snapshot(&SnapshotParams {
        use_vision: Some(BoolOrString::Bool(false)),
        ..Default::default()
    })
    .expect("Snapshot failed");
    let published = state::current_state().expect("no state");
    let edit = published
        .interactive_nodes
        .iter()
        .find(|node| node.owner_handle == app.hwnd() && node.control_type == "edit")
        .cloned()
        .expect("no edit control was captured");
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    let error = type_text(TypeParams {
        named_target: Default::default(),
        text: "text with nowhere to go".to_string(),
        loc: None,
        label: Some(edit.element_id as i64),
        clear: Some(BoolOrString::Bool(false)),
        caret_position: None,
        report_text: None,
        press_enter: None,
    })
    .expect_err("typing into a closed window should fail");
    assert!(
        error.to_lowercase().contains("closed") || error.to_lowercase().contains("window"),
        "the refusal should explain the window is gone: {error}"
    );
}

/// A coordinate click carries no window identity, so it stays a raw click —
/// the tool cannot know the window it was aimed at has gone, and must not
/// pretend otherwise.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_coordinate_click_is_still_delivered_after_the_window_closes() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Coordinates");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    let (x, y) = app.center_of(layout::BUTTON);
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    // This is allowed to succeed: the caller asked for a point, not an
    // element, and the point is still a point.
    click(ClickParams {
        window: None,
        loc: Some(ListOrString::List(vec![x, y])),
        label: None,
        button: None,
        clicks: Some(1),
        modifier: None,
    })
    .expect("a coordinate click should not be blocked by an unrelated closure");
}

/// A capture taken while nothing of the app remains must not carry its
/// elements forward.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_new_capture_drops_the_closed_windows_elements() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Capture");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    let _ = capture_button(&app);
    let handle = app.hwnd();

    drop(app);
    assert!(wait_until_gone(handle), "the window did not close");

    snapshot(&SnapshotParams {
        scope: Some(desktop_operation::tools::snapshot::SnapshotScope::All),
        use_vision: Some(BoolOrString::Bool(false)),
        timeout_ms: Some(20_000),
        ..Default::default()
    })
    .expect("Snapshot failed");
    let published = state::current_state().expect("no state");
    assert!(
        !published
            .interactive_nodes
            .iter()
            .any(|node| node.owner_handle == handle),
        "a fresh capture still lists the closed window's controls"
    );
}

/// Pressing a window's close button is answered by the window going: the
/// response says it closed and counts that as the press having worked.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn pressing_the_close_button_reports_the_window_closed() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Close Button");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");
    capture_button(&app);
    let handle = app.hwnd();
    let close = state::current_state()
        .expect("Snapshot published no state")
        .interactive_nodes
        .into_iter()
        .find(|node| {
            window::root_window(node.owner_handle) == handle
                && node.control_type == "button"
                && node.automation_id == "Close"
        })
        .expect("the title bar's close button was not captured");

    let outcome = desktop_operation::tools::invoke_element::act(InvokeElementParams {
        element_id: Some(close.element_id),
        ..Default::default()
    })
    .unwrap_or_else(|refused| panic!("the press was refused: {}", refused.message))
    .observe();
    assert!(outcome.ok, "{}", outcome.message);
    assert!(
        outcome.message.contains("The window ") && outcome.message.contains(" closed."),
        "{}",
        outcome.message
    );
    assert_eq!(
        outcome.disposition,
        desktop_operation::delivery::Disposition::DeliveredVerified,
        "{}",
        outcome.message
    );
    assert!(wait_until_gone(handle), "the window did not close");
}

#[test]
#[ignore = "requires a Windows desktop session; run with --ignored"]
fn an_open_dialog_and_a_stale_dialog_id_do_not_confirm_delivery() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("Vanishing Modal Owner");
    let modal = app
        .show_modal(Duration::from_secs(3))
        .expect("the modal dialog never appeared");

    // The fixture's button leaves the dialog up.
    let outcome = act(InvokeElementParams {
        window: Some(MODAL_TITLE.into()),
        find: Some(MODAL_BUTTON_TEXT.into()),
        role: Some("button".into()),
        report_text: Some(BoolOrString::Bool(false)),
        ..Default::default()
    })
    .unwrap_or_else(|refused| panic!("the press was refused: {}", refused.message))
    .observe();
    assert!(window::is_shown(modal));
    assert_eq!(outcome.disposition, Disposition::DeliveredUnverified);
    let element_id = outcome.data["elements"][0]["element_id"]
        .as_u64()
        .expect("the pressed button has no id");

    app.close_modal();
    assert!(wait_until_gone(modal), "the dialog did not close");
    let params = InvokeElementParams {
        element_id: Some(element_id),
        ..Default::default()
    };
    let outcome = match act(params) {
        Ok(acted) => acted.observe(),
        Err(refused) => refused,
    };
    assert_eq!(outcome.disposition, Disposition::NotDelivered);
}
