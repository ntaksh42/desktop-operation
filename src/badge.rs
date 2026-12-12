//! A small label that says which session is operating the desktop and with
//! which tool, next to the window it acts on.
//!
//! Several agent sessions can run this server at once, each its own process,
//! and most of their actions happen in the background with no cursor moving.
//! The badge lets the person at the computer tell them apart. Each process has
//! one badge. It sits on the upper edge of the window being acted on, or, when
//! a call names no window, in the lower right corner of the screen, stacked
//! over the badges of other processes already there. Like the input border, it is excluded from capture, transparent to
//! the mouse, and never takes focus.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DT_CALCRECT, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetMonitorInfoW, HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetClientRect,
    GetMessageW, GetWindowRect, HWND_TOPMOST, IsWindowVisible, LWA_ALPHA, MSG, RegisterClassExW,
    SPI_GETWORKAREA, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_PAINT, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// The badge window class. Window listings skip it.
pub const CLASS_NAME: &str = "DesktopOperationSessionBadge";
/// Tools that act on the desktop UI, for which the badge is shown.
const UI_TOOLS: &[&str] = &[
    "App",
    "Click",
    "InvokeElement",
    "Move",
    "MultiEdit",
    "MultiSelect",
    "Scroll",
    "Sequence",
    "Shortcut",
    "Type",
];
/// How long the badge stays, marked idle, after the last call ends. An agent
/// thinks for seconds between calls, and the badge should not blink out each
/// time.
const IDLE_HIDE: Duration = Duration::from_secs(15);
/// How often an idle badge checks that its window is still there.
const IDLE_TICK: Duration = Duration::from_millis(300);
/// What an idle badge says in place of a tool name.
const IDLE_TEXT: &str = "待機中";
/// Text color of an idle badge: dimmed.
const IDLE_COLOR: u32 = 0x0090_9090;
/// Background (0x00BBGGRR): near black.
const BACKGROUND: u32 = 0x0020_1C1C;
/// Session colors (0x00BBGGRR), told apart on a dark background: blue,
/// orange, green, magenta, teal, yellow, violet, coral.
const PALETTE: [u32; 8] = [
    0x00F0_9A3B,
    0x0000_9CFF,
    0x0050_C84A,
    0x00C8_4CE0,
    0x00C8_C030,
    0x0030_D8F0,
    0x00F0_70A0,
    0x0070_70FF,
];
/// Width of the colored stripe on the left edge, before DPI scaling.
const STRIPE_PX: i32 = 6;
/// The mark before the session name, drawn in the session's color.
const DOT: &str = "\u{25CF}  ";
const TEXT: u32 = 0x00FF_FFFF;

static BADGE_WINDOW: OnceLock<Option<isize>> = OnceLock::new();
/// The text being shown, as UTF-16 without a terminator.
static BADGE_TEXT: Mutex<Vec<u16>> = Mutex::new(Vec::new());
/// Calls under way that show the badge.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// Bumped on every show, so a pending hide for an older call does nothing.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The window the badge sits on, or 0 while it sits in the screen corner.
static ANCHOR: AtomicIsize = AtomicIsize::new(0);
/// Whether no call is under way and the badge only says the session is idle.
static IDLE: AtomicBool = AtomicBool::new(false);
/// How long a call has to name its window before the badge goes to the
/// corner, so a call that names one does not flash there first.
const ANCHOR_GRACE: Duration = Duration::from_millis(150);

/// True unless the operator turned the badge off.
fn badge_enabled() -> bool {
    !matches!(
        std::env::var("WINDOWS_MCP_SESSION_BADGE").as_deref(),
        Ok("0") | Ok("false") | Ok("off")
    )
}

/// The name this server process goes by on the badge and in the audit log.
///
/// `WINDOWS_MCP_SESSION_LABEL` wins. Otherwise it is the folder the server was
/// started in (the client's project), followed by the start of the client's
/// session id when the client passes one down, so two sessions in one folder
/// still differ.
pub fn session_label() -> &'static str {
    static LABEL: OnceLock<String> = OnceLock::new();
    LABEL.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        if let Some(label) = var("WINDOWS_MCP_SESSION_LABEL") {
            return label.trim().to_string();
        }
        let folder = std::env::current_dir()
            .ok()
            .and_then(|dir| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "desktop-operation".to_string());
        let session = [
            "ORCA_AGENT_SESSION_ID",
            "CLAUDE_CODE_SESSION_ID",
            "CODEX_SESSION_ID",
        ]
        .iter()
        .find_map(|name| var(name));
        label_from(&folder, session.as_deref(), std::process::id())
    })
}

/// `folder #session` from the first 6 characters of a session id, or
/// `folder #pid` when there is none.
fn label_from(folder: &str, session: Option<&str>, pid: u32) -> String {
    let tag = match session {
        Some(id) => id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(6)
            .collect::<String>(),
        None => pid.to_string(),
    };
    format!("{folder} #{tag}")
}

/// What the badge says, after its colored dot, while `tool` runs.
fn badge_text(tool: &str) -> String {
    format!("{}  \u{00B7}  {tool}", session_label())
}

/// This session's color, the same for the same label on every run, so a
/// session keeps its color and two sessions most likely differ.
pub fn session_color() -> u32 {
    color_for(session_label())
}

fn color_for(label: &str) -> u32 {
    // FNV-1a: stable across runs and builds, unlike the std hasher.
    let hash = label.bytes().fold(0x811C_9DC5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    PALETTE[hash as usize % PALETTE.len()]
}

/// Width and height in pixels of `text` drawn with the font selected in `dc`.
unsafe fn text_size(dc: windows::Win32::Graphics::Gdi::HDC, text: &str) -> (i32, i32) {
    let mut chars: Vec<u16> = text.encode_utf16().collect();
    let mut size = RECT::default();
    unsafe {
        DrawTextW(
            dc,
            &mut chars,
            &mut size,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
    (size.right - size.left, size.bottom - size.top)
}

/// Shows the badge until dropped, then marked idle for [`IDLE_HIDE`].
#[derive(Debug)]
pub struct BadgeGuard {
    shown: bool,
}

/// Shows the badge for `tool` when it acts on the desktop UI.
pub fn begin(tool: &str) -> BadgeGuard {
    if !UI_TOOLS.contains(&tool) || !badge_enabled() {
        return BadgeGuard { shown: false };
    }
    let Some(hwnd) = badge_window() else {
        return BadgeGuard { shown: false };
    };
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    IDLE.store(false, Ordering::SeqCst);
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(mut text) = BADGE_TEXT.lock() {
        *text = badge_text(tool).encode_utf16().collect();
    }
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    if visible {
        // Shown for an earlier call: keep its place, with the new text.
        place(hwnd, ANCHOR.load(Ordering::SeqCst));
    } else {
        thread::spawn(move || {
            thread::sleep(ANCHOR_GRACE);
            if GENERATION.load(Ordering::SeqCst) == generation
                && ACTIVE.load(Ordering::SeqCst) > 0
                && let Some(hwnd) = badge_window()
                && !unsafe { IsWindowVisible(hwnd) }.as_bool()
            {
                place(hwnd, 0);
            }
        });
    }
    BadgeGuard { shown: true }
}

thread_local! {
    static TARGET: Cell<isize> = const { Cell::new(0) };
}

/// The window the call on this thread last acted on, forgetting it; 0 when it
/// named none since.
pub(crate) fn take_target() -> isize {
    TARGET.with(|target| target.replace(0))
}

/// Moves the badge onto `window`, the window a call is acting on. Does nothing
/// but note it ([`take_target`]) while no call shows the badge.
pub fn set_target(window: isize) {
    if window != 0 {
        TARGET.with(|target| target.set(window));
    }
    if window == 0 || ACTIVE.load(Ordering::SeqCst) == 0 {
        return;
    }
    let Some(hwnd) = badge_window() else {
        return;
    };
    let window = crate::window::root_window(window);
    if ANCHOR.load(Ordering::SeqCst) == window && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return;
    }
    place(hwnd, window);
}

impl Drop for BadgeGuard {
    fn drop(&mut self) {
        if !self.shown || ACTIVE.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let generation = GENERATION.load(Ordering::SeqCst);
        thread::spawn(move || idle(generation));
    }
}

/// Keeps the badge up, dimmed and marked idle, until a call starts again, its
/// window closes, or [`IDLE_HIDE`] passes. It follows its window if that moves.
fn idle(generation: u64) {
    let Some(hwnd) = badge_window() else {
        return;
    };
    let current =
        || ACTIVE.load(Ordering::SeqCst) == 0 && GENERATION.load(Ordering::SeqCst) == generation;
    if !current() {
        return;
    }
    IDLE.store(true, Ordering::SeqCst);
    if let Ok(mut text) = BADGE_TEXT.lock() {
        *text = badge_text(IDLE_TEXT).encode_utf16().collect();
    }
    let since = std::time::Instant::now();
    let mut shown_at = None;
    loop {
        if !current() {
            return;
        }
        let anchor = ANCHOR.load(Ordering::SeqCst);
        let gone = anchor != 0 && !crate::window::is_shown(anchor);
        if gone || since.elapsed() >= IDLE_HIDE {
            break;
        }
        // Redrawn once for the idle text, then only when its window moved.
        let at = (anchor != 0)
            .then(|| frame(anchor))
            .flatten()
            .map(|r| (r.left, r.top, r.right, r.bottom));
        if shown_at.is_none() || at != shown_at.flatten() {
            place(hwnd, anchor);
            shown_at = Some(at);
        }
        thread::sleep(IDLE_TICK);
    }
    if current() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        ANCHOR.store(0, Ordering::SeqCst);
        IDLE.store(false, Ordering::SeqCst);
    }
}

/// Font height in pixels at the system DPI.
fn scaled(px: i32) -> i32 {
    let dpi = unsafe { GetDpiForSystem() } as i32;
    px * dpi.max(96) / 96
}

fn font() -> HFONT {
    unsafe {
        CreateFontW(
            -scaled(14),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            0,
            w!("Segoe UI"),
        )
    }
}

/// Sizes the badge to its text and puts it on the upper edge of `anchor`, or
/// with `anchor` 0 in the lower right corner of the primary work area, above
/// any other session's badge already shown there.
fn place(hwnd: HWND, anchor: isize) {
    let text = BADGE_TEXT
        .lock()
        .map(|t| String::from_utf16_lossy(&t))
        .unwrap_or_default();
    let (pad_x, pad_y, stripe) = (scaled(12), scaled(6), scaled(STRIPE_PX));
    let ((dot_w, _), (text_w, text_h)) = unsafe {
        let dc = CreateCompatibleDC(None);
        let font = font();
        let old = SelectObject(dc, font.into());
        let sizes = (text_size(dc, DOT), text_size(dc, &text));
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        sizes
    };
    let width = dot_w + text_w + pad_x * 2 + stripe;
    let height = text_h + pad_y * 2;
    let anchored = (anchor != 0)
        .then(|| frame(anchor).map(|frame| (frame, work_area(anchor))))
        .flatten();
    if let Some((frame, area)) = anchored {
        let (left, top) = beside(frame, area, width, height, scaled(4));
        ANCHOR.store(anchor, Ordering::SeqCst);
        show_at(hwnd, left, top, width, height);
        return;
    }
    let was_in_corner = ANCHOR.swap(0, Ordering::SeqCst) == 0;
    let mut area = RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut area as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    let margin = scaled(12);
    let top = if was_in_corner && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        // Already shown: stay in its row, so badges do not keep pushing each
        // other up.
        let mut own = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut own) };
        own.top
    } else {
        let others: Vec<(i32, i32)> = other_badges(hwnd)
            .into_iter()
            .filter_map(|other| {
                let mut rect = RECT::default();
                unsafe { GetWindowRect(other, &mut rect) }
                    .is_ok()
                    .then_some((rect.top, rect.bottom))
            })
            .collect();
        free_row(area.bottom - margin, height, scaled(6), &others)
    };
    show_at(hwnd, area.right - margin - width, top, width, height);
}

fn show_at(hwnd: HWND, left: i32, top: i32, width: i32, height: i32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            left,
            top,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

/// The visible frame of `window`, without the invisible resize borders.
fn frame(window: isize) -> Option<RECT> {
    let hwnd = HWND(window as *mut _);
    let mut rect = RECT::default();
    let dwm = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_err() && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// The work area of the monitor `window` is on.
fn work_area(window: isize) -> RECT {
    let monitor = unsafe { MonitorFromWindow(HWND(window as *mut _), MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let _ = unsafe { GetMonitorInfoW(monitor, &mut info) };
    info.rcWork
}

/// Where a badge of `width` x `height` goes for a window with `frame`: right
/// aligned just above it, or, when the screen has no room above (a maximized
/// window), inside its lower edge, where it covers no title bar buttons.
fn beside(frame: RECT, area: RECT, width: i32, height: i32, gap: i32) -> (i32, i32) {
    let left = (frame.right - width).max(frame.left).max(area.left);
    let above = frame.top - gap - height;
    let top = if above >= area.top {
        above
    } else {
        frame.bottom.min(area.bottom) - gap - height
    };
    (left, top)
}

/// The top of the lowest row of `height` above `bottom` that overlaps none of
/// the `others` (top, bottom) spans, rows `gap` apart.
fn free_row(bottom: i32, height: i32, gap: i32, others: &[(i32, i32)]) -> i32 {
    let mut top = bottom - height;
    while let Some(&(other_top, _)) = others
        .iter()
        .find(|&&(other_top, other_bottom)| other_top < top + height && top < other_bottom)
    {
        top = other_top - gap - height;
    }
    top
}

/// Visible badges of other processes.
fn other_badges(own: HWND) -> Vec<HWND> {
    let class: Vec<u16> = CLASS_NAME.encode_utf16().chain([0]).collect();
    let mut found = Vec::new();
    let mut after: Option<HWND> = None;
    unsafe {
        while let Ok(hwnd) = FindWindowExW(None, after, PCWSTR(class.as_ptr()), PCWSTR::null()) {
            if hwnd != own && IsWindowVisible(hwnd).as_bool() {
                found.push(hwnd);
            }
            after = Some(hwnd);
        }
    }
    found
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg != WM_PAINT {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let background = CreateSolidBrush(COLORREF(BACKGROUND));
        FillRect(hdc, &rc, background);
        let _ = DeleteObject(background.into());
        let color = session_color();
        let stripe = CreateSolidBrush(COLORREF(color));
        let edge = RECT {
            right: rc.left + scaled(STRIPE_PX),
            ..rc
        };
        FillRect(hdc, &edge, stripe);
        let _ = DeleteObject(stripe.into());

        let font = font();
        let old = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        let left = rc.left + scaled(STRIPE_PX) + scaled(12);
        SetTextColor(hdc, COLORREF(color));
        let mut dot: Vec<u16> = DOT.encode_utf16().collect();
        let mut dot_area = RECT { left, ..rc };
        DrawTextW(
            hdc,
            &mut dot,
            &mut dot_area,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let idle = IDLE.load(Ordering::SeqCst);
        SetTextColor(hdc, COLORREF(if idle { IDLE_COLOR } else { TEXT }));
        let mut text = BADGE_TEXT.lock().map(|t| t.clone()).unwrap_or_default();
        let mut area = RECT {
            left: left + text_size(hdc, DOT).0,
            ..rc
        };
        DrawTextW(
            hdc,
            &mut text,
            &mut area,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
        let _ = DeleteObject(font.into());
        let _ = EndPaint(hwnd, &ps);
    }
    LRESULT(0)
}

unsafe fn create_badge() -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(PCWSTR::null())
            .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
        let class: Vec<u16> = CLASS_NAME.encode_utf16().chain([0]).collect();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class.as_ptr()),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;
        // The layered attributes come first: Windows refuses the display
        // affinity of a layered window that has none yet (0x80070008).
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 235, LWA_ALPHA).map_err(|e| {
            let _ = DestroyWindow(hwnd);
            format!("SetLayeredWindowAttributes failed: {e}")
        })?;
        // Never in Screenshot or Snapshot images.
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).map_err(|e| {
            let _ = DestroyWindow(hwnd);
            format!("SetWindowDisplayAffinity failed: {e}")
        })?;
        Ok(hwnd)
    }
}

/// The badge window, created with the thread that pumps its messages on
/// first use; `None` when it could not be created.
fn badge_window() -> Option<HWND> {
    let handle = *BADGE_WINDOW.get_or_init(|| {
        let (ready_tx, ready_rx) = sync_channel::<Option<isize>>(0);
        thread::spawn(move || {
            let hwnd = match unsafe { create_badge() } {
                Ok(hwnd) => hwnd,
                Err(_) => {
                    let _ = ready_tx.send(None);
                    return;
                }
            };
            let _ = ready_tx.send(Some(hwnd.0 as isize));
            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });
        ready_rx.recv().ok().flatten()
    });
    handle.map(|handle| HWND(handle as *mut _))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_takes_the_start_of_the_session_id_or_the_pid() {
        assert_eq!(label_from("app", Some("3de0-4762-83d1"), 42), "app #3de047");
        assert_eq!(label_from("app", None, 42), "app #42");
    }

    #[test]
    fn a_label_keeps_its_color_and_labels_spread_over_the_palette() {
        assert_eq!(color_for("app #3de047"), color_for("app #3de047"));
        let colors: std::collections::HashSet<u32> =
            (0..32).map(|i| color_for(&format!("app #{i}"))).collect();
        assert!(colors.len() >= 6, "{colors:?}");
    }

    #[test]
    fn a_badge_sits_above_its_window_or_inside_a_maximized_one() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let window = RECT {
            left: 100,
            top: 200,
            right: 600,
            bottom: 700,
        };
        assert_eq!(beside(window, area, 300, 30, 4), (300, 166));
        let maximized = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(beside(maximized, area, 300, 30, 4), (1620, 1006));
        // Wider than a narrow window: it starts at the window's left edge.
        let narrow = RECT {
            left: 100,
            top: 200,
            right: 250,
            bottom: 700,
        };
        assert_eq!(beside(narrow, area, 300, 30, 4).0, 100);
    }

    #[test]
    fn a_badge_takes_the_lowest_free_row() {
        assert_eq!(free_row(100, 20, 5, &[]), 80);
        assert_eq!(free_row(100, 20, 5, &[(80, 100)]), 55);
        // A row freed below is taken again.
        assert_eq!(free_row(100, 20, 5, &[(55, 75)]), 80);
    }

    #[test]
    fn the_badge_window_can_be_created() {
        let hwnd = unsafe { create_badge() }.expect("badge window");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn only_ui_tools_show_the_badge() {
        assert!(!begin("FileSystem").shown);
        assert!(!begin("Snapshot").shown);
    }
}
