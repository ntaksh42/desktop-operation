//! Background coordinate double-click on a custom-drawn list.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};

struct DblClickApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
    row1_x: i32,
    row1_y: i32,
    row2_x: i32,
    row2_y: i32,
}

impl DblClickApp {
    fn launch() -> Self {
        let title = format!("DblClick List {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/dblclick_list_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start dblclick_list_app");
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
        let row1_x = parts.next().unwrap().parse().unwrap();
        let row1_y = parts.next().unwrap().parse().unwrap();
        let row2_x = parts.next().unwrap().parse().unwrap();
        let row2_y = parts.next().unwrap().parse().unwrap();
        Self {
            child,
            lines,
            title,
            row1_x,
            row1_y,
            row2_x,
            row2_y,
        }
    }
}

impl Drop for DblClickApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn cursor_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.unwrap();
    (pt.x, pt.y)
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn background_double_click_opens_a_custom_drawn_row_without_moving_cursor_or_foreground() {
    let _desktop = desktop_lock();
    let app = DblClickApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    // Wait for the launched app window to finish taking focus before sampling foreground.
    std::thread::sleep(Duration::from_millis(200));
    let cursor_before = cursor_pos();
    let foreground_before = unsafe { GetForegroundWindow() }.0 as isize;

    // 1. Double-clicking row 1 repaints without opening a dialog; neither cursor nor foreground moves.
    let paint_answer = server.call_tool(
        2,
        "Click",
        json!({"window": app.title, "loc": [app.row1_x, app.row1_y], "clicks": 2}),
    );
    let paint_text = result_text(&paint_answer).to_string();
    let paint_event = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    println!("paint_event={paint_event}\npaint_response:\n{paint_text}");
    assert_ne!(
        paint_answer["result"]["isError"],
        json!(true),
        "{paint_text}"
    );
    assert_eq!(paint_event, "dblclick 1", "{paint_text}");
    assert!(paint_text.contains("picture changed"), "{paint_text}");
    assert_eq!(cursor_pos(), cursor_before, "cursor moved");
    assert_eq!(
        unsafe { GetForegroundWindow() }.0 as isize,
        foreground_before,
        "foreground changed on repaint double-click"
    );

    // 2. Double-clicking row 2 opens a modal dialog reported in the response.
    let answer = server.call_tool(
        3,
        "Click",
        json!({"window": app.title, "loc": [app.row2_x, app.row2_y], "clicks": 2}),
    );
    let text = result_text(&answer).to_string();
    let event = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    println!("event={event}\nresponse:\n{text}");

    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert_eq!(event, "dblclick 2", "{text}");
    assert!(text.contains("Item Details"), "{text}");
    assert!(text.contains("Opened item 2"), "{text}");
    assert_eq!(cursor_pos(), cursor_before, "cursor moved");
}
