//! Snapshot reports states and values of disabled checkboxes, radios, and comboboxes.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct DisabledApp {
    child: Child,
    _lines: Receiver<String>,
    title: String,
}

impl DisabledApp {
    fn launch() -> Self {
        let title = format!("Disabled Controls {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/disabled_controls_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start disabled_controls_app");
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

impl Drop for DisabledApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn snapshot_shows_state_and_value_on_disabled_controls_without_ids() {
    let _desktop = desktop_lock();
    let app = DisabledApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let text = result_text(&answer).to_string();
    println!("Snapshot:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");

    let line_for = |needle: &str| {
        text.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing line for {needle:?}:\n{text}"))
    };
    let on = line_for("Option On");
    assert!(
        on.contains("state=checked") && on.contains("[disabled]"),
        "{on}"
    );
    assert!(!on.contains("id="), "{on}");

    let off = line_for("Option Off");
    assert!(
        off.contains("state=unchecked") && off.contains("[disabled]"),
        "{off}"
    );
    assert!(!off.contains("id="), "{off}");

    let radio = line_for("Choice A");
    assert!(
        radio.contains("state=selected") && radio.contains("[disabled]"),
        "{radio}"
    );
    assert!(!radio.contains("id="), "{radio}");

    let combo = line_for("combobox");
    assert!(
        combo.contains("value=\"Second\"") && combo.contains("[disabled]"),
        "{combo}"
    );
    assert!(!combo.contains("id="), "{combo}");
}
