//! Placeholder (cue banner / HelpText) reporting and find matching in Snapshot.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct PlaceholderApp {
    child: Child,
    _lines: Receiver<String>,
    title: String,
}

impl PlaceholderApp {
    fn launch() -> Self {
        let title = format!("Placeholder {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/placeholder_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start placeholder_app");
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

impl Drop for PlaceholderApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn snapshot_shows_placeholder_and_find_matches_it() {
    let _desktop = desktop_lock();
    let app = PlaceholderApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let snap = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let text = result_text(&snap).to_string();
    println!("Snapshot:\n{text}");
    assert_ne!(snap["result"]["isError"], json!(true), "{text}");
    assert!(
        text.contains("placeholder=\"Type search keywords here\""),
        "expected placeholder in Snapshot:\n{text}"
    );
    assert!(
        !text.contains("value=\"Type search keywords here\""),
        "{text}"
    );

    let found = server.call_tool(
        3,
        "Snapshot",
        json!({"window": app.title, "find": "search keywords"}),
    );
    let found_text = result_text(&found).to_string();
    println!("find:\n{found_text}");
    assert!(
        found_text.contains("Matches: 1")
            && found_text.contains("placeholder=\"Type search keywords here\""),
        "{found_text}"
    );
}
