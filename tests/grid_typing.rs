//! Typing several cells of a grid in one go.
//!
//! The grid takes an entry some time after Enter. Keys sent at the pace of a
//! plain field end up in the wrong cell, or answer the dialog that rejected an
//! earlier one.

#![cfg(target_os = "windows")]

mod harness;

use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use desktop_operation::params::{BoolOrString, ListOrString};
use desktop_operation::tools::typing::{TypeParams, type_text};
use harness::desktop_lock;

struct SlowGrid {
    child: Child,
    lines: Receiver<String>,
    origin: (i32, i32),
}

impl SlowGrid {
    fn launch() -> Self {
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/slow_grid.ps1"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to start the grid");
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
        let mut grid = Self {
            child,
            lines,
            origin: (0, 0),
        };
        let shown = grid
            .lines
            .recv_timeout(Duration::from_secs(30))
            .expect("the grid did not come up");
        let mut numbers = shown.split(' ').skip(1).map(|n| n.parse().unwrap());
        grid.origin = (numbers.next().unwrap(), numbers.next().unwrap());
        grid
    }

    fn type_at_first_cell(&self, text: &str, enter: bool) -> Result<String, String> {
        type_text(TypeParams {
            text: text.to_string(),
            loc: Some(ListOrString::List(vec![
                self.origin.0 + 20,
                self.origin.1 + 10,
            ])),
            label: None,
            named_target: Default::default(),
            clear: None,
            caret_position: None,
            press_enter: Some(BoolOrString::Bool(enter)),
            report_text: None,
        })
    }

    fn taken(&self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(500)) {
            lines.push(line);
        }
        lines
    }
}

impl Drop for SlowGrid {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn every_entry_lands_in_its_own_cell() {
    let _desktop = desktop_lock();
    let grid = SlowGrid::launch();
    let started = std::time::Instant::now();
    let report = grid
        .type_at_first_cell("Start\nBOOL\nStop\nINT", true)
        .unwrap();
    println!("{:?} {report}", started.elapsed());
    assert_eq!(
        grid.taken(),
        ["0,0=Start", "0,1=BOOL", "1,0=Stop", "1,1=INT"]
    );
    assert!(report.contains("4 taken one by one"), "{report}");
}

#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_rejected_entry_stops_the_rest() {
    let _desktop = desktop_lock();
    let grid = SlowGrid::launch();
    let error = grid
        .type_at_first_cell("Start\nbad\nStop\nINT", true)
        .unwrap_err();
    assert!(error.contains("Stopped at entry"), "{error}");
    assert_eq!(grid.taken(), ["0,0=Start"]);
}
