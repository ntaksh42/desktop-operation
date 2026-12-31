//! Minimal top-level window enumeration and manipulation used by the App
//! tool's `resize`/`switch` modes (docs/SPEC.md §1).
//!
//! This works directly against Win32 top-level windows via `EnumWindows`
//! rather than the UIA-based Snapshot tree service.

use std::cell::OnceCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumWindows, FindWindowW, GA_ROOT,
    GA_ROOTOWNER, GUITHREADINFO, GW_OWNER, GWL_STYLE, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_TOP, IsHungAppWindow,
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, MoveWindow, SMTO_ABORTIFHUNG, SW_RESTORE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos,
    ShowWindow, WM_NULL, WS_CAPTION, WS_POPUP, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

/// A visible, titled top-level window.
#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub handle: isize,
    pub title: String,
    pub pid: u32,
}

/// Classes belonging to shell chrome (desktop, taskbar), excluded from enumeration.
const EXCLUDED_CLASSES: &[&str] = &[
    "Progman",
    "Shell_TrayWnd",
    crate::badge::CLASS_NAME,
    GHOST_CLASS,
];

/// The class of the stand-in Windows shows over a window that stopped
/// responding. It carries that window's title, and acts on nothing: the
/// window itself is still there to be named.
const GHOST_CLASS: &str = "Ghost";

/// Enumerates visible, titled top-level windows, skipping desktop/taskbar shell windows.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut windows: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut windows as *mut Vec<WindowInfo> as isize),
        );
    }
    windows
}

/// Visible titled windows belonging to the active virtual desktop.
pub fn list_current_windows() -> Vec<WindowInfo> {
    windows_for_table(&list_snapshot_windows())
}

/// Narrows a Snapshot walk list down to the windows the response table shows.
///
/// [`list_snapshot_windows`] is a superset of this: it additionally keeps
/// empty-titled windows and the shell's own taskbar/desktop windows, which
/// the UIA walk needs but the table does not. Snapshot used to build the two
/// lists with independent `EnumWindows` passes; deriving one from the other
/// halves the enumeration work per capture.
pub fn windows_for_table(scanned: &[SnapshotWindow]) -> Vec<WindowInfo> {
    scanned
        .iter()
        .filter(|window| !window.title.is_empty())
        .filter(|window| !EXCLUDED_CLASSES.contains(&window.class_name.as_str()))
        .filter(|window| !window.title.trim().contains("Overlay"))
        .map(|window| WindowInfo {
            handle: window.handle,
            title: window.title.clone(),
            pid: window.pid,
        })
        .collect()
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let windows = &mut *(lparam.0 as *mut Vec<WindowInfo>);
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        if EXCLUDED_CLASSES.contains(&window_class_name(hwnd).as_str()) {
            return true.into();
        }
        let title = window_title(hwnd);
        if title.is_empty() {
            return true.into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        windows.push(WindowInfo {
            handle: hwnd.0 as isize,
            title,
            pid,
        });
        true.into()
    }
}

pub(crate) fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..copied])
    }
}

fn window_class_name(hwnd: HWND) -> String {
    unsafe {
        let mut buf = vec![0u16; 256];
        let len = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..len])
    }
}

/// A window candidate for Snapshot's accessibility-tree walk. Broader than
/// [`list_windows`] (used by the App tool): includes empty-titled windows
/// plus the taskbar (`Shell_TrayWnd`) and desktop (`Progman`), since Snapshot
/// needs to walk their UI trees too (docs/SPEC.md §6 item 3).
#[derive(Debug, Clone)]
pub struct SnapshotWindow {
    pub handle: isize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    /// The owning executable's file name, resolved once on first use.
    ///
    /// `is_browser` is called several times per window inside Snapshot's
    /// scan; resolving the name on every call meant an `OpenProcess` and a
    /// 32KiB allocation each time. The inner `None` is a
    /// resolved "the process could not be queried", distinct from the outer
    /// "not looked up yet".
    executable: OnceCell<Option<String>>,
}

impl SnapshotWindow {
    pub fn new(handle: isize, title: String, class_name: String, pid: u32) -> Self {
        Self {
            handle,
            title,
            class_name,
            pid,
            executable: OnceCell::new(),
        }
    }

    fn executable_name(&self) -> Option<&str> {
        self.executable
            .get_or_init(|| process_executable_name(self.pid))
            .as_deref()
    }

    /// Whether this window hosts web content whose DOM can be walked.
    ///
    /// Chromium hands every renderer window the `Chrome_WidgetWin_1` class,
    /// so the class covers Chrome and Edge along with the Electron apps built
    /// on the same engine (VS Code, Slack, Discord) — all of which expose
    /// their page through the same Document root. Matching on the class
    /// instead of an executable allowlist keeps Electron working without
    /// naming each app. Gecko has classes of its own.
    pub fn is_browser(&self) -> bool {
        if self.class_name == "Chrome_WidgetWin_1" || self.is_gecko() {
            return true;
        }
        self.executable_name()
            .is_some_and(|name| matches!(name, "chrome.exe" | "msedge.exe" | "firefox.exe"))
    }

    /// Whether the Gecko engine draws this window. Every application built on
    /// it registers these classes, for its windows and its dialogs, whatever
    /// its executable is called.
    pub fn is_gecko(&self) -> bool {
        matches!(
            self.class_name.as_str(),
            "MozillaWindowClass" | "MozillaDialogClass"
        )
    }
}

fn process_executable_name(pid: u32) -> Option<String> {
    let path = process_path(pid)?;
    std::path::Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_ascii_lowercase())
}

/// The full path of the program process `pid` runs.
pub(crate) fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        // `QueryFullProcessImageNameW` reports the length it needs, so start
        // at MAX_PATH and grow only for the rare longer path rather than
        // allocating 32KiB for every window.
        let mut buffer = vec![0u16; 260];
        let name = loop {
            let mut length = buffer.len() as u32;
            let result = QueryFullProcessImageNameW(
                process,
                Default::default(),
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            );
            if result.is_ok() {
                break Some(String::from_utf16_lossy(&buffer[..length as usize]));
            }
            if buffer.len() >= 32_768 {
                break None;
            }
            buffer.resize(buffer.len() * 4, 0);
        };
        let _ = CloseHandle(process);
        name
    }
}

unsafe extern "system" fn enum_snapshot_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let windows = &mut *(lparam.0 as *mut Vec<SnapshotWindow>);
        if !IsWindowVisible(hwnd).as_bool()
            || !crate::vdm::is_window_on_current_desktop(hwnd.0 as isize)
        {
            return true.into();
        }
        let class_name = window_class_name(hwnd);
        // The shadow under a menu or list is a window with nothing in it.
        if class_name == GHOST_CLASS || class_name == "SysShadow" {
            return true.into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        windows.push(SnapshotWindow::new(
            hwnd.0 as isize,
            window_title(hwnd),
            class_name,
            pid,
        ));
        true.into()
    }
}

fn find_window_by_class(class_name: &str) -> Option<HWND> {
    let mut wide: Vec<u16> = class_name.encode_utf16().collect();
    wide.push(0);
    unsafe {
        let hwnd = FindWindowW(PCWSTR(wide.as_ptr()), PCWSTR::null()).ok()?;
        if hwnd.is_invalid() { None } else { Some(hwnd) }
    }
}

/// Enumerates visible top-level windows (including empty-titled ones), plus
/// the taskbar and desktop shell windows, for the Snapshot tool's UIA walk.
pub fn list_snapshot_windows() -> Vec<SnapshotWindow> {
    let mut windows: Vec<SnapshotWindow> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_snapshot_proc),
            LPARAM(&mut windows as *mut Vec<SnapshotWindow> as isize),
        );
    }
    for class_name in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Progman"] {
        if let Some(hwnd) = find_window_by_class(class_name)
            && !windows.iter().any(|w| w.handle == hwnd.0 as isize)
        {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            windows.push(SnapshotWindow::new(
                hwnd.0 as isize,
                window_title(hwnd),
                class_name.to_string(),
                pid,
            ));
        }
    }
    windows
}

pub fn exists(handle: isize) -> bool {
    unsafe { IsWindow(Some(HWND(handle as *mut _))).as_bool() }
}

/// Whether the window is still there to see: open and not hidden. A closing
/// window is often hidden before it is destroyed, and a menu's popup is
/// hidden rather than destroyed.
pub fn is_shown(handle: isize) -> bool {
    exists(handle) && unsafe { IsWindowVisible(HWND(handle as *mut _)) }.as_bool()
}

/// The process owning `handle`, or 0 when the window is gone.
pub fn process_id(handle: isize) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(handle as *mut _), Some(&mut pid)) };
    pid
}

/// A process, told apart from a later one that was given the same id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// Start time, or 0 when it could not be read.
    pub started: u64,
}

impl ProcessIdentity {
    /// The process owning `handle`.
    pub fn of_window(handle: isize) -> Self {
        let pid = process_id(handle);
        let started = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).and_then(|process| {
                let mut times = [FILETIME::default(); 4];
                let [created, exited, kernel, user] = &mut times;
                let read = GetProcessTimes(process, created, exited, kernel, user);
                let _ = CloseHandle(process);
                read.map(|()| (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64)
            })
        }
        .unwrap_or(0);
        Self { pid, started }
    }

    /// Whether `handle` still belongs to this process. Windows gives the handle
    /// of a closed window to a new one sooner or later, and the id of an ended
    /// process to another.
    pub fn owns(self, handle: isize) -> bool {
        self.is(Self::of_window(handle))
    }

    fn is(self, now: Self) -> bool {
        self.pid == now.pid
            && (self.started == now.started || self.started == 0 || now.started == 0)
    }
}

/// The visible, titled windows of one process, without its tooltips.
pub fn titled_windows_of(pid: u32) -> Vec<WindowInfo> {
    list_windows()
        .into_iter()
        .filter(|window| window.pid == pid)
        .filter(|window| {
            !window_class_name(HWND(window.handle as *mut _))
                .to_ascii_lowercase()
                .contains("tooltip")
        })
        .collect()
}

/// Whether Windows counts the window `handle` as not responding: its thread
/// has not taken a message for several seconds. Sends it nothing.
pub fn is_hung(handle: isize) -> bool {
    unsafe { IsHungAppWindow(HWND(handle as *mut _)) }.as_bool()
}

/// Whether a visible window of process `pid` is not responding (see
/// [`is_hung`]). Such a process can hold every UI Automation request to it,
/// even one to a window of it that still takes messages.
pub fn has_hung_window(pid: u32) -> bool {
    list_windows()
        .into_iter()
        .any(|window| window.pid == pid && is_hung(window.handle))
}

/// Every top-level window, visible or not.
pub fn all_top_level() -> Vec<isize> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe { (*(lparam.0 as *mut Vec<isize>)).push(hwnd.0 as isize) };
        true.into()
    }
    let mut windows: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect),
            LPARAM(&mut windows as *mut Vec<isize> as isize),
        );
    }
    windows
}

/// Whether the window's thread is taking messages. A UI Automation call into
/// a window that is not would block until its own timeout.
pub fn is_responding(handle: isize, timeout: Duration) -> bool {
    let sent = unsafe {
        SendMessageTimeoutW(
            HWND(handle as *mut _),
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            timeout.as_millis().clamp(1, u32::MAX as u128) as u32,
            None,
        )
    };
    sent.0 != 0
}

/// Reads a window's current screen bounds as `(x, y, width, height)`.
pub fn get_window_rect(handle: isize) -> Option<(i32, i32, i32, i32)> {
    window_rect(handle)
}

/// Whether `(x, y)` is covered by a window belonging to a different top-level
/// window than `owner_handle`.
///
/// UI Automation reports an element's bounds regardless of what is drawn on
/// top of it, so a control behind another window still looks clickable. A
/// click there lands on whatever is in front. `WindowFromPoint` returns the
/// window that would actually receive the click; anything in `owner_handle`'s
/// own top-level chain (its child controls) counts as the owner itself.
pub fn is_point_occluded(x: i32, y: i32, owner_handle: isize) -> bool {
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        if hit.0.is_null() {
            // Nothing there to intercept the click; treat it as reachable and
            // let the existing bounds checks decide.
            return false;
        }
        let owner = HWND(owner_handle as *mut _);
        if hit == owner {
            return false;
        }
        // A hit on one of the owner's own controls resolves to the same
        // top-level window.
        let hit_root = GetAncestor(hit, GA_ROOT);
        let owner_root = GetAncestor(owner, GA_ROOT);
        hit_root.0.is_null() || hit_root != owner_root
    }
}

/// A PID qualifier is a hard filter. A typo must never fall back to
/// matching the entire selector as a fuzzy title in another process.
pub(crate) fn pid_query(query: &str) -> Result<Option<(u32, &str)>, String> {
    let query = query.trim();
    if !query
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pid:"))
    {
        return Ok(None);
    }
    let rest = &query[4..];
    let (number, title) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let pid = number
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| {
            "Use pid:<positive process id> followed by an optional window title".to_string()
        })?;
    Ok(Some((pid, title.trim())))
}

pub(crate) fn pid_target<'a, T>(
    pid: u32,
    title: &str,
    candidates: impl Iterator<Item = (&'a T, u32, &'a str)>,
) -> Result<Option<&'a T>, String> {
    let needle = title.to_lowercase();
    let mut matches = candidates
        .filter(|(_, id, name)| {
            *id == pid && !name.is_empty() && name.to_lowercase().contains(&needle)
        })
        .collect::<Vec<_>>();
    if matches
        .iter()
        .any(|(_, _, name)| name.to_lowercase() == needle)
    {
        matches.retain(|(_, _, name)| name.to_lowercase() == needle);
    }
    match matches.as_slice() {
        [] => Ok(None),
        [(item, _, _)] => Ok(Some(*item)),
        _ => Err(format!(
            "Multiple windows match pid:{pid} {title}; specify a more precise title. They are {}.",
            matches
                .iter()
                .map(|(_, _, name)| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Finds the window `name` names among those of every virtual desktop.
/// `None` when there is none; see [`require_by_name`] for an error that says
/// which ones there are.
pub fn find_by_name(name: &str) -> Result<Option<WindowInfo>, String> {
    match require_by_name(name) {
        Err(error) if error.starts_with(crate::window_search::NOT_FOUND) => Ok(None),
        found => found.map(Some),
    }
}

/// [`find_by_name`] with an error that suggests other names when no window has
/// this one.
pub(crate) fn require_by_name(name: &str) -> Result<WindowInfo, String> {
    let windows: Vec<SnapshotWindow> = list_windows()
        .into_iter()
        .map(|window| {
            let class = window_class_name(HWND(window.handle as *mut _));
            SnapshotWindow::new(window.handle, window.title, class, window.pid)
        })
        .collect();
    crate::window_search::find(name, &windows).map(|window| WindowInfo {
        handle: window.handle,
        title: window.title.clone(),
        pid: window.pid,
    })
}

/// Whether a window of this class is part of the shell, not an application's.
pub(crate) fn is_shell(class_name: &str) -> bool {
    EXCLUDED_CLASSES.contains(&class_name) || class_name == "Shell_SecondaryTrayWnd"
}

/// The process whose content the frame of a packaged app shows.
pub(crate) fn framed_process(frame: isize) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
    let class: Vec<u16> = "Windows.UI.Core.CoreWindow\0".encode_utf16().collect();
    let core = unsafe {
        FindWindowExW(
            Some(HWND(frame as *mut _)),
            None,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
        )
    }
    .ok()?;
    Some(process_id(core.0 as isize)).filter(|&pid| pid != 0)
}

/// What to call a captionless popup without a title: the window it is over.
pub(crate) fn popup_name(handle: isize) -> Option<String> {
    if !is_captionless_popup(handle) {
        return None;
    }
    let owner = window_title(HWND(owner_of(handle)? as *mut _));
    (!owner.trim().is_empty()).then(|| format!("{POPUP_OVER}{owner:?}"))
}

/// How the name of a window without a title of its own, a popup, begins.
pub(crate) const POPUP_OVER: &str = "popup over ";

/// Returns the current foreground (active) top-level window, if any.
/// Used by `App` `resize` mode when no `name` is given.
pub fn foreground_window() -> Option<WindowInfo> {
    unsafe {
        let mut hwnd = GetForegroundWindow();
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        // An application can give the foreground to a hidden window of its
        // own. Nothing can be read or found by title there; the window in
        // front on the screen is the visible one that owns it.
        for _ in 0..16 {
            if IsWindowVisible(hwnd).as_bool() {
                break;
            }
            match GetWindow(hwnd, GW_OWNER) {
                Ok(owner) if !owner.0.is_null() => hwnd = owner,
                _ => return None,
            }
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let title = window_title(hwnd);
        if title.is_empty() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        Some(WindowInfo {
            handle: hwnd.0 as isize,
            title,
            pid,
        })
    }
}

/// The window that owns `handle`, as a dialog's or a menu's owner does.
pub fn owner_of(handle: isize) -> Option<isize> {
    unsafe { GetWindow(HWND(handle as *mut _), GW_OWNER) }
        .ok()
        .filter(|owner| !owner.0.is_null())
        .map(|owner| owner.0 as isize)
}

/// Whether another window owns `handle`, as a dialog's does.
pub fn is_owned(handle: isize) -> bool {
    unsafe { GetWindow(HWND(handle as *mut _), GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null())
}

/// Whether `owner` owns `handle`, directly or through the windows between.
pub fn owned_by(handle: isize, owner: isize) -> bool {
    let mut current = HWND(handle as *mut _);
    // Ownership chains are short; the bound only guards against a cycle.
    for _ in 0..16 {
        match unsafe { GetWindow(current, GW_OWNER) } {
            Ok(next) if !next.0.is_null() => {
                if next.0 as isize == owner {
                    return true;
                }
                current = next;
            }
            _ => return false,
        }
    }
    false
}

/// The dialog a disabled `root` waits on: a titled window of its process that
/// `root` owns and that still takes input.
pub fn owned_dialog_of(root: isize) -> Option<WindowInfo> {
    titled_windows_of(process_id(root))
        .into_iter()
        .find(|window| {
            window.handle != root && is_enabled(window.handle) && owned_by(window.handle, root)
        })
}

/// A dialog that the process of the disabled `root` waits on through another
/// window than `root`: a titled one that takes input while its owner does not.
pub(crate) fn waiting_dialog_of(root: isize) -> Option<WindowInfo> {
    titled_windows_of(process_id(root))
        .into_iter()
        .find(|window| {
            window.handle != root
                && is_enabled(window.handle)
                && owner_of(window.handle).is_some_and(|owner| !is_enabled(owner))
        })
}

/// Says which windows of the process of the disabled `root` still take input:
/// one of them is what it waits on, also when `root` does not own it.
pub(crate) fn other_windows_taking_input(root: isize) -> String {
    let titles: Vec<String> = titled_windows_of(process_id(root))
        .into_iter()
        .filter(|window| window.handle != root && is_enabled(window.handle))
        .map(|window| format!("\"{}\"", window.title))
        .collect();
    if titles.is_empty() {
        String::new()
    } else {
        format!(
            " Windows of that application taking input: {}.",
            titles.join(", ")
        )
    }
}

pub fn is_minimized(handle: isize) -> bool {
    unsafe { IsIconic(HWND(handle as *mut _)).as_bool() }
}

/// Restores a minimized window to its last size and place without making it
/// the active window, and says whether it is restored. A minimized window
/// shows UI Automation little more than its title bar.
pub fn restore_without_activating(handle: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
    let hwnd = HWND(handle as *mut _);
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    crate::semantic::poll_until(Duration::from_millis(500), || !is_minimized(handle))
}

/// Whether a window can currently receive input.
///
/// A window that put up a modal dialog disables itself, and every click on it
/// is discarded. UI Automation does not pass that on: the disabled window's
/// child controls keep reporting `IsEnabled = true`, so a capture offers
/// buttons that do nothing when clicked. Ask Win32 about the top-level window
/// instead.
pub fn is_enabled(handle: isize) -> bool {
    unsafe { IsWindowEnabled(HWND(handle as *mut _)).as_bool() }
}

pub fn is_maximized(handle: isize) -> bool {
    unsafe { IsZoomed(HWND(handle as *mut _)).as_bool() }
}

fn window_rect(handle: isize) -> Option<(i32, i32, i32, i32)> {
    let hwnd = HWND(handle as *mut _);
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut rect).ok()?;
    }
    Some((
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    ))
}

/// Resizes/moves a window, defaulting unset `loc`/`size` to its current bounds.
/// Returns the applied `(x, y, width, height)`.
pub fn resize_window(
    handle: isize,
    loc: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
) -> Result<(i32, i32, i32, i32), String> {
    let (cur_x, cur_y, cur_w, cur_h) =
        window_rect(handle).ok_or("Failed to read window bounds.")?;
    let (x, y) = loc.unwrap_or((cur_x, cur_y));
    let (w, h) = size.unwrap_or((cur_w, cur_h));
    unsafe {
        MoveWindow(HWND(handle as *mut _), x, y, w, h, true).map_err(|e| e.to_string())?;
    }
    window_rect(handle).ok_or_else(|| "Failed to read resized window bounds.".to_string())
}

/// Brings `handle` to the foreground, matching the Python reference's
/// `bring_window_to_top` (AttachThreadInput dance for cross-thread focus transfer).
pub fn switch_to(handle: isize) {
    let hwnd = HWND(handle as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }

        let foreground = GetForegroundWindow();
        if !IsWindow(Some(foreground)).as_bool() {
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
            return;
        }

        let mut fg_pid = 0u32;
        let foreground_thread = GetWindowThreadProcessId(foreground, Some(&mut fg_pid));
        let mut tgt_pid = 0u32;
        let target_thread = GetWindowThreadProcessId(hwnd, Some(&mut tgt_pid));
        let current_tid = GetCurrentThreadId();

        if foreground_thread == 0 || target_thread == 0 || foreground_thread == target_thread {
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
            return;
        }

        let _ = AllowSetForegroundWindow(ASFW_ANY);

        let mut attached = Vec::new();
        for thread in [foreground_thread, target_thread] {
            if thread != current_tid && AttachThreadInput(current_tid, thread, true).as_bool() {
                attached.push(thread);
            }
        }

        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );

        for thread in attached.into_iter().rev() {
            let _ = AttachThreadInput(current_tid, thread, false);
        }
    }
}

/// The window the caller last looked at on its own: the window of the latest
/// `Screenshot(window=...)` or Snapshot. Coordinates read from such an image
/// are meant for that window even where another one covers it.
static VIEWED: AtomicIsize = AtomicIsize::new(0);

/// Records that the caller looked at `handle`.
pub(crate) fn note_viewed(handle: isize) {
    VIEWED.store(handle, Ordering::Relaxed);
}

/// How long a window brought to the front gets to become active.
const FRONT_WAIT: Duration = Duration::from_millis(500);

/// Brings the window a real click at `(x, y)` is meant for to the front, so
/// that the click is not spent activating it and does not land on a window in
/// front of it. That is `owner`'s window when the click names an element, else
/// the last viewed window when it contains the point, else the window at the
/// point. Returns that window's title when it had to be brought forward.
pub(crate) fn bring_forward_for_click(x: i32, y: i32, owner: Option<isize>) -> Option<String> {
    let contains = |handle: isize| {
        window_rect(handle).is_some_and(|(left, top, width, height)| {
            x >= left && y >= top && x < left + width && y < top + height
        })
    };
    let viewed = Some(VIEWED.load(Ordering::Relaxed))
        .filter(|&handle| handle != 0 && is_shown(handle) && contains(handle));
    let target = owner
        .map(root_window)
        .or(viewed)
        .or_else(|| root_window_at(x, y))?;
    let hit = root_window_at(x, y);
    // A menu or drop-down list takes the click as it is, and bringing a window
    // forward would close it.
    if takes_click_where_it_is(target)
        || hit.is_some_and(|hit| {
            hit != target && takes_click_where_it_is(hit) && process_id(hit) == process_id(target)
        })
    {
        return None;
    }
    if root_window(foreground_handle()) == target && hit == Some(target) {
        return None;
    }
    switch_to(target);
    let until = Instant::now() + FRONT_WAIT;
    while root_window(foreground_handle()) != target && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    (root_window(foreground_handle()) == target).then(|| shown_name(target))
}

/// What to call a window in a message: its title, or else whose popup it is or
/// what class it has.
pub(crate) fn shown_name(handle: isize) -> String {
    let hwnd = HWND(handle as *mut _);
    let title = window_title(hwnd);
    if !title.trim().is_empty() {
        return title;
    }
    owner_of(handle)
        .map(|owner| window_title(HWND(owner as *mut _)))
        .filter(|owner| !owner.trim().is_empty())
        .map_or_else(
            || format!("untitled window of class {}", window_class_name(hwnd)),
            |owner| format!("untitled window over {owner}"),
        )
}

/// Whether `window` is a menu or a drop-down list: a window without a caption
/// that is a menu or belongs to another window.
fn is_popup(window: isize) -> bool {
    let hwnd = HWND(window as *mut _);
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    if style & WS_CAPTION.0 == WS_CAPTION.0 {
        return false;
    }
    let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null());
    owned || window_class_name(hwnd) == "#32768"
}

/// Whether `window` takes a click without being brought to the front, which
/// would close it: a popup, or a captionless window kept off the taskbar or
/// from being activated. The list of a standard combo box is one no window
/// owns.
fn takes_click_where_it_is(window: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    let hwnd = HWND(window as *mut _);
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let extended = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    is_popup(window)
        || style & WS_CAPTION.0 != WS_CAPTION.0
            && extended & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0
}

/// Whether `window` has a title bar.
pub(crate) fn has_caption(window: isize) -> bool {
    let style = unsafe { GetWindowLongPtrW(HWND(window as *mut _), GWL_STYLE) } as u32;
    style & WS_CAPTION.0 == WS_CAPTION.0
}

/// Whether `window` is a captionless popup, as a menu or drop-down is. Unlike
/// [`is_popup`] it takes a popup no window owns, which some toolkits make and
/// the list of a standard combo box is.
pub(crate) fn is_captionless_popup(window: isize) -> bool {
    let hwnd = HWND(window as *mut _);
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    style & WS_CAPTION.0 != WS_CAPTION.0
        && (style & WS_POPUP.0 != 0 || is_popup(window) || window_class_name(hwnd) == "ComboLBox")
}

/// The top-level window a click at `(x, y)` would reach, if any.
pub fn root_window_at(x: i32, y: i32) -> Option<isize> {
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    (!hit.0.is_null()).then(|| root_window(hit.0 as isize))
}

/// How many points across and down are looked at for a window in front.
const COVER_POINTS: i32 = 24;

/// A window of another process drawn over `area` (left, top, right, bottom),
/// which `handle` takes up. The picture Windows itself shows of a window that
/// stopped answering is that window.
pub(crate) fn covering_window(handle: isize, area: (i32, i32, i32, i32)) -> Option<isize> {
    let (left, top, right, bottom) = area;
    let pid = process_id(handle);
    let mut cleared: Vec<isize> = vec![root_window(handle)];
    for row in 0..COVER_POINTS {
        for column in 0..COVER_POINTS {
            let x = left + (right - left) * (2 * column + 1) / (2 * COVER_POINTS);
            let y = top + (bottom - top) * (2 * row + 1) / (2 * COVER_POINTS);
            let Some(hit) = root_window_at(x, y).filter(|hit| !cleared.contains(hit)) else {
                continue;
            };
            if process_id(hit) != pid && window_class_name(HWND(hit as *mut _)) != GHOST_CLASS {
                return Some(hit);
            }
            cleared.push(hit);
        }
    }
    None
}

/// The top-level window `handle` now belongs to — itself, unless it has been
/// reparented since it was seen. A packaged app's `CoreWindow` is briefly
/// top-level while the app starts, then moves inside its
/// `ApplicationFrameWindow`.
pub fn root_window(handle: isize) -> isize {
    let root = unsafe { GetAncestor(HWND(handle as *mut _), GA_ROOT) };
    if root.0.is_null() {
        handle
    } else {
        root.0 as isize
    }
}

/// The window that is active, or 0.
pub fn foreground_handle() -> isize {
    unsafe { GetForegroundWindow() }.0 as isize
}

/// Whether keys sent now reach `handle`'s application: its window is active,
/// it is a popup of the active window, or its process holds the focus.
pub fn has_keyboard(handle: isize) -> bool {
    let foreground = foreground_handle();
    if foreground == 0 {
        return false;
    }
    let pid = process_id(handle);
    let owner = unsafe { GetAncestor(HWND(handle as *mut _), GA_ROOTOWNER) };
    if foreground == handle || foreground == owner.0 as isize || process_id(foreground) == pid {
        return true;
    }
    // A packaged app's frame is active while its other process has the focus.
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(0, &mut info) }.is_ok()
        && !info.hwndFocus.0.is_null()
        && process_id(info.hwndFocus.0 as isize) == pid
}

/// How long a launch waits for a window it did not see before settling for
/// one that was already open — the app may be single-instance and have
/// activated its existing window instead of opening another.
const EXISTING_WINDOW_GRACE: Duration = Duration::from_millis(1500);

/// Waits up to `timeout` for a window belonging to `pid` (if given) or whose
/// title contains `name` (case-insensitive) to appear, and returns its handle.
///
/// Windows listed in `existing` were open before the launch, so a title that
/// merely mentions the app — a terminal tab reading "calculate 8*9 in
/// Calculator" — would otherwise be taken for it the moment the wait began.
/// They only count once the grace period has passed with nothing new.
pub fn wait_for_window(
    pid: Option<u32>,
    name: &str,
    timeout: Duration,
    existing: &[isize],
) -> Option<isize> {
    let start = Instant::now();
    let name_lower = name.to_lowercase();
    loop {
        let windows = list_windows();
        let matches = |window: &&WindowInfo| {
            pid == Some(window.pid) || window.title.to_lowercase().contains(&name_lower)
        };
        // The title that is exactly the app's name beats one that mentions it.
        let best = |candidates: Vec<&WindowInfo>| {
            candidates
                .iter()
                .find(|w| w.title.to_lowercase() == name_lower || pid == Some(w.pid))
                .or(candidates.first())
                .map(|w| w.handle)
        };
        // A Start Menu name often adds a version or edition to the title the
        // application shows ("Editor 2.0" opens "Editor"), and the launcher's
        // pid is not the application's. A window that was not there before may
        // carry the shorter name.
        let names_it = |window: &&WindowInfo| {
            let title = window.title.trim().to_lowercase();
            title.chars().count() >= 3 && name_lower.starts_with(&title)
        };
        let new: Vec<&WindowInfo> = windows
            .iter()
            .filter(|w| !existing.contains(&w.handle))
            .filter(|w| matches(w) || names_it(w))
            .collect();
        if let Some(handle) = best(new) {
            return Some(handle);
        }
        if start.elapsed() >= EXISTING_WINDOW_GRACE {
            let old: Vec<&WindowInfo> = windows.iter().filter(matches).collect();
            if let Some(handle) = best(old) {
                return Some(handle);
            }
        }
        if start.elapsed() >= timeout {
            return None;
        }
        // Enumeration costs about a millisecond; a coarse poll only delayed
        // the response past the moment the window appeared.
        std::thread::sleep(Duration::from_millis(50));
    }
}

// Occlusion is covered by `tests/occlusion.rs`, which stacks two windows it
// owns. The tests that lived here derived their geometry from whatever window
// happened to be in the foreground and returned early when there was none, so
// they asserted nothing on a headless CI runner while still reporting success.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gecko_engine_is_told_by_window_class_not_program_name() {
        // This test's own executable stands in for a browser of another name.
        let window = |class: &str| {
            SnapshotWindow::new(0, String::new(), class.to_string(), std::process::id())
        };
        for class in ["MozillaWindowClass", "MozillaDialogClass"] {
            assert!(window(class).is_gecko());
            assert!(window(class).is_browser());
        }
        assert!(!window("Chrome_WidgetWin_1").is_gecko());
        assert!(!window("Notepad").is_gecko());
    }

    #[test]
    fn a_reused_process_id_is_another_process() {
        let process = |pid, started| ProcessIdentity { pid, started };
        assert!(process(7, 100).is(process(7, 100)));
        assert!(!process(7, 100).is(process(7, 200)));
        assert!(!process(7, 100).is(process(8, 100)));
        // A start time that could not be read decides nothing.
        assert!(process(7, 100).is(process(7, 0)));
        assert!(!process(7, 0).is(process(8, 0)));
    }

    /// A plain window titled `title` at `(x, y)`, on its own thread.
    fn show_window(title: &'static str, x: i32, y: i32) -> isize {
        show_owned(title, x, y, None)
    }

    /// A window titled `title` at `(x, y)`, on its own thread: a captionless
    /// popup of `owner` when one is given.
    fn show_owned(title: &'static str, x: i32, y: i32, owner: Option<isize>) -> isize {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, GetMessageW, MSG, TranslateMessage, WINDOW_EX_STYLE,
            WS_BORDER, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let wide: Vec<u16> = title.encode_utf16().chain([0]).collect();
            // Owner 0 asks for a popup no window owns, as a combo box's list is.
            let window = CreateWindowExW(
                if owner == Some(0) {
                    WS_EX_TOOLWINDOW | WS_EX_TOPMOST
                } else {
                    WINDOW_EX_STYLE(0)
                },
                windows::core::w!("Static"),
                PCWSTR(wide.as_ptr()),
                match owner {
                    Some(_) => WS_POPUP | WS_BORDER | WS_VISIBLE,
                    None => WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                },
                x,
                y,
                400,
                300,
                owner
                    .filter(|&owner| owner != 0)
                    .map(|owner| HWND(owner as *mut _)),
                None,
                None,
                None,
            )
            .unwrap();
            sender.send(window.0 as isize).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        });
        receiver.recv().unwrap()
    }

    fn close(window: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        unsafe {
            let _ = PostMessageW(Some(HWND(window as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    #[test]
    #[ignore = "takes the foreground of an interactive Windows desktop; run with --ignored"]
    fn a_real_click_brings_the_viewed_window_forward_first() {
        let behind = show_window("click target behind", 200, 200);
        let front = show_window("window in front", 250, 250);
        switch_to(front);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(root_window_at(300, 300), Some(front));

        // The caller looked at the window behind: the click is meant for it.
        note_viewed(behind);
        let brought = bring_forward_for_click(300, 300, None);
        assert_eq!(brought.as_deref(), Some("click target behind"));
        assert_eq!(root_window(foreground_handle()), behind);
        assert_eq!(root_window_at(300, 300), Some(behind));

        // Already in front and under the point: nothing to do.
        assert_eq!(bring_forward_for_click(300, 300, None), None);

        // A click naming an element goes to the element's window.
        let brought = bring_forward_for_click(300, 300, Some(front));
        assert_eq!(brought.as_deref(), Some("window in front"));
        assert_eq!(root_window(foreground_handle()), front);

        // A drop-down list the window in front opened takes the click as it
        // is: bringing any window forward would close it.
        let popup = show_owned("drop-down", 280, 280, Some(front));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(root_window_at(300, 300), Some(popup));
        note_viewed(behind);
        assert_eq!(bring_forward_for_click(300, 300, None), None);
        assert_eq!(bring_forward_for_click(300, 300, Some(popup)), None);
        assert_eq!(root_window_at(300, 300), Some(popup));

        close(popup);

        // So does one that no window owns.
        let list = show_owned("", 280, 280, Some(0));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(root_window_at(300, 300), Some(list));
        note_viewed(0);
        assert_eq!(bring_forward_for_click(300, 300, None), None);
        close(list);

        close(front);
        close(behind);
    }
}
