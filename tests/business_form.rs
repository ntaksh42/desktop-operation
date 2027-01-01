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
fn snapshot_verification_keeps_structured_counts_on_another_provider() {
    let _desktop = desktop_lock();
    let mut app = FormApp::launch("fields");
    let mut session = Session::start();
    let (ok, text, data) = session.call(
        "Sequence",
        json!({"steps": [{
            "tool": "Snapshot", "window": app.title, "find": "Locked",
            "verify": {"window": app.title, "find": "Automatic", "role": "checkbox", "count": 1}
        }]}),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("Locked") && text.contains("verified:"),
        "{text}"
    );
    assert_eq!(
        data["structuredContent"]["verifications"][0]["last_complete_count"],
        json!(1),
        "{data}"
    );
    app.ask("number");
    app.says("is 10");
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

/// The median of `times`, of which there is an odd number.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_press_is_read_while_its_window_is_watched_for() {
    let _desktop = desktop_lock();
    let app = FormApp::launch("presses");
    let mut session = Session::start();
    let (mut reads, mut presses) = (Vec::new(), Vec::new());
    for round in 1..=7 {
        let started = Instant::now();
        let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
        reads.push(started.elapsed());
        let now = id_of(&snapshot, "button \"Now\"");
        let started = Instant::now();
        let (ok, text, _) = session.call("InvokeElement", json!({"element_id": now}));
        presses.push(started.elapsed());
        assert!(ok && text.contains(&format!("pressed {round}")), "{text}");
    }
    // One after the other they take the time to watch and that to read.
    let (read, press) = (median(reads), median(presses));
    println!("read {read:?}, press {press:?}");
    assert!(
        press < Duration::from_millis(300) + read,
        "read {read:?}, press {press:?}"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_press_tells_what_the_window_came_to_show() {
    let _desktop = desktop_lock();
    let app = FormApp::launch("presses");
    let mut session = Session::start();
    let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
    let steps = id_of(&snapshot, "button \"Steps\"");
    let (ok, text, _) = session.call("InvokeElement", json!({"element_id": steps}));
    assert!(ok && text.contains("finished"), "{text}");
    assert!(!text.contains("working"), "{text}");

    let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
    let ask = id_of(&snapshot, "button \"Ask\"");
    let (ok, text, _) = session.call("InvokeElement", json!({"element_id": ask}));
    assert!(ok && text.contains("Keep the changes?"), "{text}");
    let close = id_of(&text, "button \"OK\"");
    session.call("InvokeElement", json!({"element_id": close}));
}

/// A window that hides to make way for the next one is not all there is to
/// tell of the press.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_press_tells_the_window_that_follows_one_that_hides() {
    let _desktop = desktop_lock();
    let app = FormApp::launch("presses");
    let mut session = Session::start();
    let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
    let next = id_of(&snapshot, "button \"Next\"");
    let (ok, text, _) = session.call("InvokeElement", json!({"element_id": next}));
    assert!(ok && text.contains("Next window"), "{text}");
}

/// Applications disable their window while they work, at times without any
/// dialog: the press is answered in time, and says so.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_press_that_disables_its_window_is_answered_in_time() {
    let _desktop = desktop_lock();
    let app = FormApp::launch("presses");
    let mut session = Session::start();
    for button in ["Hold", "Hold later"] {
        let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
        let hold = id_of(&snapshot, &format!("button \"{button}\""));
        let (ok, text, _) = session.call("InvokeElement", json!({"element_id": hold}));
        assert!(ok && text.contains("stopped taking input"), "{text}");
        assert!(text.contains("delivered_verified"), "{text}");
        app.says("free");
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn parts_that_are_no_windows_are_listed() {
    let _desktop = desktop_lock();
    let app = FormApp::launch("links");
    let mut session = Session::start();
    let (_, snapshot, _) = session.call("Snapshot", json!({"window": app.title}));
    assert_eq!(snapshot.matches("hyperlink ").count(), 2, "{snapshot}");
    let notes = id_of(&snapshot, "value=\"line 1");
    assert!(
        snapshot.contains(&format!("parent={notes},")),
        "no scroll bar buttons in:\n{snapshot}"
    );
    line_of(&snapshot, "button \"More choices\"");
}

/// A window also repaints when only its focus or selection moved: that alone
/// must not be reported as the double-click having been taken.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_repainted_window_does_not_confirm_a_double_click() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("parts");
    let row = json!({
        "window": app.title, "find": "part two", "role": "listitem", "action": "double_click",
    });
    let (ok, answer, _) = session.call("InvokeElement", row.clone());
    app.says("redrawn");
    assert!(ok && answer.contains("delivered_unverified"), "{answer}");
    assert!(answer.contains("picture changed"), "{answer}");
    assert!(answer.contains("is not selected now"), "{answer}");
    let (ok, answer, _) = session.call("InvokeElement", row);
    app.says("placed");
    assert!(ok && answer.contains("delivered_verified"), "{answer}");
}

/// A window is often closed by hiding it. A wait for what another window says
/// goes on in that one, and ends when it has gone.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_wait_outlives_a_window_that_closes_by_hiding() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("hiding");
    let open = json!({
        "window": app.title, "find": "Edit", "role": "button", "wait_for_window": "Editor",
    });
    let ok_button = |wait: &str, text: &str| {
        let mut call =
            json!({"window": "Editor", "find": "OK", "role": "button", "wait_timeout": 10});
        call[wait] = json!(text);
        call
    };
    let (ok, answer, _) = session.call("InvokeElement", open.clone());
    assert!(ok, "{answer}");
    let started = Instant::now();
    let (ok, answer, _) = session.call(
        "InvokeElement",
        ok_button("wait_for_gone", "Applying changes"),
    );
    let took = started.elapsed();
    assert!(ok && answer.contains("delivered_verified"), "{answer}");
    app.says("applied");
    assert!(
        (Duration::from_millis(1400)..Duration::from_secs(4)).contains(&took),
        "{took:?}: {answer}"
    );

    // What appears in another window is found as well.
    let (ok, answer, _) = session.call("InvokeElement", open);
    assert!(ok, "{answer}");
    let (ok, answer, _) = session.call("InvokeElement", ok_button("wait_for", "Applying changes"));
    assert!(ok && answer.contains("appeared after"), "{answer}");
}

/// A window that stays open still shows its title, which no control in it
/// repeats, and so does another window of the application.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_title_is_not_gone_while_its_window_is_open() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("hiding");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Edit", "role": "button", "wait_for_window": "Editor"}),
    );
    assert!(ok, "{answer}");
    let press = |button: &str, text: &str| {
        json!({"window": "Editor", "find": button, "role": "button",
               "wait_for_gone": text, "wait_timeout": 5})
    };

    let started = Instant::now();
    let (ok, answer, _) = session.call("InvokeElement", press("Preview", "Applying changes"));
    let took = started.elapsed();
    assert!(ok, "{answer}");
    assert!(took >= Duration::from_millis(1400), "{took:?}: {answer}");
    app.says("applied");

    // Nothing happens to a title that no work changes, and the answer names it.
    let mut stays = press("Preview", "Form App");
    stays["wait_timeout"] = json!(2);
    let (ok, answer, _) = session.call("InvokeElement", stays);
    assert!(!ok && answer.contains("still in the title of"), "{answer}");

    let (ok, answer, _) = session.call("InvokeElement", press("Check", "Editor"));
    assert!(!ok && answer.contains("was not seen to go"), "{answer}");
    assert!(answer.contains("Line 1 is not valid."), "{answer}");
    let (ok, answer, _) = session.call("App", json!({"mode": "close", "name": "Not valid"}));
    assert!(ok, "{answer}");

    let started = Instant::now();
    let (ok, answer, _) = session.call("InvokeElement", press("OK", "Editor"));
    let took = started.elapsed();
    assert!(ok && answer.contains("its window closed"), "{answer}");
    assert!(took < Duration::from_millis(1400), "{took:?}: {answer}");
}

/// Steps of a batch, each with what became of it.
fn step_dispositions(result: &Value) -> Vec<String> {
    result["structuredContent"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|step| step["disposition"].as_str().map(str::to_string))
        .collect()
}

/// A choice that the application asks about first answers with the question.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_dialog_a_written_value_brings_up_is_told() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");
    let choose = |text: &str| {
        json!({
            "window": app.title, "find": "Mode", "role": "combobox", "clear": true,
            "text": text, "report_text": true,
        })
    };
    let (ok, answer, _) = session.call("Type", choose("Fast"));
    assert!(ok && !answer.contains("Opened window"), "{answer}");
    app.says("mode Fast");
    let (ok, answer, _) = session.call("Type", choose("Reset"));
    assert!(
        ok && answer.contains("Opened window \"Reset settings\""),
        "{answer}"
    );
    assert!(
        answer.contains("All settings in C:\\Work return to their defaults"),
        "{answer}"
    );
    assert!(!answer.contains("Window text now showing"), "{answer}");
    // The last button is No, whatever it is called here.
    let buttons: Vec<_> = answer
        .lines()
        .filter(|line| line.contains("id=") && line.contains(" button "))
        .filter(|line| line.contains('Y') || line.contains('N'))
        .collect();
    assert!(buttons.len() >= 2, "{answer}");
    let no = buttons.iter().find(|line| line.contains('N')).unwrap();
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"element_id": id_of(no, " button ")}),
    );
    assert!(ok, "{answer}");
    app.says("answer No");

    // The same of several fields written at once.
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title}));
    assert!(text.starts_with("UI Tree:"), "{text}");
    let mode = id_of(&text, "combobox");
    let (ok, _, _) = session.call("MultiEdit", json!({"labels": [[mode, "Plain"]]}));
    assert!(ok);
    let (ok, answer, _) = session.call("MultiEdit", json!({"labels": [[mode, "Reset"]]}));
    assert!(
        ok && answer.contains("Opened window \"Reset settings\""),
        "{answer}"
    );
}

/// What a field holds is told the way a Snapshot shows it.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_value_reads_the_same_wherever_it_is_told() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");
    let shown = "\"C:\\Work\\\"a\"␍␊second␉line\"";
    let written = "C:\\Work\\\"a\"\nsecond\tline";
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title, "find": "Note"}));
    let note = text
        .lines()
        .find(|line| line.contains("id=") && line.contains("Note"))
        .map(|line| id_of(line, "Note"))
        .unwrap();
    let (ok, answer, _) = session.call(
        "Type",
        json!({"label": note, "text": written, "clear": true}),
    );
    assert!(ok && answer.contains(shown), "{answer}");
    let (ok, answer, _) = session.call("MultiEdit", json!({"labels": [[note, written]]}));
    assert!(ok && answer.contains(shown), "{answer}");
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title, "find": "Note"}));
    assert!(text.contains(shown), "{text}");
}

/// A batch is as sure as its steps: one seen to work only after its action
/// returned is no reason for doubt, and one that is not seen to is.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_batch_is_confirmed_when_each_of_its_steps_is() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");
    let open = json!({
        "tool": "InvokeElement", "window": app.title, "find": "Options", "role": "button",
        "opens_window": true,
    });
    let close =
        json!({"tool": "InvokeElement", "window": "@opened", "find": "OK", "role": "button"});
    let (ok, answer, result) =
        session.call("Sequence", json!({"steps": [open.clone(), close.clone()]}));
    assert!(ok, "{answer}");
    assert_eq!(step_dispositions(&result), ["delivered_verified"; 2]);
    assert!(
        answer.starts_with("disposition: delivered_verified"),
        "{answer}"
    );

    // The marker of the title goes with the press; gone already, its absence
    // says nothing of the second one.
    let save = json!({
        "tool": "InvokeElement", "window": app.title, "find": "Save", "role": "button",
        "verify": {"window": app.title, "title_excludes": "*"},
    });
    let (ok, answer, result) = session.call("Sequence", json!({"steps": [save.clone()]}));
    assert!(ok, "{answer}");
    assert_eq!(step_dispositions(&result), ["delivered_verified"]);
    assert!(
        answer.starts_with("disposition: delivered_verified"),
        "{answer}"
    );
    let (ok, answer, result) = session.call("Sequence", json!({"steps": [save, open, close]}));
    assert!(ok, "{answer}");
    assert_eq!(
        step_dispositions(&result),
        [
            "delivered_unverified",
            "delivered_verified",
            "delivered_verified"
        ]
    );
    assert!(
        answer.starts_with("disposition: delivered_unverified"),
        "{answer}"
    );
}

/// A window is shown before it answers: reading it as soon as it opened waits
/// for that, and no longer.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_window_that_has_just_opened_is_read_once_it_answers() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");
    // From inside a UI Automation call, which ends when the window closes.
    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "Menu", "window": app.title, "path": ["Tools", "Slowly"], "opens_window": true},
            {"tool": "Snapshot", "window": "@opened", "role": "button"},
        ]}),
    );
    assert!(ok && answer.contains("\"Ready\""), "{answer}");
    assert!(!answer.contains("incomplete"), "{answer}");
    let (ok, answer, _) = session.call("App", json!({"mode": "close", "name": "Slow window"}));
    assert!(ok, "{answer}");

    // From a message, with nothing left open in the application.
    let (_, text, _) = session.call("Snapshot", json!({"window": app.title, "find": "Wait"}));
    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "Click", "label": id_of(&text, "\"Wait\""), "opens_window": true},
            {"tool": "Snapshot", "window": "@opened", "role": "button"},
        ]}),
    );
    assert!(ok && answer.contains("\"Ready\""), "{answer}");
    assert!(!answer.contains("incomplete"), "{answer}");
    assert!(!answer.contains("window messages"), "{answer}");
}

/// A Sequence continues when the step right after opening a modal dialog
/// explicitly targets that dialog, and still stops when the next step targets
/// the parent window or another title.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_sequence_continues_into_a_dialog_named_by_the_next_step() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");

    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "Menu", "window": app.title, "path": ["Tools", "Slowly"]},
            {"tool": "WaitFor", "condition": "window_open", "text": "Slow window"},
            {"tool": "Snapshot", "window": "Slow window", "role": "button"},
        ]}),
    );
    assert!(ok && answer.contains("\"Ready\""), "{answer}");
    let (ok, closed, _) = session.call("App", json!({"mode": "close", "name": "Slow window"}));
    assert!(ok, "{closed}");

    let (ok, stopped, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "Menu", "window": app.title, "path": ["Tools", "Slowly"]},
            {"tool": "Snapshot", "window": app.title, "role": "button"},
        ]}),
    );
    assert!(
        !ok && stopped.contains("Stopped at step 1 of 2"),
        "{stopped}"
    );
    let (ok, closed, _) = session.call("App", json!({"mode": "close", "name": "Slow window"}));
    assert!(ok, "{closed}");
}

/// Items of one name among the controls that came up are told apart.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn new_items_of_one_name_are_told_apart() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("choice");
    let (ok, answer, result) = session.call(
        "InvokeElement",
        json!({
            "window": app.title, "find": "Options", "role": "button", "wait_for_window": "All options",
        }),
    );
    assert!(ok, "{answer}");
    for above in ["Program", "System"] {
        let line = format!("under \"{above}\"");
        assert!(
            line_of(&answer, &line).contains("\"Other settings\""),
            "{answer}"
        );
    }
    let under: Vec<_> = result["structuredContent"]["new_elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|element| element.get("under"))
        .collect();
    assert_eq!(under, [&json!(["Program"]), &json!(["System"])]);
}

/// A point is pressed in the window named for it: one that has just opened,
/// without a Snapshot of it, and one that another window covers there.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_point_is_pressed_in_the_window_named_for_it() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("canvas");
    let at = json!([400, 420]);
    let (ok, answer, _) = session.call(
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Palette", "role": "button", "opens_window": true},
            {"tool": "Click", "window": "@opened", "loc": at},
            {"tool": "Screenshot", "window": "@opened"},
        ]}),
    );
    assert!(ok, "{answer}");
    app.says("palette");
    let (ok, answer, _) = session.call("Click", json!({"window": app.title, "loc": at}));
    assert!(ok, "{answer}");
    app.says("canvas");
    let (ok, answer, _) = session.call("Click", json!({"window": "Palette", "loc": [100, 100]}));
    assert!(!ok && answer.contains("not_delivered"), "{answer}");
    assert!(answer.contains("outside the window"), "{answer}");
}

/// A background right-click that opens a context menu lists its items and ids;
/// a click with no visible effect stays delivered_unverified.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_background_click_reports_an_opened_menu_and_its_item_ids() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("canvas");
    let at = json!([300, 350]);

    let (ok, answer, _) = session.call(
        "Click",
        json!({"window": app.title, "loc": at, "button": "right"}),
    );
    assert!(ok, "{answer}");
    assert!(
        answer.contains("Copy item") && answer.contains("Delete item") && answer.contains("id="),
        "expected menu items with ids: {answer}"
    );
    let copy_id = id_of(&answer, "\"Copy item\"");
    let (ok, chosen, _) = session.call("InvokeElement", json!({"element_id": copy_id}));
    assert!(ok, "{chosen}");
    app.says("menu copy");

    let (ok, idle, _) = session.call("Click", json!({"window": app.title, "loc": [700, 500]}));
    assert!(
        ok && idle.contains("delivered_unverified")
            && idle.contains("No window, menu, or visible change"),
        "{idle}"
    );
}

/// Custom-drawn areas accept background Scroll, Type and MultiEdit with
/// window + loc, and refuse points outside the named window.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn scroll_type_and_multi_edit_accept_window_and_loc_on_a_canvas() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("canvas");
    let at = json!([300, 350]);

    let (ok, answer, _) = session.call(
        "Scroll",
        json!({"window": app.title, "loc": at, "direction": "down", "wheel_times": 1}),
    );
    assert!(ok, "{answer}");
    app.says("wheel");

    let (ok, outside, _) = session.call(
        "Scroll",
        json!({"window": app.title, "loc": [10, 10], "direction": "down"}),
    );
    assert!(!ok && outside.contains("outside the window"), "{outside}");

    let (ok, answer, _) = session.call(
        "Type",
        json!({"window": app.title, "loc": at, "text": "hi"}),
    );
    assert!(ok, "{answer}");
    app.says("canvas text hi");

    let (ok, outside, _) = session.call(
        "Type",
        json!({"window": app.title, "loc": [10, 10], "text": "no"}),
    );
    assert!(!ok && outside.contains("outside the window"), "{outside}");

    let (ok, outside, _) = session.call(
        "MultiEdit",
        json!({"window": app.title, "locs": [[10, 10, "no"]]}),
    );
    assert!(!ok && outside.contains("outside the window"), "{outside}");
}

/// A dialog that comes a moment after a double-click is part of its answer.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_dialog_that_follows_a_double_click_is_waited_for() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("parts");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({
            "window": app.title, "find": "part late", "role": "listitem", "action": "double_click",
        }),
    );
    assert!(ok && answer.contains("delivered_verified"), "{answer}");
    assert!(answer.contains("does not fit there"), "{answer}");
}

/// Measures dispatch with an explicit window wait so capturing a picture
/// cannot consume the time budget for the selection check.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_double_click_dispatches_as_soon_as_the_native_row_is_selected() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("parts");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({
            "window": app.title, "find": "part late", "role": "listitem", "action": "double_click",
            "wait_for_window": "Parts",
        }),
    );
    assert!(ok && answer.contains("delivered_verified"), "{answer}");
    assert!(answer.contains("does not fit there"), "{answer}");
    let delivery_ms: u64 = answer
        .split_once("delivery=")
        .and_then(|(_, rest)| rest.split_once(','))
        .and_then(|(value, _)| value.parse().ok())
        .unwrap_or_else(|| panic!("missing delivery timing: {answer}"));
    assert!(delivery_ms < 300, "{answer}");
}

/// A list is read for the rows it shows, however many it has.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_long_list_is_read_whole_for_the_rows_it_shows() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let mut app = FormApp::launch("rows");
    let window = app.title.clone();
    let read = |session: &mut Session| {
        let started = Instant::now();
        let (ok, text, _) = session.call("Snapshot", json!({"window": window}));
        let took = started.elapsed();
        assert!(ok && took < Duration::from_secs(1), "{took:?}: {text}");
        text
    };
    let text = read(&mut session);
    for (name, shown) in [
        ("\"row 1\"", "unchecked"),
        ("\"row 2\"", " checked"),
        ("\"row 2\"", "value 2"),
    ] {
        assert!(
            line_of(&text, name).replace('=', " ").contains(shown),
            "{text}"
        );
    }
    assert!(text.contains("headeritem \"Value\""), "{text}");
    assert!(!text.contains("\"row 100\""), "{text}");

    // The rows read so are the ones acted on.
    app.ask("middle");
    app.says("in the middle");
    let text = read(&mut session);
    assert!(!text.contains("\"row 2\""), "{text}");
    let (ok, answer, _) = session.call(
        "InvokeElement",
        json!({"element_id": id_of(&text, "\"row 10003\""), "action": "select"}),
    );
    assert!(ok, "{answer}");
    app.says("selected row 10003");
    let text = read(&mut session);
    assert!(
        line_of(&text, "\"row 10003\"").contains("selected"),
        "{text}"
    );
    assert!(
        !line_of(&text, "\"row 10004\"").contains("selected"),
        "{text}"
    );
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

/// What a window that answers UI Automation shows of its choices, and what
/// changing them answers.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn choices_are_read_and_made_for_what_they_are() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("settings");
    let window = app.title.clone();
    let full = format!("{}.ext", "long".repeat(24));

    // The whole text of a combo box with a field in it.
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": window, "find": "File name", "full_value": true}),
    );
    assert!(text.contains(&full), "{text}");

    // A row's box is told apart from its selection.
    let (_, text, _) = session.call("Snapshot", json!({"window": window, "find": "bar"}));
    assert!(line_of(&text, "Print bar").contains("checked"), "{text}");
    assert!(line_of(&text, "Draw bar").contains("unchecked"), "{text}");

    // Rows of one name are counted by what their other columns hold.
    let verify = |find: &str, count: u32| {
        json!({"steps": [{"tool": "Pause", "ms": 0, "verify": {
            "window": window, "role": "listitem", "find": find, "find_value": true,
            "count": count, "timeout": 2,
        }}]})
    };
    let (ok, text, _) = session.call("Sequence", verify("output", 2));
    assert!(ok, "{text}");
    let (ok, text, _) = session.call("Sequence", verify("output", 3));
    assert!(!ok && text.contains("count 2"), "{text}");

    // A number out of the range of its buttons is held, and said to be.
    let margin = {
        let (_, text, _) = session.call("Snapshot", json!({"window": window, "role": "edit"}));
        id_of(&text, "\"Margin\"")
    };
    let (ok, text, _) = session.call(
        "Type",
        json!({"label": margin, "text": "31", "clear": true}),
    );
    assert!(ok && text.contains("from 0 to 30"), "{text}");
    assert!(text.contains("outside"), "{text}");
    assert!(text.contains("may check or apply it later"), "{text}");

    // A double-click that only selects its row does not read as more.
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": window, "role": "listitem", "find": "Sub"}),
    );
    let row = id_of(&text, "\"Sub\"");
    let (_, text, _) = session.call(
        "InvokeElement",
        json!({"element_id": row, "action": "double_click"}),
    );
    assert!(
        text.contains("was not selected before and now is"),
        "{text}"
    );
    let (_, text, _) = session.call(
        "InvokeElement",
        json!({"element_id": row, "action": "double_click"}),
    );
    assert!(text.contains("was selected already"), "{text}");

    // Choosing in an open list closes the list, not the window.
    let (ok, text, _) = session.call(
        "InvokeElement",
        json!({"window": window, "find": "Kind", "role": "combobox", "action": "expand"}),
    );
    assert!(ok, "{text}");
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": window, "role": "listitem", "find": "Startup module"}),
    );
    assert!(text.contains("Startup module"), "{text}");
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "text_exists", "text": "Fixed cycle", "window_name": window, "timeout": 3}),
    );
    assert!(ok, "{text}");
    let (ok, text, _) = session.call(
        "InvokeElement",
        json!({"window": window, "find": "Startup module", "role": "listitem", "action": "select"}),
    );
    assert!(ok, "{text}");
    app.says("kind Startup module");
    assert!(!text.contains("The window closed."), "{text}");
    assert!(text.contains("Startup module"), "{text}");
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": window, "role": "listitem", "find": "Fixed cycle"}),
    );
    assert!(text.contains("Matches: 0"), "{text}");
}

/// A menu path that ends at a menu of its own opens it and says so.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_menu_path_that_ends_at_a_submenu_lists_it() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("settings");
    let (ok, text, _) = session.call(
        "Sequence",
        json!({"steps": [{"tool": "Menu", "window": app.title, "path": ["Tools", "Customize"]}]}),
    );
    assert!(ok, "{text}");
    assert!(text.contains("none of its items was chosen"), "{text}");
    assert!(text.contains("delivered_verified"), "{text}");
    let toolbars = id_of(&text, "\"Toolbars\"");
    let (ok, text, _) = session.call("InvokeElement", json!({"element_id": toolbars}));
    assert!(ok, "{text}");
    app.says("chose Toolbars");
}

/// The same choices in a dialog that holds up UI Automation.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn choices_of_a_dialog_are_read_without_ui_automation() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let app = FormApp::launch("modal");
    let (_, text, _) = session.call(
        "InvokeElement",
        json!({"window": app.title, "find": "Open", "role": "button"}),
    );
    if let Some(described) = text.lines().find(|line| line.contains("with buttons")) {
        let buttons = described.split("It also has").next().unwrap();
        assert!(!buttons.contains("Reset all"), "{described}");
        assert!(
            described.contains("checkbox \"Reset all\" (checked)"),
            "{described}"
        );
    }
    let dialog = "Settings dialog";
    let (_, text, _) = session.call("Snapshot", json!({"window": dialog, "role": "slider"}));
    assert!(text.contains("40 (0-200)"), "{text}");
    let (_, text, _) = session.call("Snapshot", json!({"window": dialog, "role": "listitem"}));
    assert!(line_of(&text, "input").contains("checked"), "{text}");
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": dialog, "find": "File name", "full_value": true}),
    );
    assert!(
        text.contains(&format!("{}.ext", "long".repeat(24))),
        "{text}"
    );
    let (ok, text, _) = session.call(
        "InvokeElement",
        json!({"window": dialog, "find": "Kind", "role": "combobox", "action": "expand"}),
    );
    assert!(ok, "{text}");
    let (_, text, _) = session.call(
        "Snapshot",
        json!({"window": dialog, "find": "Startup module", "role": "listitem"}),
    );
    let (ok, text, _) = session.call(
        "InvokeElement",
        json!({"element_id": id_of(&text, "Startup module")}),
    );
    assert!(ok, "{text}");
    app.says("kind Startup module");
    assert!(!text.contains("The window closed."), "{text}");

    // Which of two buttons of one name a wait found, and only the one meant.
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "element_enabled", "text": "OK", "window_name": app.title, "timeout": 3}),
    );
    assert!(ok && text.contains("in \"Settings dialog\""), "{text}");
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "element_enabled", "text": "OK", "window_name": app.title,
               "this_window_only": true, "timeout": 1}),
    );
    assert!(!ok, "{text}");
    let (ok, text, _) = session.call(
        "InvokeElement",
        json!({"window": dialog, "find": "OK", "role": "button"}),
    );
    assert!(ok, "{text}");
    app.says("dialog closed");
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "element_enabled", "text": "OK", "window_name": app.title,
               "this_window_only": true, "timeout": 3}),
    );
    assert!(ok && text.contains(&app.title), "{text}");
}

/// A window that answers is judged by itself while another window of its
/// application does not, and one that does not is not said to lack something.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_busy_window_does_not_hide_what_the_progress_window_shows() {
    let _desktop = desktop_lock();
    let mut session = Session::start();
    let mut app = FormApp::launch("progress");
    let progress = format!("Working {}", app.child.id());
    app.ask("hang");
    app.says("hanging");
    let (ok, text, _) = session.call(
        "Sequence",
        json!({"steps": [{"tool": "Pause", "ms": 0, "verify": {
            "window": progress, "role": "button", "find": "Cancel", "count": 1, "timeout": 2,
        }}]}),
    );
    assert!(ok, "{text}");
    assert!(text.contains("is not responding"), "{text}");
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "element_exists", "text": "Done",
               "window_name": format!("pid:{} Form App", app.child.id()), "timeout": 2}),
    );
    assert!(!ok && text.contains("is not responding"), "{text}");
    assert!(text.contains(&progress), "{text}");
    app.says("awake");
    let (ok, text, _) = session.call(
        "WaitFor",
        json!({"condition": "element_exists", "text": "Done",
               "window_name": format!("pid:{} Form App", app.child.id()), "timeout": 5}),
    );
    assert!(ok, "{text}");
}
