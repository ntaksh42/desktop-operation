//! `WaitFor`'s conditions, against a window that actually changes.
//!
//! The unit tests cover parameter validation and alias resolution; what they
//! cannot cover is whether each condition sees the live desktop correctly.
//! A condition that never fires turns every call into a timeout, and one that
//! fires too eagerly returns before the UI is ready — both are silent.

#![cfg(target_os = "windows")]

mod harness;

use std::time::{Duration, Instant};

use harness::{BUTTON_TEXT, STATUS_TEXT, TestApp, desktop_lock};

use desktop_operation::tools::wait_for::{WaitForParams, wait_for};

fn params(condition: &str, text: Option<&str>) -> WaitForParams {
    WaitForParams {
        condition: condition.to_string(),
        text: text.map(str::to_string),
        window_name: None,
        timeout: Some(6.0),
        interval: Some(0.2),
        use_dom: None,
        ..Default::default()
    }
}

/// A condition that is already true must return promptly, not sit out its
/// whole timeout.
fn assert_satisfied_quickly(result: Result<String, String>, what: &str, elapsed: Duration) {
    let message = result.unwrap_or_else(|error| panic!("{what} was not satisfied: {error}"));
    assert!(
        message.contains("satisfied"),
        "{what}: unexpected message {message}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "{what} took {elapsed:?}; a condition that already holds should return at once"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn element_exists_finds_a_control_by_name() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("WaitFor Element");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    let start = Instant::now();
    let result = wait_for(params("element_exists", Some(BUTTON_TEXT)));
    assert_satisfied_quickly(result, "element_exists", start.elapsed());
}

/// `element_enabled` only matches controls that are actually actionable.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn element_enabled_matches_an_enabled_control() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("WaitFor Enabled");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    let start = Instant::now();
    let result = wait_for(params("element_enabled", Some(BUTTON_TEXT)));
    assert_satisfied_quickly(result, "element_enabled", start.elapsed());
}

/// `text_exists` searches the window's readable text, which is what the
/// informative-node fix made available outside browsers.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn text_exists_finds_a_label() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("WaitFor Label");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    let start = Instant::now();
    let result = wait_for(params("text_exists", Some(STATUS_TEXT)));
    assert_satisfied_quickly(result, "text_exists", start.elapsed());
}

/// `active_window` takes the short path — foreground title only, no UIA walk.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn active_window_matches_the_foreground_title() {
    let _desktop = desktop_lock();
    let title = "WaitFor Foreground";
    let app = TestApp::launch(title);
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    let start = Instant::now();
    let result = wait_for(WaitForParams {
        condition: "active_window".to_string(),
        text: None,
        window_name: Some(title.to_string()),
        timeout: Some(6.0),
        interval: Some(0.2),
        use_dom: None,
        ..Default::default()
    });
    assert_satisfied_quickly(result, "active_window", start.elapsed());
}

/// `window_open` finds a window that opened behind the user's, which
/// `active_window` never would.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn window_open_finds_a_window_behind_the_foreground() {
    let _desktop = desktop_lock();
    let title = "WaitFor Behind";
    let _app = TestApp::launch_behind(title);

    let start = Instant::now();
    let result = wait_for(WaitForParams {
        condition: "window_open".to_string(),
        text: None,
        window_name: Some(title.to_string()),
        timeout: Some(6.0),
        interval: Some(0.2),
        use_dom: None,
        ..Default::default()
    });
    assert_satisfied_quickly(result, "window_open", start.elapsed());
}

/// A condition that never becomes true has to time out and say what it was
/// looking for, rather than returning as if it had matched.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn an_unmet_condition_times_out_with_an_explanation() {
    let _desktop = desktop_lock();
    let app = TestApp::launch("WaitFor Timeout");
    app.wait_until_on_top(Duration::from_secs(3))
        .expect("the test window never reached the foreground");

    let needle = "ThisControlDoesNotExistAnywhere";
    let start = Instant::now();
    let error = wait_for(WaitForParams {
        condition: "element_exists".to_string(),
        text: Some(needle.to_string()),
        window_name: None,
        timeout: Some(1.5),
        interval: Some(0.2),
        use_dom: None,
        ..Default::default()
    })
    .expect_err("a condition that cannot hold must not report success");

    assert!(
        error.contains(needle),
        "the timeout message should name what was awaited: {error}"
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1_400),
        "it gave up after {elapsed:?}, before its own timeout"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "it overran its 1.5s timeout by too much: {elapsed:?}"
    );
}

/// A modal progress dialog whose title has no progress suffix and whose only
/// button is Cancel must not abort WaitFor or be described as awaiting an answer.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn wait_for_waits_out_a_cancel_only_progress_dialog() {
    use harness::mcp::{McpServer, result_text};
    use serde_json::json;
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::channel;

    let _desktop = desktop_lock();
    let title = format!("Progress Wait {}", std::process::id());
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/progress_wait_app.ps1"
        ))
        .args(["-Title", &title])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start progress_wait_app");
    let output = child.stdout.take().unwrap();
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(output)
            .lines()
            .map_while(Result::ok)
        {
            let _ = sender.send(line.trim_start_matches('\u{feff}').to_string());
        }
    });
    assert_eq!(
        lines.recv_timeout(Duration::from_secs(30)).unwrap(),
        "shown"
    );

    let mut input = child.stdin.take().unwrap();
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        writeln!(input, "start").unwrap();
        input.flush().unwrap();
        input
    });

    let mut server = McpServer::spawn("");
    server.initialize();
    let response = server.call_tool(
        2,
        "WaitFor",
        json!({
            "condition": "text_exists",
            "text": "Transfer complete",
            "window_name": title,
            "timeout": 8.0,
            "interval": 0.2,
        }),
    );
    let text = result_text(&response).to_string();
    drop(trigger.join().unwrap());
    let _ = child.wait();
    println!("WaitFor response:\n{text}");
    assert_ne!(response["result"]["isError"], json!(true), "{text}");
    assert!(text.contains("satisfied"), "{text}");
}
