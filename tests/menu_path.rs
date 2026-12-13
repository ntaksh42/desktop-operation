//! The `Menu` step of `Sequence`: walking a menu bar by item names.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct MenuApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
}

impl MenuApp {
    fn launch() -> Self {
        let title = format!("Menu Path {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/menu_app.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to start the window");
        let output = child.stdout.take().unwrap();
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(output)
                .lines()
                .map_while(Result::ok)
            {
                let _ = sender.send(line);
            }
        });
        let app = Self {
            child,
            lines,
            title,
        };
        assert_eq!(app.said(), "shown");
        app
    }

    fn said(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(30))
            .expect("the window said nothing")
    }
}

impl Drop for MenuApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// Each level is looked for in the popup its parent opened, and the window the
/// menu belongs to stays the one later calls mean.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_menu_path_picks_the_item_of_its_own_level() {
    let _desktop = desktop_lock();
    let app = MenuApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();
    for (id, path, said) in [
        (2, json!(["File", "Open thing"]), "first level"),
        (3, json!(["File", "More", "Open thing"]), "second level"),
        (4, json!(["File", "Open thing"]), "first level"),
    ] {
        let started = Instant::now();
        let answer = server.call_tool(
            id,
            "Sequence",
            json!({"steps": [{"tool": "Menu", "window": app.title, "path": path}]}),
        );
        println!("{path}: {:?}", started.elapsed());
        assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
        assert_eq!(app.said(), said, "{}", result_text(&answer));
    }
    let pressed = server.call_tool(
        5,
        "InvokeElement",
        json!({"find": "Press", "role": "button"}),
    );
    assert_ne!(pressed["result"]["isError"], json!(true), "{pressed}");
    assert_eq!(app.said(), "pressed");
}
