//! Background typing into grids that draw their cells, which neither UI
//! Automation nor window messages can read.
//!
//! Sends no mouse or keyboard input: the window stays behind the others.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use desktop_operation::background;
use desktop_operation::params::{BoolOrString, ListOrString};
use desktop_operation::state;
use desktop_operation::tools::snapshot::{self, SnapshotParams};
use desktop_operation::tools::typing::{TypeParams, type_text};
use harness::desktop_lock;

const ROW_HEIGHT: i32 = 24;

struct Grids {
    child: Child,
    lines: Receiver<String>,
    title: String,
    origins: Vec<(i32, i32)>,
}

impl Grids {
    fn launch() -> Self {
        background::set_default(true);
        let title = format!("Drawn Grids {}", std::process::id());
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/drawn_grids.ps1"
            ))
            .args(["-Title", &title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to start the grids");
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
        let mut grids = Self {
            child,
            lines,
            title,
            origins: Vec::new(),
        };
        let shown = grids
            .lines
            .recv_timeout(Duration::from_secs(30))
            .expect("the grids did not come up");
        let numbers: Vec<i32> = shown
            .split(' ')
            .skip(1)
            .map(|number| number.parse().unwrap())
            .collect();
        grids.origins = numbers.chunks(2).map(|at| (at[0], at[1])).collect();
        grids
    }

    fn type_at(&self, grid: usize, row: i32, text: &str, enter: bool) -> Result<String, String> {
        let (x, y) = self.origins[grid];
        self.type_with(
            Some(vec![x + 60, y + row * ROW_HEIGHT + ROW_HEIGHT / 2]),
            None,
            text,
            enter,
        )
    }

    fn type_with(
        &self,
        loc: Option<Vec<i32>>,
        label: Option<i64>,
        text: &str,
        enter: bool,
    ) -> Result<String, String> {
        let mut named_target = desktop_operation::tools::invoke_element::NamedTarget::default();
        if loc.is_some() {
            named_target.window = Some(self.title.clone());
        }
        type_text(TypeParams {
            text: text.to_string(),
            loc: loc.map(ListOrString::List),
            label,
            named_target,
            clear: label.map(|_| BoolOrString::Bool(true)),
            caret_position: None,
            press_enter: Some(BoolOrString::Bool(enter)),
            report_text: None,
        })
    }

    /// The id of the edit holding `value`.
    fn editor(&self, value: &str) -> i64 {
        snapshot::snapshot(&SnapshotParams {
            window: Some(self.title.clone()),
            ..Default::default()
        })
        .expect("Snapshot failed");
        state::current_state()
            .expect("no Snapshot")
            .nodes()
            .find(|node| node.control_type == "edit" && node.value == value)
            .unwrap_or_else(|| panic!("no edit holds {value:?}"))
            .element_id as i64
    }

    fn taken(&self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(500)) {
            lines.push(line);
        }
        lines
    }
}

impl Drop for Grids {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const STUCK: usize = 0;
const DRAWN: usize = 1;
const PLAIN: usize = 2;

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_cell_other_than_the_one_pressed_is_not_written() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let error = grids.type_at(STUCK, 2, "wrong", true).unwrap_err();
    assert!(
        error.contains("opened its editor for the text at"),
        "{error}"
    );
    assert!(error.contains("Escape took back"), "{error}");
    assert_eq!(grids.taken(), Vec::<String>::new());
    // The cell that is current takes the entry, so the refusal left nothing
    // open over it.
    let message = grids.type_at(STUCK, 0, "right", true).unwrap();
    assert!(message.contains("opened its editor there"), "{message}");
    assert_eq!(grids.taken(), ["stuck,0=right"]);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_text_that_arrived_in_part_is_not_entered() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let error = grids.type_at(DRAWN, 2, "-123", true).unwrap_err();
    assert!(error.contains("Enter was not sent"), "{error}");
    assert_eq!(grids.taken(), Vec::<String>::new());
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_dialog_the_text_brings_up_gets_no_key() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let error = grids.type_at(DRAWN, 2, "?yn", true).unwrap_err();
    assert!(error.contains("Drawn Question"), "{error}");
    assert_eq!(grids.taken(), Vec::<String>::new());
}

/// The editor opens for the second character only.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_first_character_the_grid_passes_over_does_not_hide_the_wrong_cell() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let error = grids.type_at(STUCK, 2, " 1", true).unwrap_err();
    assert!(error.contains("Escape took back"), "{error}");
    assert_eq!(grids.taken(), Vec::<String>::new());
    grids.type_at(DRAWN, 2, " 123", true).unwrap();
    assert_eq!(grids.taken(), ["drawn,2=123"]);
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn nothing_more_is_sent_to_a_grid_that_stopped_answering() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let error = grids.type_at(STUCK, 2, "~wrong", true).unwrap_err();
    assert!(error.contains("stopped answering"), "{error}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(grids.taken(), Vec::<String>::new());
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn the_cell_pressed_takes_the_entry_and_enter() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    for (row, text) in [(2, "異常一括"), (0, "first"), (3, "x")] {
        let message = grids.type_at(DRAWN, row, text, true).unwrap();
        assert!(message.contains("opened its editor there"), "{message}");
        assert_eq!(grids.taken(), [format!("drawn,{row}={text}")]);
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_grid_without_an_editor_still_gets_every_character() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let message = grids.type_at(PLAIN, 1, "abc", false).unwrap();
    assert!(message.contains("could not be told"), "{message}");
    assert_eq!(
        grids.taken(),
        ["plain,1=twoa", "plain,1=twoab", "plain,1=twoabc"]
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn an_entry_that_cannot_be_read_is_not_reported_as_dropped() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    grids.type_at(DRAWN, 1, "t", false).unwrap();
    let editor = grids.editor("t");
    let message = grids
        .type_with(None, Some(editor), "entered", true)
        .unwrap();
    assert_eq!(grids.taken(), ["drawn,1=entered"]);
    assert!(!message.contains("dropped"), "{message}");
    assert!(!message.contains("headed"), "{message}");
    assert!(message.contains("cannot be read"), "{message}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn an_entry_a_readable_grid_threw_away_is_reported_as_dropped() {
    let _desktop = desktop_lock();
    let grids = Grids::launch();
    let editor = grids.editor("typed");
    let message = grids
        .type_with(None, Some(editor), "entered", true)
        .unwrap();
    assert!(message.contains("dropped the text"), "{message}");
    assert!(message.contains("headed=true"), "{message}");
}
