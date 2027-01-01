//! Unread-area reporting in Snapshot: separate child panes, blank skipping, and omission count.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct UnreadApp {
    child: Child,
    _lines: Receiver<String>,
    title: String,
}

impl UnreadApp {
    fn launch() -> Self {
        let title = format!("Unread Areas {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/unread_areas_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start unread_areas_app");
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
        Self {
            child,
            _lines: lines,
            title,
        }
    }
}

impl Drop for UnreadApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn snapshot_reports_omitted_unread_areas_and_skips_blank_panel() {
    let _desktop = desktop_lock();
    let app = UnreadApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let text = result_text(&answer).to_string();
    println!("Snapshot:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    let section = text
        .split_once("No text or controls exposed inside")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| panic!("missing unread areas section:\n{text}"));
    // Five custom-drawn panels: top 4 shown, 1 omitted.
    assert!(
        section.contains("1 more area"),
        "expected omission count for the 5th drawn panel:\n{section}"
    );
    // Blank panel is placed in the bottom-right corner near x=624, y=340 (size ~224x184).
    // None of the listed lines should point at the blank panel's region.
    let area_lines: Vec<_> = section
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with("  ("))
        .collect();
    assert_eq!(area_lines.len(), 4, "{section}");
    for line in &area_lines {
        assert!(
            !line.contains("size 7"),
            "area merged across multiple child panels: {line}"
        );
    }
}
