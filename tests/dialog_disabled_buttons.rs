//! Opened dialog summaries mark disabled buttons distinctly.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct DialogApp {
    child: Child,
    _lines: Receiver<String>,
    title: String,
}

impl DialogApp {
    fn launch() -> Self {
        let title = format!("Disabled Button Dialog {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/disabled_button_dialog_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start disabled_button_dialog_app");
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

impl Drop for DialogApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn dialog_summary_marks_disabled_buttons_only() {
    let _desktop = desktop_lock();
    let app = DialogApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(
        2,
        "InvokeElement",
        json!({"window": app.title, "find": "Open Form", "role": "button"}),
    );
    let text = result_text(&answer).to_string();
    println!("response:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert!(text.contains("\"OK\" [disabled]"), "{text}");
    assert!(!text.contains("\"Cancel\" [disabled]"), "{text}");
    assert!(text.contains("\"Cancel\""), "{text}");
}
