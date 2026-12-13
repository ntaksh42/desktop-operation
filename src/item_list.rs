//! Items of Win32 list boxes and the tabs of Win32 tab controls, read and
//! selected with the controls' own messages, for a window UI Automation
//! cannot read.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::MapWindowPoints;
use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongPtrW};

use crate::native::{Control, Kind};
use crate::remote_buffer::RemoteBuffer;
use crate::win32_tree::{rect_of, send};

const LB_SETSEL: u32 = 0x0185;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETSEL: u32 = 0x0187;
const LB_GETTEXT: u32 = 0x0189;
const LB_GETTEXTLEN: u32 = 0x018A;
const LB_GETCOUNT: u32 = 0x018B;
const LB_GETTOPINDEX: u32 = 0x018E;
const LB_GETITEMRECT: u32 = 0x0198;
const LBS_OWNERDRAW: i32 = 0x0030;
const LBS_HASSTRINGS: i32 = 0x0040;
/// Several items can be selected: `LBS_MULTIPLESEL` and `LBS_EXTENDEDSEL`.
const LBS_SEVERAL: i32 = 0x0808;

const TCM_GETITEMCOUNT: u32 = 0x1304;
const TCM_GETITEMRECT: u32 = 0x130A;
const TCM_GETCURSEL: u32 = 0x130B;
const TCM_SETCURFOCUS: u32 = 0x1330;
const TCM_GETITEMW: u32 = 0x133C;
const TCIF_TEXT: u32 = 0x1;

/// Longest tab text read.
const TEXT_CHARS: usize = 260;
/// Bytes set aside for `TCITEMW` at the start of the buffer.
const ITEM_BYTES: usize = 48;

/// One item that shows.
pub(crate) struct Item {
    pub index: usize,
    pub text: String,
    pub selected: bool,
    pub rect: RECT,
}

/// The list box or tab control `window` is, if it is one.
pub(crate) fn kind_of(window: HWND) -> Option<Kind> {
    Control::from_window(window.0 as isize)
        .map(|control| control.kind)
        .filter(|kind| matches!(kind, Kind::ListBox | Kind::Tabs))
}

/// The items of `window` that are in view, at most `limit` of them.
pub(crate) fn shown_items(window: HWND, limit: usize) -> Vec<Item> {
    let area = rect_of(window);
    let (first, count) = match kind_of(window) {
        Some(Kind::ListBox) => (
            send(window, LB_GETTOPINDEX, 0, 0).unwrap_or(0),
            send(window, LB_GETCOUNT, 0, 0).unwrap_or(0) as isize,
        ),
        Some(_) => (
            0,
            send(window, TCM_GETITEMCOUNT, 0, 0).unwrap_or(0) as isize,
        ),
        None => return Vec::new(),
    };
    (first..count.max(0) as usize)
        .take(limit)
        .map_while(|index| {
            let rect = item_rect(window, index)?;
            let shows = rect.top < area.bottom && rect.left < area.right;
            shows.then_some((index, rect))
        })
        .filter_map(|(index, rect)| {
            Some(Item {
                index,
                text: text(window, index)?,
                selected: is_selected(window, index) == Some(true),
                rect,
            })
        })
        .collect()
}

/// What item `index` says, `None` for one that is drawn without a text.
pub(crate) fn text(window: HWND, index: usize) -> Option<String> {
    if kind_of(window)? == Kind::Tabs {
        return tab_text(window, index);
    }
    let style = unsafe { GetWindowLongPtrW(window, GWL_STYLE) } as i32;
    // Such a list keeps numbers of its own in place of texts.
    if style & LBS_OWNERDRAW != 0 && style & LBS_HASSTRINGS == 0 {
        return None;
    }
    let length = send(window, LB_GETTEXTLEN, index, 0)? as isize;
    if length < 0 {
        return None;
    }
    let mut buffer = vec![0u16; length as usize + 1];
    let copied = send(window, LB_GETTEXT, index, buffer.as_mut_ptr() as isize)? as isize;
    (copied >= 0)
        .then(|| String::from_utf16_lossy(&buffer[..(copied as usize).min(length as usize)]))
}

fn tab_text(window: HWND, index: usize) -> Option<String> {
    let remote = RemoteBuffer::open(window, ITEM_BYTES + TEXT_CHARS * 2)?;
    let text = remote.address() + ITEM_BYTES as u64;
    // mask, state, stateMask, pszText, cchTextMax.
    let mut request = [0u8; ITEM_BYTES];
    request[0..4].copy_from_slice(&TCIF_TEXT.to_le_bytes());
    if remote.narrow {
        request[12..16].copy_from_slice(&(text as u32).to_le_bytes());
        request[16..20].copy_from_slice(&(TEXT_CHARS as i32).to_le_bytes());
    } else {
        request[16..24].copy_from_slice(&text.to_le_bytes());
        request[24..28].copy_from_slice(&(TEXT_CHARS as i32).to_le_bytes());
    }
    remote.write(&request)?;
    if remote.ask(window, TCM_GETITEMW, index)? == 0 {
        return None;
    }
    let mut chars = vec![0u8; TEXT_CHARS * 2];
    remote.read(ITEM_BYTES, &mut chars)?;
    let wide: Vec<u16> = chars
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&unit| unit != 0)
        .collect();
    Some(String::from_utf16_lossy(&wide))
}

/// Where item `index` is on the screen.
pub(crate) fn item_rect(window: HWND, index: usize) -> Option<RECT> {
    let mut rect = RECT::default();
    if kind_of(window)? == Kind::Tabs {
        let remote = RemoteBuffer::open(window, size_of::<RECT>())?;
        if remote.ask(window, TCM_GETITEMRECT, index)? == 0 {
            return None;
        }
        let mut bytes = [0u8; 16];
        remote.read(0, &mut bytes)?;
        let value = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        rect = RECT {
            left: value(0),
            top: value(4),
            right: value(8),
            bottom: value(12),
        };
    } else {
        let answer = send(
            window,
            LB_GETITEMRECT,
            index,
            &mut rect as *mut RECT as isize,
        )?;
        if answer as isize == -1 {
            return None;
        }
    }
    let mut corners = [
        POINT {
            x: rect.left,
            y: rect.top,
        },
        POINT {
            x: rect.right,
            y: rect.bottom,
        },
    ];
    unsafe { MapWindowPoints(Some(window), None, &mut corners) };
    Some(RECT {
        left: corners[0].x,
        top: corners[0].y,
        right: corners[1].x,
        bottom: corners[1].y,
    })
}

pub(crate) fn is_selected(window: HWND, index: usize) -> Option<bool> {
    if kind_of(window)? == Kind::Tabs {
        return send(window, TCM_GETCURSEL, 0, 0).map(|now| now == index);
    }
    send(window, LB_GETSEL, index, 0).map(|state| state as isize > 0)
}

/// Selects item `index`, beside the ones selected already when `beside`, and
/// tells the application as a click on the item does.
pub(crate) fn select(window: HWND, index: usize, beside: bool) -> Result<(), String> {
    let silent = || "The control did not answer".to_string();
    let control = Control::from_window(window.0 as isize).ok_or("The control is gone")?;
    if control.kind == Kind::Tabs {
        // Unlike the message that only moves the selection, this one tells
        // the application, which shows the page.
        return send(window, TCM_SETCURFOCUS, index, 0)
            .map(|_| ())
            .ok_or_else(silent);
    }
    let style = unsafe { GetWindowLongPtrW(window, GWL_STYLE) } as i32;
    if style & LBS_SEVERAL != 0 {
        if !beside {
            send(window, LB_SETSEL, 0, -1).ok_or_else(silent)?;
        }
        send(window, LB_SETSEL, 1, index as isize).ok_or_else(silent)?;
    } else {
        send(window, LB_SETCURSEL, index, 0).ok_or_else(silent)?;
    }
    control.notify_list_selection()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, MSG, SendMessageW, WINDOW_EX_STYLE,
        WINDOW_STYLE, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    /// A list box and a tab control of three items each, on their own thread.
    fn show() -> (isize, isize, isize) {
        use windows::Win32::UI::Controls::{
            ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TCITEMHEADERA_MASK,
            TCITEMW,
        };
        const LB_ADDSTRING: u32 = 0x0180;
        const TCM_INSERTITEMW: u32 = 0x133E;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_TAB_CLASSES,
            });
            let create = |class: PCWSTR, title, style, parent, y| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    title,
                    style,
                    if parent == HWND::default() { 300 } else { 10 },
                    y,
                    400,
                    if parent == HWND::default() { 400 } else { 150 },
                    (parent != HWND::default()).then_some(parent),
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let top = create(
                w!("Static"),
                w!("Item list test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                HWND::default(),
                300,
            );
            let inside = WS_CHILD | WS_VISIBLE;
            let list = create(w!("ListBox"), w!(""), inside | WINDOW_STYLE(1), top, 10);
            let tabs = create(w!("SysTabControl32"), w!(""), inside, top, 170);
            for name in ["Alpha", "Beta", "Gamma"] {
                let mut wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
                SendMessageW(
                    list,
                    LB_ADDSTRING,
                    None,
                    Some(LPARAM(wide.as_ptr() as isize)),
                );
                let item = TCITEMW {
                    mask: TCITEMHEADERA_MASK(TCIF_TEXT),
                    pszText: windows::core::PWSTR(wide.as_mut_ptr()),
                    ..Default::default()
                };
                SendMessageW(
                    tabs,
                    TCM_INSERTITEMW,
                    Some(WPARAM(99)),
                    Some(LPARAM(&item as *const _ as isize)),
                );
            }
            sender
                .send((list.0 as isize, tabs.0 as isize, top.0 as isize))
                .unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                DispatchMessageW(&message);
            }
        });
        receiver.recv().unwrap()
    }

    #[test]
    fn items_are_read_and_selected_through_messages() {
        let (list, tabs, top) = show();
        for control in [list, tabs] {
            let window = HWND(control as *mut _);
            let names = |items: &[Item]| {
                items
                    .iter()
                    .map(|item| item.text.clone())
                    .collect::<Vec<_>>()
            };
            let items = shown_items(window, 10);
            assert_eq!(names(&items), ["Alpha", "Beta", "Gamma"]);
            assert!(items.iter().all(|item| item.rect.right > item.rect.left));
            select(window, 1, false).unwrap();
            assert_eq!(is_selected(window, 1), Some(true));
            assert_eq!(is_selected(window, 0), Some(false));
        }
        // The controls are destroyed with the thread that owns them.
        let _ = send(HWND(top as *mut _), 0x0010, 0, 0);
    }
}
