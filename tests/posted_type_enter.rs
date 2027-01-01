//! Background Type turns newlines into Enter key events and tabs into Tab key events.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct EnterApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
    grid: (i32, i32),
    multi: (i32, i32),
}

impl EnterApp {
    fn launch() -> Self {
        let title = format!("Posted Enter {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/multiline_enter_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start multiline_enter_app");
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
        let gx = parts.next().unwrap().parse().unwrap();
        let gy = parts.next().unwrap().parse().unwrap();
        let mx = parts.next().unwrap().parse().unwrap();
        let my = parts.next().unwrap().parse().unwrap();
        Self {
            child,
            lines,
            title,
            grid: (gx, gy),
            multi: (mx, my),
        }
    }
}

impl Drop for EnterApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn posted_type_sends_newline_as_enter_and_keeps_multiline_breaks() {
    let _desktop = desktop_lock();
    let app = EnterApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(
        2,
        "Type",
        json!({"window": app.title, "loc": [app.grid.0, app.grid.1], "text": "MR500\n1\n"}),
    );
    assert_ne!(
        answer["result"]["isError"],
        json!(true),
        "{}",
        result_text(&answer)
    );
    let c0 = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let c1 = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    println!("grid commits: {c0:?} {c1:?}");
    assert_eq!(c0, "commit 0 MR500", "{}", result_text(&answer));
    assert_eq!(c1, "commit 1 1", "{}", result_text(&answer));

    let multi = server.call_tool(
        3,
        "Type",
        json!({"window": app.title, "loc": [app.multi.0, app.multi.1], "text": "first\nsecond"}),
    );
    assert_ne!(
        multi["result"]["isError"],
        json!(true),
        "{}",
        result_text(&multi)
    );
    let snap = server.call_tool(4, "Snapshot", json!({"window": app.title}));
    let snap_text = result_text(&snap);
    println!("multi snap:\n{snap_text}");
    assert!(
        snap_text.contains("first")
            && snap_text.contains("second")
            && !snap_text.contains("firstsecond"),
        "{snap_text}"
    );
}
