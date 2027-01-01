//! Reporting changes that appear in another window of the same process.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct OtherWindowApp {
    child: Child,
    lines: Receiver<String>,
    parent_title: String,
    dialog_title: String,
}

impl OtherWindowApp {
    fn launch() -> Self {
        let parent_title = format!("Results Host {}", std::process::id());
        let dialog_title = format!("{parent_title} Search");
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/other_window_app.ps1"
            ))
            .args(["-Title", &parent_title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start other_window_app");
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
            lines,
            parent_title,
            dialog_title,
        }
    }
}

impl Drop for OtherWindowApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn action_in_dialog_reports_change_in_parent_window() {
    let _desktop = desktop_lock();
    let app = OtherWindowApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(
        2,
        "InvokeElement",
        json!({"window": app.dialog_title, "find": "Run Search", "role": "button"}),
    );
    let text = result_text(&answer).to_string();
    assert_eq!(
        app.lines.recv_timeout(Duration::from_secs(2)).unwrap(),
        "searched"
    );
    println!("response:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert!(
        text.contains(&app.parent_title),
        "expected parent window title {:?} in response:\n{text}",
        app.parent_title
    );
    assert!(
        text.contains("changed") || text.contains("Found: Alpha"),
        "expected parent window change in response:\n{text}"
    );
}
