//! Finds the window a caller names, for every tool that takes a name.
//!
//! A name is compared with the titles first. Titles are in the language of
//! the desktop and change with the document shown, so a name no title carries
//! is then taken for the program's: its executable's, or its package's.

use std::cell::RefCell;

use crate::tools::opened;
use crate::window::{self, SnapshotWindow};

/// Most window titles a failed lookup suggests.
const MAX_SUGGESTED_TITLES: usize = 5;
/// Most other windows a lookup says would have fitted as well.
const MAX_NOTED: usize = 3;
/// How every "no such window" error begins.
pub(crate) const NOT_FOUND: &str = "Window not found";

/// Whether two windows are parts of one application as it is shown.
///
/// A packaged (UWP) app is shown through a pair: `ApplicationFrameHost.exe`
/// owns the `ApplicationFrameWindow` that carries the title, and the app's own
/// process owns the `CoreWindow` inside it. They share a title and have
/// *different* pids.
pub(crate) fn same_application(a: &SnapshotWindow, b: &SnapshotWindow) -> bool {
    if a.pid == b.pid {
        // ApplicationFrameHost frames every packaged app in one process.
        if a.class_name == "ApplicationFrameWindow" && b.class_name == "ApplicationFrameWindow" {
            return a.title == b.title;
        }
        let separate_documents = a.class_name == b.class_name
            && !a.title.is_empty()
            && !b.title.is_empty()
            && a.title != b.title;
        return !separate_documents;
    }
    let frame_and_core = |x: &SnapshotWindow, y: &SnapshotWindow| {
        x.class_name == "ApplicationFrameWindow" && y.class_name.starts_with("Windows.UI.Core")
    };
    !a.title.is_empty() && a.title == b.title && (frame_and_core(a, b) || frame_and_core(b, a))
}

thread_local! {
    /// What the lookups of the running call chose among several windows.
    static NOTES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Runs a tool, and adds to its text which window a name was taken for when
/// others carry the name as well.
pub(crate) fn with_notes<R>(tool: impl FnOnce() -> R, add: impl FnOnce(&mut R, &str)) -> R {
    NOTES.with(|notes| notes.borrow_mut().clear());
    let mut result = tool();
    let notes = NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()));
    if !notes.is_empty() {
        add(&mut result, &notes.join("\n"));
    }
    result
}

/// [`with_notes`] for a tool that answers with a text, or an error. A text
/// that is a JSON object is left as it is.
pub(crate) fn noting(tool: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    with_notes(tool, |result, notes| {
        if let Ok(text) = result
            && !text.trim_start().starts_with('{')
        {
            text.push('\n');
            text.push_str(notes);
        }
    })
}

/// Finds the one window `query` names: by the best matching title, else the
/// menu popup Snapshot showed under that name, else by the program's name.
/// Within a Sequence, `@opened` is the window an earlier step opened.
pub(crate) fn find<'a>(
    query: &str,
    windows: &'a [SnapshotWindow],
) -> Result<&'a SnapshotWindow, String> {
    if opened::is_reference(Some(query)) {
        let handle = opened::resolve()?;
        let found = windows
            .iter()
            .find(|candidate| candidate.handle == handle)
            .ok_or_else(|| format!("The window that {} names is not listed", opened::REFERENCE))?;
        crate::deadline::involve(found.pid);
        return Ok(found);
    }
    if let Some((pid, title)) = window::pid_query(query)? {
        let target = window::pid_target(
            pid,
            title,
            windows.iter().map(|w| (w, w.pid, w.title.as_str())),
        )?
        .ok_or_else(|| format!("{NOT_FOUND}: {query}{}", why_unlisted(title, Some(pid))))?;
        crate::deadline::involve(pid);
        return Ok(target);
    }
    let found = match by_title(query, windows) {
        Err(error) if error.starts_with(NOT_FOUND) => {
            let popup = by_popup_name(query, windows, |handle| {
                if !window::is_captionless_popup(handle) {
                    return Vec::new();
                }
                // What an action that opened it calls it, then what UI
                // Automation does.
                window::popup_name(handle)
                    .into_iter()
                    .chain(crate::uia::window_root_name(handle))
                    .filter(|name| !name.trim().is_empty())
                    .collect()
            });
            match popup {
                Some(popup) => popup,
                None => by_program(query, windows, program_names)?
                    .ok_or_else(|| format!("{error}{}", why_unlisted(query, None)))?,
            }
        }
        other => other?,
    };
    // Known from here on, so that a dialog of the application ends a wait
    // that stops anywhere in reading it.
    crate::deadline::involve(found.pid);
    Ok(found)
}

/// A menu's popup has no title; Snapshot names it by what UI Automation calls
/// it, the name of its menu ("File"), so a caller passes that name back.
/// `names_of` gives what a popup is called, nothing for any other window.
fn by_popup_name<'a>(
    query: &str,
    windows: &'a [SnapshotWindow],
    names_of: impl Fn(isize) -> Vec<String>,
) -> Option<&'a SnapshotWindow> {
    let query = query.to_lowercase();
    windows
        .iter()
        .filter(|candidate| candidate.title.is_empty())
        .find(|candidate| {
            names_of(candidate.handle).iter().any(|name| {
                let name = name.to_lowercase();
                name == query || crate::fuzzy::ratio(&query, &name) >= 90.0
            })
        })
}

fn by_title<'a>(query: &str, windows: &'a [SnapshotWindow]) -> Result<&'a SnapshotWindow, String> {
    let asked = query;
    let query = query.to_lowercase();
    // Window titles carry document names, counts, and the application
    // name ("repo and 6 more pages - Personal - Microsoft Edge"), so a
    // caller names the part they know. Whole-string `ratio` scores such a
    // query by how much of the title it fails to cover, which put even a
    // verbatim prefix of a long title under the cutoff. Score by the best
    // matching window of the title instead, keeping `ratio` so a query
    // that does span the whole title still wins over a partial hit.
    let mut scored: Vec<_> = windows
        .iter()
        .map(|candidate| {
            let title = candidate.title.to_lowercase();
            let mut score = crate::fuzzy::ratio(&query, &title);
            // `partial_ratio` slides the shorter string across the longer
            // one, so a title shorter than the query scores 100 whenever
            // the title appears anywhere in it — "Claude" would beat
            // "Claude Settings" for the query "Claude Settings". Trust it
            // only when the query is the shorter side, which is the case
            // it exists for: naming part of a long title.
            if query.chars().count() <= title.chars().count() {
                score = score.max(crate::fuzzy::partial_ratio(&query, &title));
            }
            (candidate, score)
        })
        .collect();
    let (mut scored, mut misses): (Vec<_>, Vec<_>) =
        scored.drain(..).partition(|(_, score)| *score >= 70.0);
    // Partial matching scores every title containing the query at 100, so
    // ties are now common ("GitHub" against two open tabs). Prefer the
    // shortest title among equals: it is the one the query covers most of,
    // and therefore the closest thing to what was asked for. Only a tie on
    // both score and length is genuinely ambiguous.
    scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.title.chars().count().cmp(&b.0.title.chars().count()))
    });
    let Some((best, best_score)) = scored.first() else {
        // A title changes with what the window shows ("*draft - Notepad"
        // once edited), so name the windows that are there.
        misses.retain(|(candidate, _)| !candidate.title.trim().is_empty());
        misses.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut titles: Vec<String> = Vec::new();
        for (candidate, _) in misses {
            let title = format!("{:?}", candidate.title);
            if !titles.contains(&title) {
                titles.push(title);
            }
        }
        if titles.is_empty() {
            return Err(format!("{NOT_FOUND}: {asked}"));
        }
        titles.truncate(MAX_SUGGESTED_TITLES);
        return Err(format!(
            "{NOT_FOUND}: {asked}. Closest open windows: {}",
            titles.join(", ")
        ));
    };
    let best_len = best.title.chars().count();
    let tied: Vec<&SnapshotWindow> = scored
        .iter()
        .skip(1)
        .filter(|(candidate, score)| {
            (*score - *best_score).abs() < f64::EPSILON
                && candidate.title.chars().count() == best_len
                && !same_application(best, candidate)
        })
        .map(|(candidate, _)| *candidate)
        .collect();
    if !tied.is_empty() {
        return Err(ambiguous(asked, std::iter::once(*best).chain(tied)));
    }
    note_others(
        asked,
        best,
        &scored.iter().map(|(w, _)| *w).collect::<Vec<_>>(),
    );
    Ok(best)
}

fn selector(window: &SnapshotWindow) -> String {
    format!("\"pid:{} {}\"", window.pid, window.title)
}

fn ambiguous<'a>(query: &str, fitting: impl Iterator<Item = &'a SnapshotWindow>) -> String {
    let listed: Vec<String> = fitting.take(MAX_SUGGESTED_TITLES).map(selector).collect();
    format!(
        "Window query is ambiguous: {query}. It fits {} equally; pass one of these, or a longer \
         part of its title",
        listed.join(", ")
    )
}

/// Notes that others than `chosen` carry `query` in their title too: a dialog
/// is often titled with the beginning of its main window's title.
fn note_others(query: &str, chosen: &SnapshotWindow, fitting: &[&SnapshotWindow]) {
    let needle = query.trim().to_lowercase();
    let others: Vec<String> = fitting
        .iter()
        .filter(|other| {
            other.handle != chosen.handle
                && other.title.to_lowercase().contains(&needle)
                && !(other.title == chosen.title && same_application(chosen, other))
        })
        .take(MAX_NOTED)
        .map(|other| selector(other))
        .collect();
    if others.is_empty() {
        return;
    }
    let note = format!(
        "Window {query:?} was taken to mean {}. Also open with that name: {}.",
        selector(chosen),
        others.join(", ")
    );
    NOTES.with(|notes| {
        let mut notes = notes.borrow_mut();
        // A wait looks the window up again and again.
        if !notes.contains(&note) && notes.len() < MAX_NOTED {
            notes.push(note);
        }
    });
}

/// The window of the program `query` names, when no title carries the name:
/// the closest executable or package name, and among its windows the one that
/// no other owns.
fn by_program<'a>(
    query: &str,
    windows: &'a [SnapshotWindow],
    names_of: impl Fn(&SnapshotWindow) -> Vec<String>,
) -> Result<Option<&'a SnapshotWindow>, String> {
    let plain = |name: &str| -> String {
        name.to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    };
    let wanted = query.trim();
    let wanted = wanted
        .get(wanted.len().saturating_sub(4)..)
        .filter(|end| end.eq_ignore_ascii_case(".exe"))
        .map_or(wanted, |_| &wanted[..wanted.len() - 4]);
    let wanted = plain(wanted);
    if wanted.chars().count() < 3 {
        return Ok(None);
    }
    let rank = |window: &SnapshotWindow| {
        names_of(window)
            .iter()
            .filter_map(|name| {
                let name = plain(name);
                if name == wanted {
                    Some(0)
                } else if name.ends_with(&wanted) || name.starts_with(&wanted) {
                    Some(1)
                } else {
                    None
                }
            })
            .min()
    };
    let ranked: Vec<(u8, &SnapshotWindow)> = windows
        .iter()
        .filter(|window| !window.title.trim().is_empty() && !window::is_shell(&window.class_name))
        .filter_map(|window| rank(window).map(|rank| (rank, window)))
        .collect();
    let Some(best) = ranked.iter().map(|(rank, _)| *rank).min() else {
        return Ok(None);
    };
    let mut fitting: Vec<&SnapshotWindow> = ranked
        .into_iter()
        .filter(|(rank, _)| *rank == best)
        .map(|(_, window)| window)
        .collect();
    if fitting
        .iter()
        .any(|window| !window::is_owned(window.handle))
    {
        fitting.retain(|window| !window::is_owned(window.handle));
    }
    let first = fitting[0];
    if fitting
        .iter()
        .skip(1)
        .any(|other| !same_application(first, other) || other.title == first.title)
    {
        return Err(ambiguous(query, fitting.into_iter()));
    }
    Ok(Some(first))
}

/// What the program behind `window` is called: its executable's name, and its
/// package's when it is a packaged app.
fn program_names(window: &SnapshotWindow) -> Vec<String> {
    let pid = if window.class_name == "ApplicationFrameWindow" {
        match window::framed_process(window.handle) {
            Some(pid) => pid,
            None => return Vec::new(),
        }
    } else {
        window.pid
    };
    window::process_path(pid).map_or_else(Vec::new, |path| names_in_path(&path))
}

fn names_in_path(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split(['\\', '/']).collect();
    let mut names = Vec::new();
    if let Some(file) = parts.last() {
        names.push(
            file.rsplit_once('.')
                .map_or(*file, |(stem, _)| stem)
                .to_string(),
        );
    }
    // ...\WindowsApps\Publisher.Product_1.2.3_x64__hash\App.exe
    if let Some(index) = parts.iter().position(|part| {
        part.eq_ignore_ascii_case("WindowsApps") || part.eq_ignore_ascii_case("SystemApps")
    }) && let Some((package, _)) = parts
        .get(index + 1)
        .and_then(|folder| folder.split_once('_'))
    {
        names.push(package.rsplit('.').next().unwrap_or(package).to_string());
    }
    names
}

/// Why a window that is there cannot be named, when one carries the title:
/// the list a name is looked up in holds only windows that are shown.
fn why_unlisted(title: &str, pid: Option<u32>) -> String {
    let needle = title.trim().to_lowercase();
    // A letter or two is in the title of some hidden window or other.
    if needle.chars().count() < 3 {
        return String::new();
    }
    let reason = window::all_top_level().into_iter().find_map(|handle| {
        let hwnd = windows::Win32::Foundation::HWND(handle as *mut _);
        if pid.is_some_and(|pid| window::process_id(handle) != pid) {
            return None;
        }
        let title = window::window_title(hwnd);
        if !title.to_lowercase().contains(&needle) {
            return None;
        }
        let reason = if !window::is_shown(handle) {
            "is hidden now, so there is nothing of it to read or act on"
        } else if !crate::vdm::is_window_on_current_desktop(handle) {
            "is on another virtual desktop"
        } else {
            return None;
        };
        Some(format!(". A window {title:?} exists, but it {reason}"))
    });
    reason.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(handle: isize, title: &str, class: &str, pid: u32) -> SnapshotWindow {
        SnapshotWindow::new(handle, title.to_string(), class.to_string(), pid)
    }

    #[test]
    fn a_menu_popup_is_found_by_the_name_snapshot_shows() {
        let windows = [window(1, "Editor", "Main", 7), window(2, "", "#32768", 7)];
        let names_of = |handle| match handle {
            2 => vec!["popup over \"Editor\"".to_string(), "Tools(T)".to_string()],
            _ => Vec::new(),
        };
        let found = |query: &str| by_popup_name(query, &windows, names_of).map(|w| w.handle);
        assert_eq!(found("tools(t)"), Some(2));
        assert_eq!(found("popup over \"Editor\""), Some(2));
        assert_eq!(found("Editor"), None);
    }

    #[test]
    fn a_program_is_found_by_its_executable_or_package_when_no_title_names_it() {
        let windows = [
            window(1, "電卓", "ApplicationFrameWindow", 1),
            window(2, "無題 - メモ帳", "Notepad", 2),
            window(3, "main.rs", "Frame", 3),
        ];
        let names = |window: &SnapshotWindow| match window.handle {
            1 => vec!["CalculatorApp".to_string(), "WindowsCalculator".to_string()],
            2 => vec!["notepad".to_string()],
            _ => vec!["devenv".to_string()],
        };
        let found = |query: &str| by_program(query, &windows, names).map(|w| w.map(|w| w.handle));
        assert_eq!(found("Calculator"), Ok(Some(1)));
        assert_eq!(found("notepad.exe"), Ok(Some(2)));
        assert_eq!(found("Notepad"), Ok(Some(2)));
        assert_eq!(found("Excel"), Ok(None));
        assert_eq!(found("no"), Ok(None));
    }

    #[test]
    fn two_windows_of_the_named_program_are_listed_not_guessed() {
        let windows = [
            window(1, "a.txt", "Notepad", 2),
            window(2, "b.txt", "Notepad", 2),
        ];
        let error = by_program("notepad", &windows, |_| vec!["notepad".into()]).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("\"pid:2 a.txt\""), "{error}");
        assert!(error.contains("\"pid:2 b.txt\""), "{error}");
    }

    #[test]
    fn a_program_path_gives_its_file_and_package_names() {
        assert_eq!(
            names_in_path(r"C:\Windows\System32\notepad.exe"),
            ["notepad"]
        );
        assert_eq!(
            names_in_path(
                r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_11.2_x64__8wek\CalculatorApp.exe"
            ),
            ["CalculatorApp", "WindowsCalculator"]
        );
    }

    #[test]
    fn a_choice_among_several_titles_is_told() {
        let windows = [
            window(1, "Editor - [Main]", "Frame", 5),
            window(2, "Editor", "#32770", 5),
            window(3, "Other", "Frame", 6),
        ];
        let text = noting(|| Ok(format!("{}", find("Editor", &windows)?.handle))).unwrap();
        assert_eq!(
            text,
            "2\nWindow \"Editor\" was taken to mean \"pid:5 Editor\". Also open with that name: \
             \"pid:5 Editor - [Main]\"."
        );
        let text = noting(|| Ok(format!("{}", find("Other", &windows)?.handle))).unwrap();
        assert_eq!(text, "3");
    }

    #[test]
    fn equally_good_windows_are_ambiguous() {
        let windows = [
            window(1, "Gmail - Edge", "Tab", 1),
            window(2, "Gmail - Edge", "Tab", 2),
        ];
        let error = find("Gmail", &windows).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("\"pid:2 Gmail - Edge\""), "{error}");
    }

    #[test]
    fn an_exact_name_beats_a_longer_partial_match() {
        let windows = [
            window(1, "Untitled - Paint", "A", 1),
            window(2, "Paint", "B", 2),
        ];
        assert_eq!(find("Paint", &windows).unwrap().handle, 2);
    }

    #[test]
    fn a_shorter_title_does_not_steal_a_longer_query() {
        let windows = [
            window(1, "Claude", "A", 1),
            window(2, "Claude Settings", "B", 2),
        ];
        assert_eq!(find("Claude Settings", &windows).unwrap().handle, 2);
    }
}
