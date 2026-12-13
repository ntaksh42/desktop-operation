//! Controls that agents meet in business applications, driven the way a fresh
//! agent does: by what the server answers alone.

#![cfg(target_os = "windows")]

mod harness;

use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use harness::desktop_lock;
use harness::mcp::{McpServer, result_text};
use serde_json::{Value, json};

struct FormApp {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    title: String,
}

impl FormApp {
    fn launch(scene: &str) -> Self {
        let title = format!("Form App {scene} {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/form_app.ps1"
            ))
            .args(["-Title", &title, "-Scene", scene])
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
                let _ = sender.send(line.trim_start_matches('\u{feff}').to_string());
            }
        });
        let app = Self {
            input: child.stdin.take(),
            child,
            lines,
            title,
        };
        app.says("shown");
        app
    }

    fn ask(&mut self, what: &str) {
        writeln!(self.input.as_mut().unwrap(), "{what}").unwrap();
    }

    /// Waits for the application to say `expected`, whatever it says before.
    fn says(&self, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut heard = Vec::new();
        while Instant::now() < deadline {
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(100)) {
                if line == expected {
                    return;
                }
                heard.push(line);
            }
        }
        panic!("never said {expected:?}, but {heard:?}");
    }
}

impl Drop for FormApp {
    fn drop(&mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Session {
    server: McpServer,
    id: u64,
}

impl Session {
    fn start() -> Self {
        let mut server = McpServer::spawn("");
        server.initialize();
        Self { server, id: 1 }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> (bool, String, Value) {
        self.id += 1;
        let started = Instant::now();
        let answer = self.server.call_tool(self.id, tool, arguments.clone());
        let text = result_text(&answer).to_string();
        println!("--- {tool} {arguments} ({:?})\n{text}", started.elapsed());
        (
            answer["result"]["isError"] != json!(true),
            text,
            answer["result"].clone(),
        )
    }
}

/// The id on the first line of `text` that holds `what`.
fn id_of(text: &str, what: &str) -> u64 {
    let line = text
        .lines()
        .find(|line| line.contains(what) && line.contains("id="))
        .unwrap_or_else(|| panic!("no id for {what:?} in:\n{text}"));
    let id = line.split("id=").nth(1).unwrap();
    id[..id.find(|c: char| !c.is_ascii_digit()).unwrap_or(id.len())]
        .parse()
        .unwrap()
}

/// The line of `text` that holds `what`.
fn line_of<'a>(text: &'a str, what: &str) -> &'a str {
    text.lines()
        .find(|line| line.contains(what))
        .unwrap_or_else(|| panic!("no {what:?} in:\n{text}"))
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn fields_are_read_and_written_for_what_they_are() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let mut app = FormApp::launch("fields");
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title}));

    // A number field shows its number and takes another.
    let number = line_of(&text, "Period\"");
    assert!(
        text.lines()
            .any(|line| line.contains("spinner") && line.contains("10")),
        "{number}"
    );
    let period = id_of(&text, "spinner");
    let (ok, answer, _) = session.call(
        "Type",
        json!({"label": period, "text": "25", "clear": true}),
    );
    assert!(ok, "{answer}");
    // The field hands its number on when it is asked for it.
    app.ask("number");
    app.says("is 25");

    // One bad field stops a batch before anything is written.
    let (first, locked) = (id_of(&text, "\"First\""), id_of(&text, "\"Locked\""));
    let (ok, answer, _) = session.call(
        "MultiEdit",
        json!({"labels": [[first, "written"], [locked, "no"]]}),
    );
    assert!(!ok, "{answer}");
    assert!(answer.contains("not_delivered"), "{answer}");
    let (_, after, _) = session.call(
        "Snapshot",
        json!({"window": app.title, "find": "First", "role": "edit"}),
    );
    assert!(!after.contains("written"), "{after}");

    // A button without a name is found by its automation id.
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "noName"}),
    );
    assert!(ok, "{answer}");
    app.says("bare");

    // What else the press changed is told without asking again.
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Automatic", "action": "check"}),
    );
    assert!(ok, "{answer}");
    assert!(answer.contains("Manual"), "{answer}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn tree_items_of_one_name_are_told_apart() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("fields");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Settings", "role": "treeitem"}),
    );
    assert!(!ok, "{answer}");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"element_id": id_of(&answer, "Unit 2"), "action": "select"}),
    );
    assert!(ok, "{answer}");
    app.says("tree Unit 2\\Settings");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_part_of_a_window_is_read_alone() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("fields");
    let (_, whole, _) = session.call("Snapshot", json!({"window": app.title}));
    // The tree has no name, so only its items tell its id.
    let item = line_of(&whole, "\"Unit 1\"");
    let root: u64 = item
        .split("parent=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let (ok, part, _) = session.call("Snapshot", json!({"root_id": root}));
    assert!(ok, "{part}");
    assert!(
        part.contains("Unit 1") && part.contains("Settings"),
        "{part}"
    );
    assert!(!part.contains("Automatic"), "{part}");
    // Both the ids it gives and the ones given before can be used.
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"element_id": id_of(&part, "Unit 2"), "action": "select"}),
    );
    assert!(ok, "{answer}");
    app.says("tree Unit 2");
    let (ok, answer, _) = session.call(
        "Type",
        json!({"label": id_of(&whole, "\"First\""), "text": "still", "clear": true}),
    );
    assert!(ok, "{answer}");
    app.says("first still");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn the_documents_inside_a_window_are_switched_by_name() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("documents");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Sub", "role": "tabitem"}),
    );
    assert!(ok, "{answer}");
    app.says("document Sub");
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title, "role": "tabitem"}));
    assert!(line_of(&text, "\"Sub\"").contains("selected"), "{text}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_window_that_stopped_answering_is_not_shown_as_what_covers_it() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let mut app = FormApp::launch("late");
    let cover = FormApp::launch("fields");
    let _ = &cover;
    app.ask("hang");
    app.says("hanging");
    let (ok, answer, _) = session.call("Screenshot", json!({"window": app.title}));
    assert!(ok && answer.contains("in front of it"), "{answer}");
    app.says("awake");
    let (_, answer, _) = session.call("Screenshot", json!({"window": app.title}));
    assert!(!answer.contains("Error"), "{answer}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_wait_names_the_dialog_by_its_exact_title() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("export");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Start", "role": "button"}),
    );
    assert!(ok, "{answer}");
    // The progress window is not up: one that only contains its name is.
    let wait =
        json!({"condition": "window_closed", "window_name": "Export", "exact": true, "timeout": 2});
    let (ok, answer, _) = session.call("WaitFor", wait);
    assert!(ok, "{answer}");
    let (ok, answer, _) = session.call(
        "WaitFor",
        json!({"condition": "window_closed", "window_name": "Export - Options", "timeout": 1}),
    );
    assert!(!ok, "{answer}");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": "Export - Options", "find": "OK", "role": "button"}),
    );
    assert!(ok, "{answer}");
    app.says("options closed");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn closing_a_window_shows_what_it_asks() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("closing");
    let (ok, answer, _) = session.call("App", json!({"mode": "close"}));
    assert!(!ok, "{answer}");
    let (ok, answer, _) = session.call(
        "Type",
        json!({"window": app.title, "find": "Text", "text": "unsaved"}),
    );
    if !ok {
        let (_, text, _) = session.call("Snapshot", json!({"window": app.title}));
        let (ok, answer, _) = session.call(
            "Type",
            json!({"label": id_of(&text, "\"Text\""), "text": "unsaved"}),
        );
        assert!(ok, "{answer}");
    } else {
        println!("{answer}");
    }
    let (ok, answer, _) = session.call("App", json!({"mode": "close", "name": app.title}));
    assert!(ok, "{answer}");
    assert!(answer.contains("Save the changes?"), "{answer}");
    let (ok, refused, _) = session.call("App", json!({"mode": "close", "name": app.title}));
    assert!(!ok && refused.contains("not_delivered"), "{refused}");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": "Unsaved", "element_ids": null, "find": "No", "role": "button"}),
    );
    if !ok {
        // The buttons are in the system's language.
        let (_, text, _) = session.call("Snapshot", json!({"window": "Unsaved", "role": "button"}));
        let no = id_of(&text, "#7");
        let (ok, answer, _) = session.call("InvokeElement", json!({"element_id": no}));
        assert!(ok, "{answer}");
    } else {
        println!("{answer}");
    }
    app.says("answer No");
    app.says("closed");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_window_changes_its_state_behind_the_one_in_front() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("late");
    let front = FormApp::launch("fields");
    let in_front = || desktop_operation::window::foreground_window().map(|window| window.title);
    let before = in_front();
    for (mode, state) in [
        ("maximize", "maximized"),
        ("minimize", "minimized"),
        ("restore", "normal size"),
    ] {
        let (ok, answer, _) = session.call("App", json!({"mode": mode, "name": app.title}));
        assert!(ok && answer.contains(state), "{answer}");
        assert!(answer.contains("delivered_verified"), "{answer}");
        assert_eq!(in_front(), before, "{mode}");
    }
    let _ = &front;
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn an_empty_helper_window_leads_to_the_field_behind_it() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("helper");
    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Begin", "role": "button", "opens_window": true},
            {"tool": "InvokeElement", "window": "@opened", "find": "OK", "role": "button"},
        ]}),
    );
    assert!(!ok, "{answer}");
    assert!(answer.contains("shows nothing to operate"), "{answer}");
    assert!(answer.contains(&app.title), "{answer}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_small_late_drawing_is_waited_for() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("late");
    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Draw", "role": "button"},
            {"tool": "Settle", "window": app.title},
        ]}),
    );
    assert!(ok && answer.contains("picture changed"), "{answer}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_program_launched_by_name_comes_with_its_window() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let (ok, answer, _) = session.call(
        "App",
        json!({"mode": "launch_executable", "executable": "charmap", "snapshot": true}),
    );
    assert!(ok, "{answer}");
    assert!(
        answer.contains("UI Tree:") && answer.contains("id="),
        "{answer}"
    );
    let window = line_of(&answer, "\"window\":")
        .split('"')
        .nth(3)
        .unwrap()
        .to_string();
    let (ok, answer, _) = session.call("App", json!({"mode": "close", "name": window}));
    assert!(ok && answer.contains("closed"), "{answer}");
}
