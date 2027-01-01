//! Context menu requests on a Win32 SysTreeView32.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::json;

struct TreeContextApp {
    child: Child,
    lines: Receiver<String>,
    title: String,
}

impl TreeContextApp {
    fn launch(mode: &str) -> Self {
        let title = format!("Tree Context {mode} {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tree_context_app.ps1"
            ))
            .args(["-Title", &title, "-Mode", mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start tree_context_app");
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
            title,
        }
    }
}

impl Drop for TreeContextApp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn find_id(text: &str, needle: &str) -> u64 {
    for line in text.lines() {
        if line.contains(needle)
            && let Some((_, rest)) = line.split_once("[id=")
        {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(id) = digits.parse() {
                return id;
            }
        }
    }
    panic!("no element id for {needle:?} in:\n{text}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn tree_context_menu_opens_on_nm_rclick_and_reports_item_ids() {
    let _desktop = desktop_lock();
    let app = TreeContextApp::launch("nm_rclick");
    let mut server = McpServer::spawn("");
    server.initialize();

    let snap = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let snap_text = result_text(&snap).to_string();
    let beta_id = find_id(&snap_text, "Item Beta");

    let answer = server.call_tool(
        3,
        "InvokeElement",
        json!({"element_id": beta_id, "action": "context_menu"}),
    );
    let text = result_text(&answer).to_string();
    let event = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    println!("event={event}\nresponse:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert_eq!(event, "menu nm_rclick Item Beta", "{text}");
    assert!(text.contains("Rename item"), "{text}");
    assert!(text.contains("Delete item"), "{text}");
    assert!(text.contains("id="), "{text}");
    // Close the popup menu cleanly.
    let _ = server.call_tool(4, "Key", json!({"window": app.title, "keys": "Escape"}));
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn tree_context_menu_opens_on_wm_contextmenu() {
    let _desktop = desktop_lock();
    let app = TreeContextApp::launch("wm_contextmenu");
    let mut server = McpServer::spawn("");
    server.initialize();

    let snap = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let snap_text = result_text(&snap).to_string();
    let beta_id = find_id(&snap_text, "Item Beta");

    let answer = server.call_tool(
        3,
        "InvokeElement",
        json!({"element_id": beta_id, "action": "context_menu"}),
    );
    let text = result_text(&answer).to_string();
    let event = app
        .lines
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    println!("event={event}\nresponse:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert_eq!(event, "menu wm_contextmenu Item Beta", "{text}");
    assert!(text.contains("Rename item"), "{text}");
    let _ = server.call_tool(4, "Key", json!({"window": app.title, "keys": "Escape"}));
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn tree_context_menu_reports_when_no_menu_opens() {
    let _desktop = desktop_lock();
    let app = TreeContextApp::launch("none");
    let mut server = McpServer::spawn("");
    server.initialize();

    let snap = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    let snap_text = result_text(&snap).to_string();
    let beta_id = find_id(&snap_text, "Item Beta");

    let answer = server.call_tool(
        3,
        "InvokeElement",
        json!({"element_id": beta_id, "action": "context_menu"}),
    );
    let text = result_text(&answer).to_string();
    println!("response:\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert!(text.contains("No context menu opened"), "{text}");
    assert!(text.contains("menu bar"), "{text}");
}
