//! Tab controls that refuse UI Automation's Select and accept a click.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct TabApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
}

impl TabApp {
    fn launch() -> Self {
        let title = format!("Refusing Tabs {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tab_refuse_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to start tab fixture");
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
        let app = Self {
            child,
            lines,
            title,
        };
        assert_eq!(app.next_line(), "shown");
        app
    }

    fn next_line(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(30))
            .expect("tab fixture said nothing")
    }
}

impl Drop for TabApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_refusing_tab_control_skips_uia_select_on_later_switches() {
    let _desktop = desktop_lock();
    let app = TabApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let first_started = Instant::now();
    let first = server.call_tool(
        2,
        "InvokeElement",
        json!({"window": app.title, "find": "Second", "role": "tabitem", "action": "select"}),
    );
    let first_elapsed = first_started.elapsed();
    let first_text = result_text(&first);
    println!("first tab ({first_elapsed:?}):\n{first_text}");
    assert_ne!(first["result"]["isError"], json!(true), "{first_text}");
    assert_eq!(app.next_line(), "uia_select Second");
    assert_eq!(app.next_line(), "clicked Second");

    let second_started = Instant::now();
    let second = server.call_tool(
        3,
        "InvokeElement",
        json!({"window": app.title, "find": "Third", "role": "tabitem", "action": "select"}),
    );
    let second_elapsed = second_started.elapsed();
    let second_text = result_text(&second);
    println!("second tab ({second_elapsed:?}):\n{second_text}");
    assert_ne!(second["result"]["isError"], json!(true), "{second_text}");
    assert_eq!(
        app.next_line(),
        "clicked Third",
        "UIA Select should have been skipped on the second switch"
    );
}
