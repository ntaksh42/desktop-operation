//! The server's default mode against a window of another process: everything
//! works while the window stays behind the user's, and the foreground is never
//! taken. Unlike the other interactive tests these send no input, so they can
//! run while someone is using the computer.

#![cfg(target_os = "windows")]

mod harness;

use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use desktop_operation::params::{BoolOrString, ListOrString};
use desktop_operation::semantic::ElementAction;
use desktop_operation::state::{self, ElementNode};
use desktop_operation::tools::click::{self, ClickButton, ClickParams};
use desktop_operation::tools::invoke_element::{self, InvokeElementParams};
use desktop_operation::tools::multi_select::{self, MultiSelectParams};
use desktop_operation::tools::scroll::{self, ScrollParams};
use desktop_operation::tools::snapshot::{self, SnapshotParams};
use desktop_operation::tools::typing::{self, TypeParams};
use desktop_operation::tools::wait_for::{self, WaitForParams};
use desktop_operation::{background, input_sim, window};
use harness::mcp::{McpServer, result_text};
use harness::{TestApp, desktop_lock};
use serde_json::{Value, json};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SetWindowPos};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Whether someone used the mouse or keyboard in the last second. Switching or
/// closing windows by hand can bring the fixture to the front.
fn user_was_active() -> bool {
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        GetLastInputInfo(&mut last).as_bool() && GetTickCount().wrapping_sub(last.dwTime) < 1000
    }
}

/// The fixture window, watched for taking the foreground until it is dropped.
struct App {
    child: Child,
    title: String,
    done: Arc<AtomicBool>,
    /// Longest the application held the foreground, in milliseconds.
    held: Arc<AtomicU32>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl App {
    fn launch(title: &str) -> Self {
        background::set_default(true);
        let title = format!("{title} {}", std::process::id());
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/focus_free_app.ps1"
        );
        let child = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script])
            .args(["-Title", &title])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("start the fixture");
        let pid = child.id();
        let done = Arc::new(AtomicBool::new(false));
        let held = Arc::new(AtomicU32::new(0));
        let watcher = std::thread::spawn({
            let (done, held) = (Arc::clone(&done), Arc::clone(&held));
            move || {
                // Since when, and whether that was the application's doing.
                let mut since: Option<(Instant, bool)> = None;
                while !done.load(Ordering::Relaxed) {
                    if window::foreground_window().is_some_and(|window| window.pid == pid) {
                        let (since, taken) =
                            since.get_or_insert_with(|| (Instant::now(), !user_was_active()));
                        if *taken {
                            let held_for = since.elapsed().as_millis() as u32 + 1;
                            held.fetch_max(held_for, Ordering::Relaxed);
                        }
                    } else {
                        since = None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        let app = Self {
            child,
            title,
            done,
            held,
            watcher: Some(watcher),
        };
        // WaitFor matches titles fuzzily. Another running fixture can show
        // "ready" before this process has created its own window.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !window::list_current_windows()
            .iter()
            .any(|window| window.pid == pid && window.title == app.title)
        {
            assert!(
                Instant::now() < deadline,
                "window {:?} did not open",
                app.title
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        app.wait("ready");
        app
    }

    fn window(&self) -> Option<String> {
        Some(self.title.clone())
    }

    fn snapshot(&self) -> String {
        snapshot::snapshot(&SnapshotParams {
            window: self.window(),
            ..Default::default()
        })
        .expect("Snapshot failed")
        .text
    }

    /// The elements with this name and type, from the last Snapshot.
    fn nodes(&self, kind: &str, name: &str) -> Vec<ElementNode> {
        state::current_state()
            .expect("no Snapshot")
            .nodes()
            .filter(|node| node.control_type == kind && node.name == name)
            .cloned()
            .collect()
    }

    fn node(&self, kind: &str, name: &str) -> ElementNode {
        self.nodes(kind, name)
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("no {kind} {name:?} in the last Snapshot"))
    }

    fn id(&self, kind: &str, name: &str) -> u64 {
        self.node(kind, name).element_id
    }

    fn wait(&self, text: &str) {
        let waited = wait_for::wait_for(WaitForParams {
            condition: "text_exists".to_string(),
            text: Some(text.to_string()),
            window_name: self.window(),
            timeout: Some(20.0),
            interval: Some(0.05),
            use_dom: None,
            ..Default::default()
        });
        waited.unwrap_or_else(|error| panic!("{error}"));
    }

    /// Asserts that the foreground was not taken for longer than it takes to
    /// give it back. Times when a person brought it forward do not count.
    fn assert_stayed_behind(&self, allowed: Duration) {
        let held = self.held.load(Ordering::Relaxed);
        assert!(
            u128::from(held) <= allowed.as_millis(),
            "the application held the foreground for {held}ms"
        );
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn act(id: u64, action: ElementAction) -> Result<String, String> {
    invoke_element::invoke_element(InvokeElementParams {
        element_id: Some(id),
        action: Some(action),
        ..Default::default()
    })
}

fn press(id: u64) -> Result<String, String> {
    act(id, ElementAction::Auto)
}

fn type_text(id: u64, text: &str, clear: bool) -> Result<String, String> {
    typing::type_text(TypeParams {
        named_target: Default::default(),
        text: text.to_string(),
        loc: None,
        label: Some(id as i64),
        clear: Some(BoolOrString::Bool(clear)),
        caret_position: None,
        report_text: None,
        press_enter: None,
    })
}

fn click_at(loc: (i32, i32), button: ClickButton) -> Result<String, String> {
    click::click(ClickParams {
        window: None,
        loc: Some(ListOrString::List(vec![loc.0, loc.1])),
        label: None,
        button: Some(button),
        clicks: None,
        modifier: None,
    })
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn controls_work_while_their_window_stays_behind() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Controls");
    app.snapshot();

    let message = press(app.id("button", "Press")).unwrap();
    assert!(message.starts_with("invoke element"), "{message}");
    assert!(message.contains("\"pressed 1\""), "{message}");

    // A click on a covered window's coordinates reaches what the Snapshot
    // showed there, not the window in front.
    let button = app.node("button", "Press");
    let message = click_at(button.center, ClickButton::Left).unwrap();
    assert!(message.contains("Press"), "{message}");
    app.wait("pressed 2");
    let message = click_at(button.center, ClickButton::Right).unwrap();
    assert!(message.contains("without the mouse"), "{message}");

    let check = app.id("checkbox", "Check");
    let message = act(check, ElementAction::Check).unwrap();
    assert!(message.contains("It is now checked"), "{message}");
    assert!(message.contains("check True"), "{message}");
    let message = act(check, ElementAction::Check).unwrap();
    assert!(message.contains("already checked"), "{message}");
    let message = act(check, ElementAction::Uncheck).unwrap();
    assert!(message.contains("It is now unchecked"), "{message}");
    // Unchecked, checked, partly checked: turning it off takes two steps.
    let three = app.id("checkbox", "Three");
    act(three, ElementAction::Check).unwrap();
    let message = act(three, ElementAction::Uncheck).unwrap();
    assert!(message.contains("It is now unchecked"), "{message}");

    let parent = app.id("treeitem", "parent");
    let message = act(parent, ElementAction::Expand).unwrap();
    assert!(message.contains("It is now expanded"), "{message}");
    let message = act(parent, ElementAction::Expand).unwrap();
    assert!(message.contains("already expanded"), "{message}");
    act(parent, ElementAction::Collapse).unwrap();

    let error = act(parent, ElementAction::Invoke).unwrap_err();
    assert!(error.contains("Nothing was sent"), "{error}");

    app.assert_stayed_behind(Duration::ZERO);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn text_is_entered_as_an_edit_and_read_back() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Text");
    app.snapshot();

    let one = app.id("edit", "One");
    let message = type_text(one, "first", true).unwrap();
    assert!(message.contains("now holds \"first\""), "{message}");
    // The application sees a modified field, so it would ask to save it.
    app.wait("one modified=True");
    let message = type_text(one, " second", false).unwrap();
    assert!(message.contains("now holds \"first second\""), "{message}");

    let message = type_text(app.id("edit", "Many"), "a\nb", true).unwrap();
    assert!(message.contains("Field now holds"), "{message}");

    let message = type_text(app.id("edit", "Secret"), "hunter2", true).unwrap();
    assert!(!message.contains("hunter2"), "{message}");
    assert!(message.contains("password"), "{message}");

    // A field that cuts the text off says so.
    let message = type_text(app.id("edit", "Limited"), "abcdef", true).unwrap();
    assert!(message.contains("Input warning"), "{message}");

    let error = type_text(app.id("edit", "Fixed"), "x", true).unwrap_err();
    assert!(error.contains("read-only"), "{error}");

    let text = app.snapshot();
    assert!(text.contains("value=\"first second\""), "{text}");
    assert!(
        !text.contains("hunter2"),
        "the Snapshot shows a password: {text}"
    );
    app.assert_stayed_behind(Duration::ZERO);
}

/// A field that shows its hint as text withdraws it when it gets the focus.
/// Text written without that reads back, and the application ignores it.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn text_written_over_a_hint_reaches_the_application() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Hint");
    app.snapshot();
    let hinted = app.id("combobox", "Hinted");
    let read = app.id("button", "Read hinted");

    let message = type_text(hinted, "first", true).unwrap();
    assert!(message.contains("now holds \"first\""), "{message}");
    press(read).unwrap();
    app.wait("hinted [first]");

    // Emptied, the field shows its hint again, which is not text to add to.
    type_text(hinted, "", true).unwrap();
    press(read).unwrap();
    app.wait("hinted []");
    let message = type_text(hinted, "second", false).unwrap();
    assert!(message.contains("now holds \"second\""), "{message}");
    press(read).unwrap();
    app.wait("hinted [second]");

    app.assert_stayed_behind(Duration::ZERO);
}

/// A dialog is also listed inside the window that owns it. With another
/// application's window over it, reading the owner still keeps the dialog's own
/// controls, and with them the ids already given out.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_dialogs_ids_outlive_a_snapshot_of_its_owner() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Dialog Ids");
    app.snapshot();
    invoke_element::invoke_element(InvokeElementParams {
        element_id: Some(app.id("button", "Message")),
        wait_for_window: Some("Question".to_string()),
        ..Default::default()
    })
    .unwrap();
    snapshot::snapshot(&SnapshotParams {
        window: Some(format!("pid:{} Question", app.child.id())),
        ..Default::default()
    })
    .unwrap();
    let ok = app.node("button", "OK");
    let (x, y, width, height) = window::get_window_rect(ok.owner_handle).unwrap();
    let cover = TestApp::launch_behind("Focus Free Cover");
    unsafe {
        SetWindowPos(
            HWND(cover.hwnd() as *mut _),
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE,
        )
    }
    .unwrap();
    assert!(cover.wait_until(Duration::from_secs(3), || {
        window::root_window_at(ok.center.0, ok.center.1) == Some(cover.hwnd())
    }));
    let text = app.snapshot();
    assert!(text.contains("button \"OK\""), "{text}");
    press(ok.element_id).unwrap();
    app.wait("message OK");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_slider_is_listed_with_its_range_and_set_by_number() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Slider");
    let text = app.snapshot();
    assert!(text.contains("value=\"0 (0-10)\""), "{text}");

    let volume = app.id("slider", "Volume");
    let message = type_text(volume, "7", false).unwrap();
    assert!(message.contains("now holds \"7 (0-10)\""), "{message}");
    app.wait("volume 7");

    let error = type_text(volume, "loud", true).unwrap_err();
    assert!(error.contains("takes a number"), "{error}");
    let error = type_text(volume, "11", true).unwrap_err();
    assert!(error.contains("from 0 to 10"), "{error}");

    let text = app.snapshot();
    assert!(text.contains("value=\"7 (0-10)\""), "{text}");
    app.assert_stayed_behind(Duration::ZERO);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn lists_and_combo_boxes_are_selected_and_scrolled() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Lists");
    app.snapshot();

    let items = [
        app.id("listitem", "item 1") as i64,
        app.id("listitem", "item 3") as i64,
    ];
    multi_select::multi_select(MultiSelectParams {
        locs: None,
        labels: Some(ListOrString::List(items.to_vec())),
        press_ctrl: None,
    })
    .unwrap();
    app.wait("items 2");

    let message = scroll::scroll(ScrollParams {
        named_target: Default::default(),
        loc: None,
        label: Some(items[0]),
        scroll_type: None,
        direction: None,
        wheel_times: Some(2),
        modifier: None,
    })
    .unwrap();
    assert!(message.starts_with("Scrolled vertical down"), "{message}");

    // Typing into a combo box selects the item with that text.
    let combo = app.id("combobox", "Combo");
    type_text(combo, "Blue", true).unwrap();
    app.wait("combo blue");
    let error = type_text(combo, "violet", true).unwrap_err();
    assert!(error.contains("no item"), "{error}");
    // So does picking it from the open list.
    let message = act(combo, ElementAction::Expand).unwrap();
    assert!(message.contains("It is now expanded"), "{message}");
    app.snapshot();
    act(app.id("listitem", "green"), ElementAction::Select).unwrap();
    app.wait("combo green");
    app.snapshot();
    act(app.id("combobox", "Combo"), ElementAction::Collapse).unwrap();

    // A combo box with a text field is typed into through the field, so that
    // the application hears of the new text and not only shows it.
    let path = app.id("combobox", "Path");
    type_text(path, r"C:\work\saved.txt", true).unwrap();
    app.wait(r"path edited C:\work\saved.txt");
    app.assert_stayed_behind(Duration::ZERO);
}

/// The application has to hear of a change, not just show it.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn selecting_tells_the_application() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Selection");
    app.snapshot();
    for (kind, name, heard) in [
        ("tabitem", "Tab two", "tab 1"),
        ("listitem", "row two", "rows 1"),
        ("treeitem", "parent", "tree parent"),
        ("radiobutton", "Right", "right True"),
    ] {
        let message = act(app.id(kind, name), ElementAction::Select).unwrap();
        assert!(message.contains("It is now selected"), "{message}");
        app.wait(heard);
    }
    press(app.id("menuitem", "File")).unwrap();
    app.snapshot();
    press(app.id("menuitem", "Open thing")).unwrap();
    app.wait("menu open");
    app.assert_stayed_behind(Duration::ZERO);
}

/// A row that does something only when double-clicked, as a parts list that
/// adds the part to a layout, is double-clicked with its window behind and
/// without starting a drag.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_row_is_double_clicked_without_the_mouse() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Double");
    app.snapshot();
    let cursor = input_sim::get_cursor_pos();
    let message = act(app.id("listitem", "row two"), ElementAction::DoubleClick).unwrap();
    assert!(message.contains("double_click"), "{message}");
    app.wait("double row two");
    assert_eq!(input_sim::get_cursor_pos(), cursor);
    app.assert_stayed_behind(Duration::ZERO);
    // The list is not left waiting for a drag to end.
    press(app.id("button", "Press")).unwrap();
    app.wait("pressed 1");
}

/// Selecting the row is part of a double-click, and repaints the row; that
/// alone must not be reported as the double-click taking effect.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_double_click_that_does_nothing_is_not_reported_as_taking_effect() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Inert");
    app.snapshot();
    let message = act(app.id("listitem", "inert two"), ElementAction::DoubleClick).unwrap();
    assert!(
        !message.contains("picture changed"),
        "the selection was taken for the double-click: {message}"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_dialog_neither_blocks_the_call_nor_keeps_the_foreground() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Modal");
    let dialog = format!("{} Dialog", app.title);
    for button in ["Ask", "Ask later"] {
        app.snapshot();
        let press_button = app.id("button", "Press");
        let started = Instant::now();
        let message = invoke_element::invoke_element(InvokeElementParams {
            element_id: Some(app.id("button", button)),
            wait_for_window: (button == "Ask later").then(|| dialog.to_uppercase()),
            wait_for: Some("Accept".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "{message}");
        assert!(
            message.contains(&dialog)
                && (button == "Ask" || message.contains("Observed new window")),
            "{message}"
        );
        // The window behind the dialog takes no input, and the pattern call
        // would go through all the same.
        let error = press(press_button).unwrap_err();
        assert!(error.contains("answer the dialog first"), "{error}");

        std::thread::sleep(Duration::from_millis(400));
        app.assert_stayed_behind(Duration::ZERO);
        snapshot::snapshot(&SnapshotParams {
            window: Some(dialog.clone()),
            ..Default::default()
        })
        .unwrap();
        press(app.id("button", "Accept")).unwrap();
        app.wait("answered OK");
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_window_wait_ignores_the_existing_target_and_never_repeats_a_press() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Existing Window");
    app.snapshot();
    let error = invoke_element::invoke_element(InvokeElementParams {
        element_id: Some(app.id("button", "Press")),
        wait_for_window: Some(app.title.clone()),
        wait_timeout: Some(0.3),
        ..Default::default()
    })
    .unwrap_err();
    assert!(
        error.contains("Timed out waiting for a new window") && error.contains("sent=yes"),
        "{error}"
    );
    app.wait("pressed 1");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn an_element_is_waited_for_or_refused_but_never_guessed() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Identity");
    app.snapshot();
    let rebuilt = app.id("button", "Rebuilt");
    let twins = app.nodes("button", "Twin");
    assert_eq!(twins.len(), 2);

    press(twins[1].element_id).unwrap();
    app.wait("twin 2");

    // A control that was replaced is not mistaken for its successor, which has
    // another automation id here.
    press(app.id("button", "Rebuild")).unwrap();
    let error = press(rebuilt).unwrap_err();
    assert!(error.contains("Call Snapshot"), "{error}");
    assert!(error.contains("Nothing was sent"), "{error}");

    let message = invoke_element::invoke_element(InvokeElementParams {
        element_id: Some(app.id("button", "Slow")),
        wait_for: Some("slow done".to_string()),
        ..Default::default()
    })
    .unwrap();
    assert!(message.contains("appeared after"), "{message}");
    let error = invoke_element::invoke_element(InvokeElementParams {
        element_id: Some(app.id("button", "Press")),
        wait_for: Some("never shown".to_string()),
        wait_timeout: Some(0.3),
        ..Default::default()
    })
    .unwrap_err();
    assert!(error.contains("do not repeat it"), "{error}");
    app.wait("pressed 1");

    // Enabled 400ms after the press that asks for it.
    press(app.id("button", "Enable late")).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    app.snapshot();
    press(app.id("button", "Late target")).unwrap();
    app.wait("late pressed");
    app.assert_stayed_behind(Duration::ZERO);
}

/// The id Snapshot printed for an element.
fn printed_id(text: &str, kind: &str, name: &str) -> u64 {
    let line = text
        .lines()
        .find(|line| line.contains(&format!("{kind} \"{name}\"")))
        .unwrap_or_else(|| panic!("no {kind} {name:?} in {text}"));
    let id = line.split("id=").nth(1).expect("an id");
    id.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .expect("a number")
}

fn snapshot_over_mcp(server: &mut McpServer, id: u64, app: &App) -> String {
    let response = server.call_tool(id, "Snapshot", json!({"window": app.title}));
    let text = result_text(&response);
    assert!(
        text.contains(&format!("window \"{}\"", app.title)),
        "Snapshot did not capture {:?}: {text}",
        app.title
    );
    text
}

fn disposition(response: &Value) -> &Value {
    &response["result"]["structuredContent"]["disposition"]
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn vision_with_a_window_returns_its_image_and_actionable_ids() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Vision");
    let mut server = McpServer::spawn("");
    server.initialize();
    let snapshot = server.call_tool(
        2,
        "Snapshot",
        json!({"window": app.title, "find": "Press", "role": "button", "use_vision": true}),
    );
    let report = result_text(&snapshot);
    assert!(
        report.contains("Screenshot Window: Focus Free Vision"),
        "{report}"
    );
    assert!(
        report.contains("Screenshot Coordinate Transform:"),
        "{report}"
    );
    let press = printed_id(&report, "button", "Press");

    let screenshot = server.call_tool(3, "Screenshot", json!({"window": app.title}));
    let dimensions = |reply: &Value| {
        let png = reply["result"]["content"]
            .as_array()
            .and_then(|blocks| blocks.iter().find(|block| block["type"] == "image"))
            .and_then(|block| block["data"].as_str())
            .expect("an image in the response");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png)
            .expect("valid Base64");
        let image = image::load_from_memory(&bytes).expect("a decodable PNG");
        (image.width(), image.height())
    };
    assert_eq!(dimensions(&snapshot), dimensions(&screenshot));

    let result = server.call_tool(
        4,
        "InvokeElement",
        json!({"element_id": press, "wait_for": "pressed 1"}),
    );
    assert_eq!(steps(&result), [(json!("yes"), json!(true))]);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn doctor_probes_the_selected_window_without_returning_an_image() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Doctor");
    let mut server = McpServer::spawn("");
    server.initialize();
    let result = server.call_tool(2, "Doctor", json!({"window":app.title}));
    let value: Value = serde_json::from_str(&result_text(&result)).unwrap();
    let probe = &value["checks"]["window_capture"];
    assert_eq!(probe["ok"], true, "{value}");
    assert_eq!(probe["method"], "PrintWindow");
    assert_eq!(result["result"]["content"].as_array().unwrap().len(), 1);
    app.assert_stayed_behind(Duration::ZERO);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn named_window_waits_bind_opened_and_report_delivery_separately() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Window Wait");
    let mut server = McpServer::spawn("");
    server.initialize();
    let dialog = format!("{} Dialog", app.title);
    for (index, both) in [false, true].into_iter().enumerate() {
        let result = server.call_tool(2 + index as u64, "Sequence", json!({"steps":[
            {"tool":"InvokeElement","window":app.title,"find":"Ask later","wait_for_window":dialog,"opens_window":both},
            {"tool":"InvokeElement","window":"@opened","find":"Accept","role":"button"}
        ]}));
        assert_ne!(result["result"]["isError"], json!(true), "{result}");
        let steps = &result["result"]["structuredContent"]["steps"];
        assert_eq!(steps[0]["window_wait"]["met"], true, "{result}");
        assert_eq!(steps[0]["opened"], true);
        assert_eq!(steps[1]["action_ok"], true);
        app.wait("answered OK");
    }
    let missed = server.call_tool(4, "Sequence", json!({"steps":[
        {"tool":"InvokeElement","window":app.title,"find":"Press","wait_for_window":"Never opened","wait_timeout":0.3},
        {"tool":"InvokeElement","window":"@opened","find":"Accept"}
    ]}));
    assert_eq!(missed["result"]["isError"], true, "{missed}");
    let steps = missed["result"]["structuredContent"]["steps"]
        .as_array()
        .unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["window_wait"]["met"], false);
    assert_eq!(steps[0]["outcome"], "wait_timed_out");
    assert_ne!(steps[0]["disposition"], "not_delivered");
    app.wait("pressed 1");
}

/// The window a step opened is acted on without its title, in the same call.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_sequence_acts_on_the_window_a_step_opened() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Opened");
    let mut server = McpServer::spawn("");
    server.initialize();

    // Untitled, with its controls late and one named as in the main window.
    let started = Instant::now();
    let box_used = server.call_tool(
        2,
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Open box", "opens_window": true},
            {"tool": "Type", "window": "@opened", "role": "edit", "text": "typed"},
            {"tool": "InvokeElement", "window": "@opened", "find": "Press"},
        ]}),
    );
    println!("box: {:?} {}", started.elapsed(), result_text(&box_used));
    assert_ne!(box_used["result"]["isError"], json!(true), "{box_used}");
    app.wait("box typed");

    // A standard dialog, which ends a call that did not expect it. The batch
    // outlasts the grace such a call gets.
    let started = Instant::now();
    let answered = server.call_tool(
        3,
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Message", "opens_window": true},
            {"tool": "Pause", "ms": 2500},
            {"tool": "InvokeElement", "window": "@opened", "find": "OK"},
        ]}),
    );
    println!("dialog: {:?} {}", started.elapsed(), result_text(&answered));
    assert_ne!(answered["result"]["isError"], json!(true), "{answered}");
    app.wait("message OK");

    // A window opened from the opened one takes its place.
    let nested = server.call_tool(
        4,
        "Sequence",
        json!({"steps": [
            {"tool": "InvokeElement", "window": app.title, "find": "Open box", "opens_window": true},
            {"tool": "InvokeElement", "window": "@opened", "find": "Ask box", "opens_window": true},
            {"tool": "InvokeElement", "window": "@opened", "find": "OK"},
        ]}),
    );
    println!("nested: {}", result_text(&nested));
    assert_ne!(nested["result"]["isError"], json!(true), "{nested}");
    app.wait("asked OK");

    // The main window has this button, menu and closed box's button; none is
    // in the opened window, so nothing is sent to them.
    let refused = [
        json!([{"tool": "InvokeElement", "window": "@opened", "find": "Slow"}]),
        json!([{"tool": "Menu", "window": "@opened", "path": ["File", "Open thing"]}]),
        json!([
            {"tool": "InvokeElement", "window": "@opened", "find": "Press"},
            {"tool": "InvokeElement", "window": "@opened", "find": "Press"},
        ]),
    ];
    let reasons = ["No control fits", "No control fits", "has closed"];
    for (index, (then, reason)) in refused.into_iter().zip(reasons).enumerate() {
        let mut steps = vec![json!(
            {"tool": "InvokeElement", "window": app.title, "find": "Open box", "opens_window": true}
        )];
        steps.extend(then.as_array().unwrap().iter().cloned());
        let answer = server.call_tool(5 + index as u64, "Sequence", json!({"steps": steps}));
        println!("refused: {}", result_text(&answer));
        assert_eq!(answer["result"]["isError"], json!(true), "{answer}");
        assert!(result_text(&answer).contains(reason), "{answer}");
    }
    // What the last box reported, not "menu open" or "pressed 1".
    app.wait("box ");
}

fn steps(response: &Value) -> Vec<(Value, Value)> {
    response["result"]["structuredContent"]["elements"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|step| (step["sent"].clone(), step["confirmed"].clone()))
        .collect()
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn the_response_tells_what_was_sent_and_what_was_seen() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Outcome");
    let mut server = McpServer::spawn("");
    server.initialize();
    let text = snapshot_over_mcp(&mut server, 2, &app);
    let id = |kind, name| printed_id(&text, kind, name);
    let (press, fixed) = (id("button", "Press"), id("treeitem", "parent"));
    let check = id("checkbox", "Check");

    // Pressed, though what was waited for never came.
    let late = server.call_tool(
        3,
        "InvokeElement",
        json!({"element_id": press, "wait_for": "never shown", "wait_timeout": 0.3}),
    );
    assert_eq!(late["result"]["isError"], json!(true), "{late}");
    let data = &late["result"]["structuredContent"];
    assert_eq!(data["outcome"], "wait_timed_out", "{late}");
    assert_eq!(data["waits"][0]["met"], json!(false), "{late}");
    assert_eq!(steps(&late), [(json!("yes"), json!(false))]);
    assert!(result_text(&late).contains("sent=yes"), "{late}");
    assert_eq!(disposition(&late), "delivered_unverified", "{late}");
    assert!(
        result_text(&late).starts_with("disposition: delivered_unverified (retry: unsafe)\n"),
        "{late}"
    );
    app.wait("pressed 1");

    // A tree item cannot be pressed, so the batch stops there.
    let stopped = server.call_tool(
        4,
        "InvokeElement",
        json!({"element_ids": [press, fixed, press], "action": "invoke"}),
    );
    assert_eq!(
        stopped["result"]["structuredContent"]["outcome"], "stopped",
        "{stopped}"
    );
    let sent: Vec<Value> = steps(&stopped).into_iter().map(|step| step.0).collect();
    assert_eq!(sent, ["yes", "no", "no"], "{stopped}");
    assert_eq!(disposition(&stopped), "partially_delivered", "{stopped}");
    app.wait("pressed 2");

    for (id, sent, outcome) in [(5, "yes", "delivered_verified"), (6, "no", "not_delivered")] {
        let checked = server.call_tool(
            id,
            "InvokeElement",
            json!({"element_id": check, "action": "check"}),
        );
        assert_eq!(steps(&checked), [(json!(sent), json!(true))], "{checked}");
        let data = &checked["result"]["structuredContent"];
        assert_eq!(disposition(&checked), outcome, "{checked}");
        let text = result_text(&checked);
        let (line, message) = text.split_once('\n').expect("a disposition line");
        assert!(line.starts_with("disposition: "), "{text}");
        assert_eq!(data["message"], json!(message));
        assert_eq!(data["elements"][0]["state"], "checked", "{checked}");
    }

    // Text that was shown all along proves nothing.
    let shown = server.call_tool(
        7,
        "InvokeElement",
        json!({"element_id": press, "wait_for": "Enable late"}),
    );
    assert_eq!(steps(&shown), [(json!("yes"), json!(false))], "{shown}");
    let shown = server.call_tool(
        8,
        "InvokeElement",
        json!({"element_id": press, "wait_for": "pressed 4"}),
    );
    assert_eq!(steps(&shown), [(json!("yes"), json!(true))], "{shown}");
    assert!(
        result_text(&shown).contains("Window text now showing: \"pressed 4\""),
        "{shown}"
    );

    let stale = server.call_tool(9, "InvokeElement", json!({"element_id": 1}));
    assert_eq!(
        stale["result"]["structuredContent"]["outcome"], "refused",
        "{stale}"
    );
    assert_eq!(disposition(&stale), "not_delivered", "{stale}");

    // The other action tools say the same: read back, not read back, refused.
    let text = snapshot_over_mcp(&mut server, 10, &app);
    for (call, name, outcome) in [
        (11, "One", "delivered_verified"),
        (12, "Secret", "delivered_unverified"),
        (13, "Fixed", "not_delivered"),
    ] {
        let typed = server.call_tool(
            call,
            "Type",
            json!({"label": printed_id(&text, "edit", name), "text": "x", "clear": true}),
        );
        assert_eq!(disposition(&typed), outcome, "{typed}");
        assert!(
            result_text(&typed).starts_with(&format!("disposition: {outcome} ")),
            "{typed}"
        );
    }
    app.assert_stayed_behind(Duration::ZERO);
}

/// Waiting for one application leaves the others usable, and the same one
/// alone, so that a later press is not taken for the earlier one's result.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_wait_holds_up_its_own_application_only() {
    let _desktop = desktop_lock();
    let slow = App::launch("Focus Free Waiting");
    let other = App::launch("Focus Free Other");
    let mut server = McpServer::spawn("");
    server.initialize();
    let text = snapshot_over_mcp(&mut server, 2, &slow);
    let wait = json!({
        "element_id": printed_id(&text, "button", "Slow"),
        "wait_for": "never shown",
        "wait_timeout": 4,
    });
    server.start_tool(3, "InvokeElement", wait);
    slow.wait("slow done");
    let text = snapshot_over_mcp(&mut server, 4, &other);
    let press = json!({"element_id": printed_id(&text, "button", "Press")});
    let started = Instant::now();
    server.start_tool(5, "InvokeElement", press);
    let first = server.next_response();
    println!("other application: {:?}", started.elapsed());
    assert_eq!(first["id"], json!(5), "{first}");
    assert!(result_text(&first).contains("pressed 1"), "{first}");
    assert_eq!(server.next_response()["id"], json!(3));

    let text = snapshot_over_mcp(&mut server, 6, &slow);
    let wait = json!({
        "element_id": printed_id(&text, "button", "Slow"),
        "wait_for": "pressed",
        "wait_timeout": 0.5,
    });
    let press = json!({"element_id": printed_id(&text, "button", "Press")});
    server.start_tool(7, "InvokeElement", wait);
    slow.wait("slow done");
    server.start_tool(8, "InvokeElement", press);
    let first = server.next_response();
    assert_eq!(first["id"], json!(7), "{first}");
    assert_eq!(first["result"]["isError"], json!(true), "{first}");
    let second = server.next_response();
    assert!(result_text(&second).contains("pressed 1"), "{second}");
    slow.assert_stayed_behind(Duration::ZERO);
    other.assert_stayed_behind(Duration::ZERO);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn element_wait_matches_partial_names_in_a_background_window() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Element Wait");
    let mut server = McpServer::spawn("");
    server.initialize();

    for (id, condition) in [(2, "element_exists"), (3, "element_enabled")] {
        let reply = server.call_tool(
            id,
            "WaitFor",
            json!({"condition": condition, "window_name": app.title, "text": "uIlT"}),
        );
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        assert!(
            result_text(&reply).contains("element \"Rebuilt\" found"),
            "{reply}"
        );
    }
    let reply = server.call_tool(
        4,
        "WaitFor",
        json!({"condition": "element_exists", "window_name": app.title, "text": "ready", "timeout": 0.4}),
    );
    assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
    assert!(result_text(&reply).contains("Timed out"), "{reply}");
    app.assert_stayed_behind(Duration::ZERO);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn element_wait_observes_a_button_enabled_after_it_starts() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Delayed Enable");
    let mut server = McpServer::spawn("");
    server.initialize();
    let snapshot = snapshot_over_mcp(&mut server, 2, &app);
    let enable = printed_id(&snapshot, "button", "Enable late");
    let arguments = json!({
        "condition": "element_enabled", "window_name": app.title, "text": "Late target",
        "timeout": 0.5,
    });
    let disabled = server.call_tool(3, "WaitFor", arguments.clone());
    assert_eq!(disabled["result"]["isError"], json!(true), "{disabled}");

    let invoked = server.call_tool(
        4,
        "InvokeElement",
        json!({"element_id": enable, "report_text": false}),
    );
    assert_eq!(invoked["result"]["isError"], json!(false), "{invoked}");
    let mut arguments = arguments;
    arguments["timeout"] = json!(4);
    let enabled = server.call_tool(5, "WaitFor", arguments);
    assert_eq!(enabled["result"]["isError"], json!(false), "{enabled}");
    assert!(result_text(&enabled).contains("enabled element \"Late target\" found"));
    app.assert_stayed_behind(Duration::ZERO);
}

/// A Snapshot of one window leaves the ids of another window's Snapshot
/// usable, so that two callers sharing the server can work side by side. A
/// newer Snapshot of the same window takes over its ids.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn snapshots_of_two_windows_keep_both_sets_of_ids() {
    let _desktop = desktop_lock();
    let first = App::launch("Focus Free First");
    let second = App::launch("Focus Free Second");
    let mut server = McpServer::spawn("");
    server.initialize();
    let text = snapshot_over_mcp(&mut server, 2, &first);
    let first_press = printed_id(&text, "button", "Press");
    let text = snapshot_over_mcp(&mut server, 3, &second);
    let second_press = printed_id(&text, "button", "Press");

    let pressed = server.call_tool(4, "InvokeElement", json!({"element_id": first_press}));
    assert_eq!(pressed["result"]["isError"], json!(false), "{pressed}");
    first.wait("pressed 1");
    let pressed = server.call_tool(5, "InvokeElement", json!({"element_id": second_press}));
    assert_eq!(pressed["result"]["isError"], json!(false), "{pressed}");
    second.wait("pressed 1");

    snapshot_over_mcp(&mut server, 6, &first);
    let again = server.call_tool(7, "InvokeElement", json!({"element_id": first_press}));
    assert_eq!(again["result"]["isError"], json!(false), "{again}");
    first.wait("pressed 2");
    let pressed = server.call_tool(8, "InvokeElement", json!({"element_id": second_press}));
    assert_eq!(pressed["result"]["isError"], json!(false), "{pressed}");
    second.wait("pressed 2");
    first.assert_stayed_behind(Duration::ZERO);
    second.assert_stayed_behind(Duration::ZERO);
}

/// Prints what the usual round costs a client: look, press, see the result.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn timings_over_mcp() {
    const ROUNDS: u64 = 40;
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Rounds");
    let mut server = McpServer::spawn("");
    server.initialize();
    let mut pressed = 0;
    for waits in [false, true] {
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..ROUNDS {
            let started = Instant::now();
            let text = snapshot_over_mcp(&mut server, 10 + round * 2, &app);
            times[0].push(started.elapsed());
            pressed += 1;
            let shown = format!("pressed {pressed}");
            let mut arguments = json!({"element_id": printed_id(&text, "button", "Press")});
            if waits {
                arguments["wait_for"] = json!(shown);
            }
            let started = Instant::now();
            let answer = server.call_tool(11 + round * 2, "InvokeElement", arguments);
            times[1].push(started.elapsed());
            // Every press arrives exactly once.
            assert!(result_text(&answer).contains(&shown), "{answer}");
        }
        for (what, times) in ["snapshot", "press"].iter().zip(&mut times) {
            times.sort();
            let at = |percent: usize| times[(times.len() - 1) * percent / 100].as_millis();
            println!("wait_for={waits} {what}: p50 {}ms p95 {}ms", at(50), at(95));
        }
    }
    app.assert_stayed_behind(Duration::ZERO);
}

/// Prints what each step costs; run with `--nocapture`.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn timings() {
    let _desktop = desktop_lock();
    let app = App::launch("Focus Free Timings");
    app.snapshot();
    let press_button = app.id("button", "Press");
    let one = app.id("edit", "One");
    let median = |mut run: Box<dyn FnMut()>| {
        let mut times: Vec<f64> = (0..15)
            .map(|_| {
                let started = Instant::now();
                run();
                started.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        times[times.len() / 2]
    };
    let quiet = move || {
        invoke_element::invoke_element(InvokeElementParams {
            element_id: Some(press_button),
            report_text: Some(BoolOrString::Bool(false)),
            ..Default::default()
        })
        .unwrap();
    };
    println!("invoke: {:.1}ms", median(Box::new(quiet)));
    println!(
        "type: {:.1}ms",
        median(Box::new(move || {
            type_text(one, "text", true).unwrap();
        }))
    );
    let window = app.window();
    println!(
        "snapshot: {:.1}ms",
        median(Box::new(move || {
            snapshot::capture(&SnapshotParams {
                window: window.clone(),
                ..Default::default()
            })
            .unwrap();
        }))
    );
}
