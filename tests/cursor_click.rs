//! Background click reporting when a control reads the real cursor instead
//! of the posted click's coordinates.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct CursorListApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
    click_x: i32,
    click_y: i32,
    target_row: i32,
}

impl CursorListApp {
    fn launch() -> Self {
        let title = format!("Cursor List {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/cursor_list_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start cursor_list_app");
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
        let shown = lines.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut parts = shown.split_whitespace();
        assert_eq!(parts.next(), Some("shown"), "{shown}");
        let click_x = parts.next().unwrap().parse().unwrap();
        let click_y = parts.next().unwrap().parse().unwrap();
        let target_row = parts.next().unwrap().parse().unwrap();
        Self {
            child,
            lines,
            title,
            click_x,
            click_y,
            target_row,
        }
    }
}

impl Drop for CursorListApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_click_that_changes_a_far_region_warns_about_cursor_position() {
    let _desktop = desktop_lock();
    let app = CursorListApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(
        2,
        "Click",
        json!({"window": app.title, "loc": [app.click_x, app.click_y]}),
    );
    let text = result_text(&answer).to_string();
    let selected = app
        .lines
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    println!(
        "target={} app={selected} loc=({}, {})\nClick response:\n{text}",
        app.target_row, app.click_x, app.click_y
    );
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert!(text.contains("delivered_unverified"), "{text}");
    assert_ne!(
        selected,
        format!("selected {}", app.target_row),
        "fixture unexpectedly selected the clicked row"
    );
    assert!(
        text.contains("no visible change near the clicked point")
            || text.contains("may read the real mouse cursor"),
        "expected warning that the change was far from the clicked point: {text}"
    );
}
