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

/// Expanding a menu bar item returns the popup's items without scanning the
/// parent window's text again, and keeps the parent window as the target.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn expanding_a_menu_reads_the_popup_without_rescanning_its_window() {
    let _desktop = desktop_lock();
    let app = MenuApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();
    let snapshot = server.call_tool(2, "Snapshot", json!({"window": app.title, "summary": true}));
    assert_ne!(snapshot["result"]["isError"], json!(true), "{snapshot}");

    let started = Instant::now();
    let expanded = server.call_tool(
        3,
        "InvokeElement",
        json!({"window": app.title, "find": "File", "role": "menuitem", "action": "expand"}),
    );
    let elapsed = started.elapsed();
    let text = result_text(&expanded);
    println!("expand elapsed={elapsed:?}\n{text}");
    assert_ne!(expanded["result"]["isError"], json!(true), "{text}");
    assert!(
        !text.contains("Window text:"),
        "parent window was rescanned: {text}"
    );
    let new_elements = expanded["result"]["structuredContent"]["new_elements"]
        .as_array()
        .expect("new_elements array");
    let open_id = new_elements
        .iter()
        .find(|e| e["name"] == "Open thing" && e["control_type"] == "menuitem")
        .and_then(|e| e["element_id"].as_u64())
        .unwrap_or_else(|| panic!("missing Open thing in new_elements: {new_elements:?}"));
    assert!(
        new_elements
            .iter()
            .any(|e| e["name"] == "More" && e["control_type"] == "menuitem"),
        "missing More in new_elements: {new_elements:?}"
    );

    let chosen = server.call_tool(
        4,
        "InvokeElement",
        json!({"element_id": open_id, "action": "invoke"}),
    );
    assert_ne!(chosen["result"]["isError"], json!(true), "{chosen}");
    assert_eq!(app.said(), "first level", "{}", result_text(&chosen));

    let pressed = server.call_tool(
        5,
        "InvokeElement",
        json!({"find": "Press", "role": "button"}),
    );
    assert_ne!(pressed["result"]["isError"], json!(true), "{pressed}");
    assert_eq!(app.said(), "pressed", "{}", result_text(&pressed));
}

/// Right after a Snapshot of the window, Menu reuses the level-1 item's id
/// instead of scanning the whole window again.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_menu_path_reuses_the_recent_read_for_its_first_level() {
    let _desktop = desktop_lock();
    let app = MenuApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();
    let snapshot = server.call_tool(2, "Snapshot", json!({"window": app.title}));
    assert_ne!(snapshot["result"]["isError"], json!(true), "{snapshot}");
    let snapshot_text = result_text(&snapshot);
    let file_id = snapshot_text
        .lines()
        .find(|line| line.contains("menuitem") && line.contains("\"File\""))
        .and_then(|line| line.split_once("[id="))
        .and_then(|(_, rest)| rest.split_once(','))
        .and_then(|(id, _)| id.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("missing File menuitem in snapshot: {snapshot_text}"));

    let started = Instant::now();
    let answer = server.call_tool(
        3,
        "Sequence",
        json!({"steps": [{"tool": "Menu", "window": app.title, "path": ["File", "Open thing"]}]}),
    );
    let elapsed = started.elapsed();
    let text = result_text(&answer);
    println!("menu elapsed={elapsed:?} file_id={file_id}\n{text}");
    assert_ne!(answer["result"]["isError"], json!(true), "{text}");
    assert_eq!(app.said(), "first level", "{text}");
    assert!(
        text.contains(&format!("expand_collapse element {file_id} (\"File\")")),
        "expected level-1 id {file_id} from the recent Snapshot: {text}"
    );
}

/// When a level-2 Menu item is missing, the error lists the items at that
/// level with usable ids and keeps the opened menu up so the caller can invoke
/// the right item directly without another Snapshot.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_missing_menu_item_lists_level_candidates_and_keeps_the_menu_open() {
    let _desktop = desktop_lock();
    let app = MenuApp::launch();
    let mut server = McpServer::spawn("");
    server.initialize();

    let answer = server.call_tool(
        2,
        "Sequence",
        json!({"steps": [{"tool": "Menu", "window": app.title, "path": ["File", "Wrong name"]}]}),
    );
    let text = result_text(&answer).to_string();
    println!("missing response:\n{text}");
    assert_eq!(answer["result"]["isError"], json!(true), "{text}");
    assert!(text.contains("stays open"), "{text}");
    assert!(text.contains("More"), "{text}");
    let open_id = text
        .lines()
        .find(|line| line.contains("menuitem") && line.contains("\"Open thing\""))
        .and_then(|line| line.split_once("id="))
        .and_then(|(_, rest)| {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().ok()
        })
        .unwrap_or_else(|| panic!("missing Open thing id in error:\n{text}"));

    let chosen = server.call_tool(
        3,
        "InvokeElement",
        json!({"element_id": open_id, "action": "invoke"}),
    );
    assert_ne!(chosen["result"]["isError"], json!(true), "{chosen}");
    assert_eq!(app.said(), "first level", "{}", result_text(&chosen));
}
