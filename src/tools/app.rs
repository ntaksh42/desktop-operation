//! `App` tool: launch/resize/switch applications and windows (docs/SPEC.md §1).

use std::path::Path;
use std::time::Duration;

use rmcp::schemars;
use serde::Deserialize;

use crate::apps::{self, title_case};
use crate::foreground::FrontGuard;
use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::tools::snapshot::SnapshotParams;
use crate::window;

/// `App` tool modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppMode {
    Launch,
    LaunchExecutable,
    Resize,
    Switch,
    /// Asks a window to close, as its close button does.
    Close,
    Minimize,
    Maximize,
    /// Brings a minimized or maximized window back to its normal size.
    Restore,
}

fn default_mode() -> AppMode {
    AppMode::Launch
}

/// Parameters for the `App` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AppParams {
    #[serde(default = "default_mode")]
    pub mode: AppMode,
    /// Application/window name to fuzzy-match against the Start Menu (launch)
    /// or currently open windows (the other modes).
    pub name: Option<String>,
    /// `[x, y]` target position, `resize` mode only.
    pub window_loc: Option<ListOrString<i32>>,
    /// `[width, height]` target size, `resize` mode only.
    pub window_size: Option<ListOrString<i32>>,
    /// Executable path, or a program name found on the PATH,
    /// `launch_executable` mode only (required).
    pub executable: Option<String>,
    /// Argv for the executable, `launch_executable` mode only.
    pub args: Option<ListOrString<String>>,
    /// Working directory, `launch_executable` mode only.
    pub cwd: Option<String>,
    /// Append a Snapshot of the foreground window (element ids included) to
    /// the response, so the caller can act without a separate Snapshot call.
    /// Defaults to false.
    pub snapshot: Option<BoolOrString>,
}

/// Dispatches to the mode-specific handler. `Err` means that the call did not do
/// what it was asked to, and surfaces as an MCP tool error (isError).
pub fn app(params: AppParams) -> Result<String, String> {
    let AppParams {
        mode,
        name,
        window_loc,
        window_size,
        executable,
        args,
        cwd,
        snapshot,
    } = params;
    let snapshot = opt_bool(&snapshot, false)?;

    let window_loc = to_pair(window_loc, "window_loc")?;
    let window_size = to_pair(window_size, "window_size")?;
    let args = args.map(ListOrString::into_list).transpose()?;

    let has_exact_launch_inputs = executable.is_some() || args.is_some() || cwd.is_some();
    if mode != AppMode::LaunchExecutable && has_exact_launch_inputs {
        return Err(r#"executable, args, and cwd require mode="launch_executable""#.to_string());
    }
    if mode != AppMode::Resize && (window_loc.is_some() || window_size.is_some()) {
        return Err(r#"window_loc and window_size require mode="resize""#.to_string());
    }

    if mode == AppMode::LaunchExecutable {
        let Some(executable) = executable else {
            return Err(r#"executable is required for mode="launch_executable""#.to_string());
        };
        if name.is_some() || window_loc.is_some() || window_size.is_some() {
            return Err(
                "name, window_loc, and window_size are not supported for mode=\"launch_executable\"".to_string(),
            );
        }
        return launch_executable(
            &executable,
            args.unwrap_or_default(),
            cwd.as_deref(),
            snapshot,
        );
    }

    if mode == AppMode::Switch {
        crate::background::ensure_input_allowed("App switch")?;
    }
    let (message, handle) = match mode {
        AppMode::Launch => launch(name.as_deref()),
        AppMode::Resize => resize(name.as_deref(), window_loc, window_size),
        AppMode::Switch => switch(name.as_deref()),
        AppMode::Close => close(name.as_deref()),
        AppMode::Minimize | AppMode::Maximize | AppMode::Restore => {
            change_state(name.as_deref(), mode)
        }
        AppMode::LaunchExecutable => unreachable!("handled above"),
    }?;
    // Without a window to capture, only a launch that was free to take the
    // foreground can expect its window there.
    let foreground_is_ours = mode == AppMode::Launch && crate::background::reason().is_none();
    if !snapshot || (handle.is_none() && !foreground_is_ours) {
        return Ok(message);
    }
    // Capture the window this call acted on, not whatever is in front: a
    // launcher, a toast or a focus-stealing popup can hold the foreground.
    let captured = match handle {
        Some(handle) if mode == AppMode::Launch => snapshot_when_populated(handle),
        Some(handle) => crate::tools::snapshot::snapshot_window(handle),
        None => crate::tools::snapshot::snapshot(&SnapshotParams::default()),
    };
    let captured = match captured {
        // The window this call acted on is named; the rest of the desktop is
        // not what the caller asked about.
        Ok(output) if handle.is_some() => {
            crate::tools::snapshot::tree_section(&output.text).to_string()
        }
        Ok(output) => output.text,
        Err(error) => error,
    };
    Ok(format!("{message}\n\n{captured}"))
}

/// How long a just-launched window gets to put up its controls. A packaged
/// app's frame appears well before its content does, and a Snapshot taken in
/// between reports no elements at all.
/// How long `launch` waits for the application's window. Large applications
/// take well over ten seconds to show one.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(30);
const CONTENT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTENT_INTERVAL: Duration = Duration::from_millis(100);

/// Snapshots `handle`'s application once its content has settled: it shows
/// a control, and two captures in a row found the same number of elements.
/// An app that restores a session fills in for a while after its first
/// control appears, and a capture taken partway through would leave the rest
/// to be reported as a change by the next action.
fn snapshot_when_populated(
    handle: isize,
) -> Result<crate::tools::snapshot::SnapshotOutput, String> {
    let deadline = std::time::Instant::now() + CONTENT_TIMEOUT;
    let mut previous_count = None;
    loop {
        let output = crate::tools::snapshot::snapshot_window(handle);
        let count = crate::state::current_state().map_or(0, |state| {
            state.interactive_nodes.len()
                + state.scrollable_nodes.len()
                + state.informative_nodes.len()
        });
        let settled = count > 0 && previous_count == Some(count);
        if settled || output.is_err() || std::time::Instant::now() >= deadline {
            return output;
        }
        previous_count = Some(count);
        std::thread::sleep(CONTENT_INTERVAL);
    }
}

fn to_pair(value: Option<ListOrString<i32>>, field: &str) -> Result<Option<(i32, i32)>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let list = value.into_list()?;
    match list.as_slice() {
        [x, y] => Ok(Some((*x, *y))),
        _ => Err(format!(
            "{field} must have exactly 2 elements [x, y], got {}",
            list.len()
        )),
    }
}

/// The response text and the window it concerns when there is one, or why
/// the call failed.
type Outcome = Result<(String, Option<isize>), String>;

fn launch(name: Option<&str>) -> Outcome {
    let Some(name) = name else {
        return Err(r#"name is required for mode="launch""#.to_string());
    };
    let path = name.trim().trim_matches('"');
    if std::path::Path::new(path).has_root() {
        return Err(r#"App launch expects a Start Menu name. Use mode="launch_executable" with executable set to the path. Nothing was sent."#.into());
    }
    let existing: Vec<isize> = window::list_windows().iter().map(|w| w.handle).collect();
    let guard = FrontGuard::for_launch();
    let (response, status, pid, matched_name) = apps::launch_app(name);
    if status != 0 {
        return Err(response);
    }
    if let (Some(guard), Some(pid)) = (&guard, pid) {
        guard.set_pid(pid);
    }
    let window = window::wait_for_window(pid, &matched_name, LAUNCH_WAIT, &existing);
    crate::delivery::observed(window.is_some());
    match window {
        Some(handle) => {
            let background = guard.map_or("", |guard| {
                guard.set_window(handle);
                " Its window is behind the user's, who keeps the focus; work in it with \
                 window=<title>, element ids and Screenshot window."
            });
            Ok((
                format!("{} launched.{background}", title_case(&matched_name)),
                Some(handle),
            ))
        }
        None => Ok((
            format!(
                "Launching {} sent, but window not detected yet.",
                title_case(&matched_name)
            ),
            None,
        )),
    }
}

fn resize(name: Option<&str>, loc: Option<(i32, i32)>, size: Option<(i32, i32)>) -> Outcome {
    let target = match name {
        Some(name) => window::require_by_name(name)?,
        None => match window::foreground_window() {
            Some(w) => w,
            None => return Err("No active window found".to_string()),
        },
    };

    // Restored first, behind the user's window, so that it can be read and
    // resized; nothing comes to the front.
    let restored = window::is_minimized(target.handle);
    if restored {
        crate::delivery::attempt();
        if !window::restore_without_activating(target.handle) {
            return Err(format!(
                "{} is minimized and did not restore, so it was not resized.",
                target.title
            ));
        }
        if loc.is_none() && size.is_none() {
            crate::delivery::observed(true);
            return Ok((
                format!(
                    "{} restored from minimized, without coming to the front.",
                    target.title
                ),
                Some(target.handle),
            ));
        }
    }
    if window::is_maximized(target.handle) {
        return Err(format!(
            "{} is maximized, so it was not resized. Use mode=\"restore\" first.",
            target.title
        ));
    }

    crate::delivery::attempt();
    let (x, y, w, h) = window::resize_window(target.handle, loc, size)
        .map_err(|error| format!("Failed to resize {}: {error}", target.title))?;
    crate::delivery::observed(
        loc.is_none_or(|loc| loc == (x, y)) && size.is_none_or(|size| size == (w, h)),
    );
    Ok((
        format!("{} resized to {w}x{h} at {x},{y}.", target.title),
        Some(target.handle),
    ))
}

/// How long a window that was asked to close gets to go or to ask something.
const CLOSE_WAIT: Duration = Duration::from_millis(1500);

/// Asks the named window to close the way its close button does, so that the
/// application can offer to save first.
fn close(name: Option<&str>) -> Outcome {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let Some(name) = name else {
        return Err(format!(
            r#"name is required for mode="close". {}"#,
            crate::semantic::NOT_SENT
        ));
    };
    let target = window::require_by_name(name)?;
    let title = target.title.clone();
    if !window::is_enabled(target.handle) {
        let dialog = window::owned_dialog_of(target.handle)
            .or_else(|| window::waiting_dialog_of(target.handle))
            .map_or_else(String::new, |dialog| format!(" {:?}", dialog.title));
        return Err(format!(
            "{title:?} waits on a dialog{dialog}; answer that first. {}",
            crate::semantic::NOT_SENT
        ));
    }
    let watch = crate::semantic::OpenedWindows::since_now(target.handle);
    crate::badge::set_target(target.handle);
    FrontGuard::watch_process(target.pid);
    crate::delivery::attempt();
    unsafe {
        PostMessageW(
            Some(HWND(target.handle as *mut _)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        )
    }
    .map_err(|error| format!("{title:?} could not be asked to close: {}", error.message()))?;
    let mut asking = Vec::new();
    crate::semantic::poll_until(CLOSE_WAIT, || {
        asking = watch.windows();
        !window::is_shown(target.handle)
            || (!asking.is_empty() && !window::is_enabled(target.handle))
    });
    if !window::is_shown(target.handle) {
        crate::delivery::observed(true);
        // An application can hide its window first and end a moment later.
        let closed = crate::semantic::poll_until(Duration::from_millis(500), || {
            !window::exists(target.handle)
        });
        return Ok((
            if !closed {
                format!("{title:?} is hidden now; its application keeps running.")
            } else {
                format!("{title:?} closed.")
            },
            None,
        ));
    }
    if let Some(dialog) = asking.first() {
        crate::delivery::observed(true);
        let said = crate::win32_tree::dialog_at(dialog.handle).map_or_else(
            || format!("Window {:?} opened.", dialog.title),
            |dialog| super::invoke_element::describe_dialog(&dialog),
        );
        return Ok((
            format!(
                "{title:?} has not closed: it asks something first. {said} Press the button the \
                 task calls for with InvokeElement (window=\"pid:{} {}\"), or ask the user.",
                dialog.pid, dialog.title
            ),
            Some(dialog.handle),
        ));
    }
    crate::delivery::observed(false);
    Ok((
        format!(
            "{title:?} was asked to close and is still open after {} s, without a window of its \
             own that asks anything. It may be asking inside the window, or still be closing: \
             look with Snapshot, or wait with WaitFor window_closed. Do not repeat it.",
            CLOSE_WAIT.as_secs_f64()
        ),
        Some(target.handle),
    ))
}

/// Minimizes, maximizes or restores the named or the active window. Unless the
/// call is headed, the user's window stays in front.
fn change_state(name: Option<&str>, mode: AppMode) -> Outcome {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
        ShowWindowAsync,
    };
    let target = match name {
        Some(name) => window::require_by_name(name)?,
        None => window::foreground_window().ok_or("No active window found")?,
    };
    let handle = target.handle;
    let reached = || match mode {
        AppMode::Minimize => window::is_minimized(handle),
        AppMode::Maximize => window::is_maximized(handle) && !window::is_minimized(handle),
        _ => !window::is_minimized(handle) && !window::is_maximized(handle),
    };
    let state = match mode {
        AppMode::Minimize => "minimized",
        AppMode::Maximize => "maximized",
        _ => "at its normal size",
    };
    if reached() {
        crate::delivery::observed(true);
        return Ok((
            format!("{:?} is already {state}.", target.title),
            Some(handle),
        ));
    }
    let in_front = window::root_window(window::foreground_handle()) == handle;
    let command = match mode {
        AppMode::Minimize if in_front => SW_MINIMIZE,
        AppMode::Minimize => SW_SHOWMINNOACTIVE,
        AppMode::Maximize => SW_MAXIMIZE,
        // This one leaves a maximized window as it is.
        _ if window::is_minimized(handle) && !in_front => SW_SHOWNOACTIVATE,
        _ => SW_RESTORE,
    };
    let guard = (!in_front).then(FrontGuard::for_launch).flatten();
    if let Some(guard) = &guard {
        guard.set_pid(target.pid);
    }
    crate::delivery::attempt();
    let show = |command| {
        let _ = unsafe { ShowWindowAsync(HWND(handle as *mut _), command) };
    };
    show(command);
    // A window minimized while maximized comes back maximized first.
    let mut halfway = false;
    let mut done = crate::semantic::poll_until(Duration::from_millis(500), || {
        halfway = mode == AppMode::Restore
            && !window::is_minimized(handle)
            && window::is_maximized(handle);
        halfway || reached()
    });
    if halfway {
        show(SW_RESTORE);
        done = crate::semantic::poll_until(Duration::from_millis(500), reached);
    }
    if let Some(guard) = guard {
        guard.set_window(handle);
    }
    crate::delivery::observed(done);
    if !done {
        return Err(format!(
            "{:?} did not become {state}: it may not allow that, or not be answering.",
            target.title
        ));
    }
    Ok((format!("{:?} is now {state}.", target.title), Some(handle)))
}

fn switch(name: Option<&str>) -> Outcome {
    let Some(name) = name else {
        return Err(r#"name is required for mode="switch""#.to_string());
    };
    let target = window::require_by_name(name)?;

    let was_minimized = window::is_minimized(target.handle);
    crate::delivery::attempt();
    window::switch_to(target.handle);
    let deadline = std::time::Instant::now() + Duration::from_millis(300);
    while window::foreground_window().is_none_or(|window| {
        crate::window::root_window(window.handle) != crate::window::root_window(target.handle)
    }) {
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "Could not bring {} to the foreground.",
                target.title
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    crate::delivery::observed(true);
    let message = if was_minimized {
        format!(
            "Restored {} from minimized and switched to it.",
            title_case(&target.title)
        )
    } else {
        format!("Switched to {} window.", title_case(&target.title))
    };
    Ok((message, Some(target.handle)))
}

fn launch_executable(
    executable: &str,
    args: Vec<String>,
    cwd: Option<&str>,
    snapshot: bool,
) -> Result<String, String> {
    let resolved_executable = resolve_executable(executable)?;
    let resolved_cwd = cwd.map(resolve_cwd).transpose()?;

    let existing = window::all_top_level();
    let guard = FrontGuard::for_launch();
    // Batch files go through cmd.exe, whose quoting the standard library knows,
    // and have no window of their own to keep back.
    let is_program = Path::new(&resolved_executable)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    let pid = if guard.is_some() && is_program {
        apps::spawn_unactivated(&resolved_executable, &args, resolved_cwd.as_deref())
    } else {
        let mut command = std::process::Command::new(&resolved_executable);
        command
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(dir) = &resolved_cwd {
            command.current_dir(dir);
        }
        command
            .spawn()
            .map(|child| child.id())
            .map_err(|error| error.to_string())
    }
    .map_err(|error| format!("Failed to launch executable: {error}"))?;
    // A process that failed to start was never there to receive anything.
    crate::delivery::attempt();
    if let Some(guard) = &guard {
        guard.set_pid(pid);
    }
    // A command-line program or a script shows no window to wait for.
    let shown = (is_program && has_windows(&resolved_executable))
        .then(|| window_of_launched(pid, &resolved_executable, &existing))
        .flatten();
    if let (Some(guard), Some(shown)) = (&guard, &shown) {
        guard.set_window(shown.handle);
    }
    crate::delivery::observed(shown.is_some());

    let payload = |window: Option<String>| {
        let payload = serde_json::json!({
            "pid": pid,
            "executable": resolved_executable,
            "args": args,
            "cwd": resolved_cwd,
            "window": window,
        });
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    };
    // A window can take its final title only once its content is there.
    let describe = |shown: &window::WindowInfo| {
        let title = window::window_title(windows::Win32::Foundation::HWND(shown.handle as *mut _));
        payload(Some(format!("pid:{} {title}", shown.pid)))
    };
    if !snapshot {
        return Ok(shown.as_ref().map_or_else(|| payload(None), describe));
    }
    let Some(shown) = shown else {
        return Ok(format!(
            "Launched {}\n\nNo window to take a Snapshot of.",
            payload(None)
        ));
    };
    let captured = match snapshot_when_populated(shown.handle) {
        Ok(output) => crate::tools::snapshot::tree_section(&output.text).to_string(),
        Err(error) => error,
    };
    let payload = describe(&shown);
    Ok(format!("Launched {payload}\n\n{captured}"))
}

/// Whether the program at `path` is one with windows rather than a
/// command-line one, as its header says. Taken to have them when unreadable.
fn has_windows(path: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const CONSOLE: u16 = 3;
    let subsystem = || -> Option<u16> {
        let mut file = std::fs::File::open(path).ok()?;
        let mut offset = [0u8; 4];
        file.seek(SeekFrom::Start(0x3C)).ok()?;
        file.read_exact(&mut offset).ok()?;
        // Past the signature, the file header and the fields before it, in
        // both the 32-bit and the 64-bit layout.
        let at = u64::from(u32::from_le_bytes(offset)) + 4 + 20 + 68;
        let mut value = [0u8; 2];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut value).ok()?;
        Some(u16::from_le_bytes(value))
    };
    subsystem() != Some(CONSOLE)
}

/// How long after a launched process ended its window is still looked for: a
/// program that runs already hands the request to the first one and ends.
const HANDED_OVER_WAIT: Duration = Duration::from_secs(2);

/// The window the launched process `pid` shows, or one named like the program
/// that came up since when the process handed over to another.
fn window_of_launched(pid: u32, path: &str, existing: &[isize]) -> Option<window::WindowInfo> {
    let started = std::time::Instant::now();
    let stem = Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut ended = None;
    loop {
        let new: Vec<window::WindowInfo> = window::list_windows()
            .into_iter()
            .filter(|shown| !existing.contains(&shown.handle))
            .collect();
        let named = |shown: &window::WindowInfo| {
            stem.chars().count() >= 3
                && window::process_path(shown.pid).is_some_and(|path| {
                    Path::new(&path)
                        .file_stem()
                        .is_some_and(|other| other.to_string_lossy().to_lowercase() == stem)
                })
        };
        if let Some(index) = new
            .iter()
            .position(|shown| shown.pid == pid)
            .or_else(|| new.iter().position(named))
        {
            return new.into_iter().nth(index);
        }
        if ended.is_none() && window::process_path(pid).is_none() {
            ended = Some(std::time::Instant::now());
        }
        if started.elapsed() >= LAUNCH_WAIT
            || ended.is_some_and(|at| at.elapsed() >= HANDED_OVER_WAIT)
            || crate::deadline::current().is_some_and(|call| call.is_abandoned())
        {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn expand_user(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => crate::win::home_dir(),
        Some(rest) => match rest.strip_prefix(['/', '\\']) {
            Some(tail) => format!("{}\\{tail}", crate::win::home_dir()),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}

fn resolve_executable(executable: &str) -> Result<String, String> {
    let expanded = expand_user(executable);
    // A bare name is a command's, as at a prompt.
    let on_path = (!expanded.contains(['/', '\\', ':']))
        .then(|| crate::powershell::which(&expanded))
        .flatten();
    let absolute = on_path.unwrap_or_else(|| {
        std::path::absolute(&expanded).unwrap_or_else(|_| Path::new(&expanded).to_path_buf())
    });
    if !absolute.is_file() {
        return Err(format!("Executable does not exist: {}", absolute.display()));
    }
    Ok(canonical(absolute))
}

/// `path` with links resolved, the way a person writes it: without the prefix
/// Windows puts before a resolved one, which many programs do not take.
fn canonical(path: std::path::PathBuf) -> String {
    let shown = std::fs::canonicalize(&path)
        .unwrap_or(path)
        .display()
        .to_string();
    match shown.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => shown.strip_prefix(r"\\?\").unwrap_or(&shown).to_string(),
    }
}

fn resolve_cwd(cwd: &str) -> Result<String, String> {
    let expanded = expand_user(cwd);
    let absolute =
        std::path::absolute(&expanded).unwrap_or_else(|_| Path::new(&expanded).to_path_buf());
    if !absolute.is_dir() {
        return Err(format!(
            "Working directory does not exist: {}",
            absolute.display()
        ));
    }
    Ok(canonical(absolute))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_never_reach_fuzzy_launch() {
        for path in [
            r"C:\Program Files\Example\Files.exe",
            r"\\host\dir\tool.exe",
            r#""C:\bin\a.exe""#,
        ] {
            assert!(
                launch(Some(path))
                    .unwrap_err()
                    .contains("launch_executable")
            );
        }
    }

    #[test]
    fn a_bare_program_name_is_found_on_the_path() {
        let found = resolve_executable("cmd.exe").unwrap().to_lowercase();
        assert!(found.ends_with(r"\cmd.exe"), "{found}");
        assert_eq!(resolve_executable("cmd").unwrap().to_lowercase(), found);
        assert!(resolve_executable("no-such-program-here").is_err());
        assert!(!has_windows(&found));
        let notepad = resolve_executable(r"C:\Windows\explorer.exe").unwrap();
        assert!(has_windows(&notepad));
    }

    #[test]
    fn rejects_resize_parameters_in_launch_mode() {
        let result = app(AppParams {
            mode: AppMode::Launch,
            name: Some("anything".to_string()),
            window_loc: Some(ListOrString::List(vec![0, 0])),
            window_size: None,
            executable: None,
            args: None,
            cwd: None,
            snapshot: None,
        });
        assert!(result.unwrap_err().contains("require mode=\"resize\""));
    }
}
