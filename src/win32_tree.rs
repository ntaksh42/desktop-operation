//! A window's standard Win32 controls read with their own messages, for when
//! UI Automation cannot read the window.
//!
//! A pattern call that opens a modal dialog does not return until the dialog
//! is answered, and while it is open the application answers no other UI
//! Automation request: the dialog cannot be read, and so cannot be answered,
//! through UI Automation at all. Its controls still answer window messages.

use std::collections::HashMap;

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Accessibility::{
    UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
    UIA_EditControlTypeId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_TextControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, CB_GETDROPPEDSTATE, EnumChildWindows, FindWindowExW, GW_OWNER, GWL_STYLE,
    GetClassNameW, GetParent, GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindowVisible,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETTEXT, WM_GETTEXTLENGTH,
};
use windows::core::BOOL;

use crate::state::SupportedAction;
use crate::uia::{MAX_VALUE_CHARS, RawElement, WINDOW_CONTROL_TYPE};

/// Starts the runtime id of a control read here, which UI Automation never
/// hands out, so a later Snapshot finds it again by its window handle.
const RUNTIME_ID_MARK: i32 = 0x5732_3332; // "W232"

/// Whether a control with this runtime id was read here.
pub(crate) fn read_here(runtime_id: &[i32]) -> bool {
    runtime_id.first() == Some(&RUNTIME_ID_MARK)
}

/// Ends the runtime id of a window's close button, after the window's handle.
const CLOSE_BUTTON: i32 = -1;

/// The window whose close button an element read here is.
pub(crate) fn close_button_of(runtime_id: &[i32], window: isize) -> Option<HWND> {
    (read_here(runtime_id) && runtime_id.get(2) == Some(&CLOSE_BUTTON))
        .then_some(HWND(window as *mut _))
}

/// Ends the runtime id of a document's tab, after the document's handle.
const DOCUMENT_TAB: i32 = -2;

/// The document window whose tab an element read here is.
pub(crate) fn document_of(runtime_id: &[i32], window: isize) -> Option<HWND> {
    (read_here(runtime_id) && runtime_id.get(2) == Some(&DOCUMENT_TAB))
        .then_some(HWND(window as *mut _))
}

/// The document shown in front in the document area `document` is in.
pub(crate) fn active_document(document: HWND) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MDIGETACTIVE;
    let area = unsafe { GetParent(document) }.ok()?;
    send(area, WM_MDIGETACTIVE, 0, 0).map(|active| HWND(active as *mut _))
}

/// Asks the document area to show `document` in front.
pub(crate) fn activate_document(document: HWND) -> Option<()> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MDIACTIVATE;
    let area = unsafe { GetParent(document) }.ok()?;
    send(area, WM_MDIACTIVATE, document.0 as usize, 0).map(|_| ())
}

/// A tab for each document of `window`, when it keeps several in a standard
/// document area (MDI) without showing UI Automation a tab for them. The
/// strip an application draws over such an area is a picture to everyone
/// else, while the area itself tells its documents and switches them.
pub(crate) fn document_tabs(window: HWND, listed: &[RawElement]) -> Vec<RawElement> {
    use windows::Win32::UI::Accessibility::UIA_TabItemControlTypeId;
    use windows::Win32::UI::WindowsAndMessaging::{GW_CHILD, GW_HWNDNEXT};
    unsafe extern "system" fn areas(child: HWND, found: LPARAM) -> BOOL {
        if class_name(child).to_ascii_lowercase().contains("mdiclient")
            && unsafe { IsWindowVisible(child) }.as_bool()
        {
            unsafe { (*(found.0 as *mut Vec<HWND>)).push(child) };
        }
        BOOL(1)
    }
    let mut found: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(areas),
            LPARAM(&mut found as *mut Vec<HWND> as isize),
        );
    }
    let mut tabs = Vec::new();
    for area in found {
        let mut documents = Vec::new();
        let mut next = unsafe { GetWindow(area, GW_CHILD) };
        while let Ok(document) = next
            && !document.0.is_null()
        {
            if unsafe { IsWindowVisible(document) }.as_bool()
                && let Some(title) = window_text(document).filter(|text| !text.trim().is_empty())
            {
                documents.push((document, title));
            }
            next = unsafe { GetWindow(document, GW_HWNDNEXT) };
        }
        if documents.len() < 2 {
            continue;
        }
        // The area lists them front to back, which changes with every switch.
        documents.sort_by_key(|(document, _)| document.0 as isize);
        let active = active_document(documents[0].0);
        let bounds = rect_of(area);
        for (document, title) in documents {
            let has_tab = listed.iter().any(|element| {
                element.control_type == UIA_TabItemControlTypeId.0
                    && !element.name.trim().is_empty()
                    && (title.contains(element.name.trim()) || element.name.contains(&title))
            });
            if has_tab {
                continue;
            }
            let own = rect_of(document);
            let rect = RECT {
                left: own.left.max(bounds.left),
                top: own.top.max(bounds.top),
                right: own.right.min(bounds.right),
                bottom: own.bottom.min(bounds.bottom),
            };
            let rect = if rect.right > rect.left && rect.bottom > rect.top {
                rect
            } else {
                bounds
            };
            tabs.push(RawElement {
                parent_index: None,
                runtime_id: vec![RUNTIME_ID_MARK, document.0 as isize as i32, DOCUMENT_TAB],
                supported_actions: vec![SupportedAction::SelectionItem],
                control_type: UIA_TabItemControlTypeId.0,
                name: title,
                automation_id: String::new(),
                rect,
                is_enabled: unsafe { IsWindowEnabled(document) }.as_bool(),
                is_offscreen: false,
                has_keyboard_focus: false,
                is_modal: false,
                clickable_point: None,
                is_scrollable: false,
                scroll_position: Default::default(),
                value: String::new(),
                placeholder: String::new(),
                states: if active == Some(document) {
                    vec!["selected"]
                } else {
                    Vec::new()
                },
                native_window: Some(document.0 as isize),
                list_view: None,
            });
        }
    }
    tabs
}

/// The close button in `window`'s title bar, as Active Accessibility's own
/// reading of the title bar gives it, when the window has one that can be
/// used. A dialog that has no cancel button is often closed only there.
fn close_button(window: HWND) -> Option<RawElement> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
    use windows::Win32::UI::WindowsAndMessaging::{OBJID_TITLEBAR, WS_SYSMENU};
    use windows::core::Interface;
    /// The close button among the title bar's parts.
    const CLOSE: i32 = 5;
    const STATE_SYSTEM_UNAVAILABLE: i32 = 0x1;
    const STATE_SYSTEM_INVISIBLE: i32 = 0x8000;
    if style(window) & WS_SYSMENU.0 as i32 == 0 {
        return None;
    }
    let (name, rect) = unsafe {
        // Already set up on this thread, either way is fine.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut raw = std::ptr::null_mut();
        AccessibleObjectFromWindow(window, OBJID_TITLEBAR.0 as u32, &IAccessible::IID, &mut raw)
            .ok()?;
        if raw.is_null() {
            return None;
        }
        let title_bar = IAccessible::from_raw(raw);
        let close = VARIANT::from(CLOSE);
        let state = i32::try_from(&title_bar.get_accState(&close).ok()?).unwrap_or(0);
        if state & (STATE_SYSTEM_UNAVAILABLE | STATE_SYSTEM_INVISIBLE) != 0 {
            return None;
        }
        let name = title_bar.get_accName(&close).ok()?.to_string();
        let (mut left, mut top, mut width, mut height) = (0, 0, 0, 0);
        title_bar
            .accLocation(&mut left, &mut top, &mut width, &mut height, &close)
            .ok()?;
        let rect = RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        (name.trim().to_string(), rect)
    };
    if name.is_empty() || rect.right <= rect.left {
        return None;
    }
    Some(RawElement {
        parent_index: None,
        runtime_id: vec![RUNTIME_ID_MARK, window.0 as isize as i32, CLOSE_BUTTON],
        supported_actions: vec![SupportedAction::Invoke],
        control_type: UIA_ButtonControlTypeId.0,
        name,
        automation_id: String::new(),
        rect,
        is_enabled: unsafe { IsWindowEnabled(window) }.as_bool(),
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        value: String::new(),
        placeholder: String::new(),
        states: Vec::new(),
        native_window: Some(window.0 as isize),
        list_view: None,
    })
}

/// State of a grid's row whose place the grid does not tell: the bounds it has
/// are the whole grid's.
pub(crate) const ROW_UNPLACED: &str = "row position unknown";
/// State of a grid's row that is scrolled out of view. Its bounds are the
/// whole grid's.
pub(crate) const ROW_NOT_IN_VIEW: &str = "not in view";

/// Where each row of a grid at `grid` is, from what the grid tells of it. A
/// place is taken only when it is a part of the grid no other row claims.
fn row_places(grid: RECT, told: Vec<Option<RECT>>) -> Vec<(RECT, Vec<&'static str>)> {
    let area = |rect: &RECT| {
        i64::from(rect.right - rect.left).max(0) * i64::from(rect.bottom - rect.top).max(0)
    };
    let twice = |rect: &RECT| told.iter().flatten().filter(|other| *other == rect).count() > 1;
    told.iter()
        .map(|rect| match rect {
            Some(rect) if area(rect) > 0 && area(rect) < area(&grid) && !twice(rect) => {
                let seen = RECT {
                    left: rect.left.max(grid.left),
                    top: rect.top.max(grid.top),
                    right: rect.right.min(grid.right),
                    bottom: rect.bottom.min(grid.bottom),
                };
                if seen.right > seen.left && seen.bottom > seen.top {
                    (seen, Vec::new())
                } else {
                    (grid, vec![ROW_NOT_IN_VIEW])
                }
            }
            _ => (grid, vec![ROW_UNPLACED]),
        })
        .collect()
}

/// How long one control gets to answer a message.
pub(crate) const MESSAGE_TIMEOUT_MS: u32 = 500;

/// Longest text read from one control.
const MAX_TEXT_CHARS: usize = 1024;

const BS_TYPEMASK: i32 = 0x0F;
const BS_CHECKBOX: i32 = 0x02;
const BS_AUTOCHECKBOX: i32 = 0x03;
const BS_RADIOBUTTON: i32 = 0x04;
const BS_3STATE: i32 = 0x05;
const BS_AUTO3STATE: i32 = 0x06;
const BS_GROUPBOX: i32 = 0x07;
const BS_AUTORADIOBUTTON: i32 = 0x09;
const BS_OWNERDRAW: i32 = 0x0B;
const ES_PASSWORD: i32 = 0x20;
const ES_READONLY: i32 = 0x800;

/// What a control is, as far as reading it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Button,
    CheckBox,
    Radio,
    Edit,
    ComboBox,
    Label,
}

fn role_of(class: &str, style: i32) -> Option<Role> {
    class.split('.').find_map(|part| {
        match part.to_ascii_lowercase().as_str() {
            "button" => Some(match style & BS_TYPEMASK {
                BS_CHECKBOX | BS_AUTOCHECKBOX | BS_3STATE | BS_AUTO3STATE => Role::CheckBox,
                BS_RADIOBUTTON | BS_AUTORADIOBUTTON => Role::Radio,
                BS_GROUPBOX => Role::Label,
                _ => Role::Button,
            }),
            "edit" => Some(Role::Edit),
            "combobox" => Some(Role::ComboBox),
            // A picture has no text, and is left out with the other empty labels.
            "static" => Some(Role::Label),
            part if part.starts_with("richedit") => Some(Role::Edit),
            _ => None,
        }
    })
}

/// Removes the `&` that marks a menu-key letter, keeping a doubled one.
fn strip_mnemonic(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn class_name(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    let length = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

fn style(window: HWND) -> i32 {
    unsafe { GetWindowLongPtrW(window, GWL_STYLE) as i32 }
}

pub(crate) fn send(window: HWND, message: u32, wparam: usize, lparam: isize) -> Option<usize> {
    send_with_timeout(window, message, wparam, lparam, MESSAGE_TIMEOUT_MS)
}

pub(crate) fn send_with_timeout(
    window: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    timeout_ms: u32,
) -> Option<usize> {
    let mut result = 0usize;
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            message,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result),
        )
    };
    (answered.0 != 0).then_some(result)
}

/// A control's text, or `None` when it did not answer.
pub(crate) fn full_window_text(window: HWND) -> Option<String> {
    let length = send(window, WM_GETTEXTLENGTH, 0, 0)?;
    if length > 65536 {
        return None;
    }
    let text = read_text(window, length)?;
    (send(window, WM_GETTEXTLENGTH, 0, 0)? == length).then_some(text)
}

pub(crate) fn window_text(window: HWND) -> Option<String> {
    let length = send(window, WM_GETTEXTLENGTH, 0, 0)?.min(MAX_TEXT_CHARS);
    read_text(window, length)
}

fn read_text(window: HWND, length: usize) -> Option<String> {
    let mut buffer = vec![0u16; length + 1];
    let copied = send(
        window,
        WM_GETTEXT,
        buffer.len(),
        buffer.as_mut_ptr() as isize,
    )?;
    Some(String::from_utf16_lossy(&buffer[..copied.min(length)]))
}

/// A check box's or radio button's state: 0 off, 1 on, 2 partly on.
pub(crate) fn check_state(window: HWND) -> Option<usize> {
    if style(window) & BS_TYPEMASK == BS_OWNERDRAW {
        return drawn_button(window).map(|(_, state)| state);
    }
    send(window, BM_GETCHECK, 0, 0)
}

/// What a button its application draws itself is, and its state as
/// `check_state` gives it, as the button tells Active Accessibility. The
/// button's style says only that it is drawn, and a box drawn this way keeps
/// its check mark to itself.
fn drawn_button(window: HWND) -> Option<(Role, usize)> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        AccessibleObjectFromWindow, IAccessible, ROLE_SYSTEM_CHECKBUTTON, ROLE_SYSTEM_RADIOBUTTON,
    };
    use windows::Win32::UI::WindowsAndMessaging::OBJID_CLIENT;
    use windows::core::Interface;
    const STATE_SYSTEM_CHECKED: i32 = 0x10;
    const STATE_SYSTEM_MIXED: i32 = 0x20;
    // A window that stopped answering would hold the calls below.
    send(window, WM_GETTEXTLENGTH, 0, 0)?;
    unsafe {
        // Already set up on this thread, either way is fine.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut raw = std::ptr::null_mut();
        AccessibleObjectFromWindow(window, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut raw)
            .ok()?;
        if raw.is_null() {
            return None;
        }
        let accessible = IAccessible::from_raw(raw);
        let me = VARIANT::from(0i32);
        let role = i32::try_from(&accessible.get_accRole(&me).ok()?).ok()? as u32;
        let state = i32::try_from(&accessible.get_accState(&me).ok()?).unwrap_or(0);
        let checked = if state & STATE_SYSTEM_MIXED != 0 {
            2
        } else {
            usize::from(state & STATE_SYSTEM_CHECKED != 0)
        };
        match role {
            ROLE_SYSTEM_CHECKBUTTON => Some((Role::CheckBox, checked)),
            ROLE_SYSTEM_RADIOBUTTON => Some((Role::Radio, checked)),
            _ => Some((Role::Button, checked)),
        }
    }
}

/// The label on the field's row, ending left of it, nearest first: the way a
/// form puts a field's name.
fn label_beside<'a>(field: RECT, labels: impl Iterator<Item = (RECT, &'a str)>) -> Option<&'a str> {
    // A label may reach a little into the field's box.
    const OVERLAP: i32 = 4;
    labels
        .filter(|(rect, _)| {
            let middle = (rect.top + rect.bottom) / 2;
            middle >= field.top && middle <= field.bottom && rect.right <= field.left + OVERLAP
        })
        .min_by_key(|(rect, _)| field.left - rect.right)
        .map(|(_, text)| text)
}

pub(crate) fn rect_of(window: HWND) -> RECT {
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(window, &mut rect) };
    rect
}

fn shorten(text: &str) -> String {
    text.chars().take(MAX_VALUE_CHARS).collect()
}

/// A window read here.
pub(crate) struct Win32Read {
    pub root: RawElement,
    pub elements: Vec<RawElement>,
    /// Where the window shows child windows of a kind this cannot read, which
    /// can be controls the application draws itself, and their classes.
    pub unlisted: Vec<(RECT, String)>,
    /// Where lists are whose items say less than the list shows, and what is
    /// missing.
    pub partial_lists: Vec<(RECT, String)>,
}

/// Reads the visible standard controls of `window`. `None` when it has none
/// and `allow_empty` is false: that says nothing about the window, whose
/// controls may be drawn by the application rather than be windows.
/// Windows the system draws for a control elsewhere, with nothing of their
/// own to read: the open list of a combo box, whose items the combo box
/// answers for, and the shadow under a menu or list.
const DRAWN_FOR_ANOTHER: [&str; 2] = ["ComboLBox", "SysShadow"];

const EM_GETCUEBANNER: u32 = 0x1502;
const CUE_BANNER_CHARS: usize = 256;

/// Reads the standard Win32 cue banner (placeholder text) from an edit
/// control using a remote buffer. Returns empty when unsupported or blank.
pub(crate) fn cue_banner(edit: HWND) -> String {
    let Some(remote) = crate::remote_buffer::RemoteBuffer::open(edit, CUE_BANNER_CHARS * 2) else {
        return String::new();
    };
    if remote.is_unanswered() {
        return String::new();
    }
    let zeros = [0u8; 4];
    if remote.write(&zeros).is_none() {
        return String::new();
    }
    let answered = remote.ask_wparam(edit, EM_GETCUEBANNER, CUE_BANNER_CHARS as isize);
    if answered.unwrap_or(0) == 0 {
        return String::new();
    }
    let mut bytes = vec![0u8; CUE_BANNER_CHARS * 2];
    if remote.read(0, &mut bytes).is_none() {
        return String::new();
    }
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&unit| unit != 0)
        .collect();
    shorten(&String::from_utf16_lossy(&wide))
}

pub(crate) fn walk_window(window: HWND, allow_empty: bool) -> Option<Win32Read> {
    let allow_empty = allow_empty || DRAWN_FOR_ANOTHER.contains(&class_name(window).as_str());
    let mut children: Vec<HWND> = Vec::new();
    unsafe extern "system" fn collect(child: HWND, list: LPARAM) -> BOOL {
        let list = unsafe { &mut *(list.0 as *mut Vec<HWND>) };
        list.push(child);
        BOOL(1)
    }
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(collect),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        );
    }

    let mut elements: Vec<RawElement> = Vec::new();
    let mut index_of: HashMap<isize, usize> = HashMap::new();
    // The label last seen under each parent, which names the field after it
    // the way UI Automation's own proxy does.
    let mut pending_label: HashMap<isize, String> = HashMap::new();
    // Every visible label with where it is, for a field to take the one
    // beside it rather than the one before it in z-order.
    let labels: Vec<(isize, RECT, String)> = children
        .iter()
        .filter(|&&child| unsafe { IsWindowVisible(child) }.as_bool())
        .filter(|&&child| role_of(&class_name(child), style(child)) == Some(Role::Label))
        .filter_map(|&child| {
            let text = strip_mnemonic(&window_text(child)?);
            let parent = unsafe { GetParent(child) }.unwrap_or_default();
            (!text.trim().is_empty()).then(|| (parent.0 as isize, rect_of(child), text))
        })
        .collect();
    let mut has_control = false;
    let mut unlisted = Vec::new();
    // The open list of a combo box is a window of its own.
    if class_name(window) == "ComboLBox" {
        push_items(window, window, &labels, &mut elements, &mut index_of);
    }
    for child in children {
        if !unsafe { IsWindowVisible(child) }.as_bool() {
            continue;
        }
        let parent = unsafe { GetParent(child) }.unwrap_or_default();
        // A combo box's own text field belongs to the combo box.
        if parent != window && role_of(&class_name(parent), style(parent)) == Some(Role::ComboBox) {
            continue;
        }
        // A list view's header belongs to the list view.
        if crate::list_view::is_list_view(parent) {
            continue;
        }
        if crate::list_view::is_list_view(child) {
            push_list_view(child, parent, &mut elements, &mut index_of);
            has_control = true;
            continue;
        }
        if crate::tree_view::is_tree_view(child) {
            push_tree_view(child, parent, &mut elements, &mut index_of);
            has_control = true;
            continue;
        }
        // A combo box's list, under its box or by itself, is the box's.
        if crate::item_list::kind_of(child).is_some()
            && !class_name(child).eq_ignore_ascii_case("ComboLBox")
        {
            push_items(child, parent, &labels, &mut elements, &mut index_of);
            has_control = true;
            continue;
        }
        let style = style(child);
        let class = class_name(child);
        if class.eq_ignore_ascii_case("XTPGrid") {
            let bounds = rect_of(child);
            let rows = crate::ia2::grid_rows(child);
            if rows.is_none() {
                unlisted.push((bounds, class.clone()));
            }
            let status = match &rows {
                None => "rows unavailable; inspect Screenshot",
                Some(r) if r.is_empty() => "no rows reported",
                Some(_) => "rows in column order",
            };
            let caption = format!(
                "Grid ({status}) screen bounds [{},{},{},{}]",
                bounds.left, bounds.top, bounds.right, bounds.bottom
            );
            let rows = rows.unwrap_or_default();
            let places = row_places(bounds, rows.iter().map(|(_, rect)| *rect).collect());
            let caption = (caption, (bounds, Vec::new()));
            for (index, (name, (rect, states))) in std::iter::once(caption)
                .chain(rows.into_iter().map(|(name, _)| name).zip(places))
                .enumerate()
            {
                elements.push(RawElement {
                    parent_index: index_of.get(&(parent.0 as isize)).copied(),
                    runtime_id: vec![RUNTIME_ID_MARK, child.0 as isize as i32, index as i32],
                    supported_actions: Vec::new(),
                    control_type: UIA_TextControlTypeId.0,
                    name,
                    automation_id: String::new(),
                    rect,
                    is_enabled: true,
                    is_offscreen: false,
                    has_keyboard_focus: false,
                    is_modal: false,
                    clickable_point: None,
                    is_scrollable: false,
                    scroll_position: Default::default(),
                    value: String::new(),
                    placeholder: String::new(),
                    states,
                    native_window: None,
                    list_view: None,
                });
            }
            has_control = true;
            continue;
        }
        if is_slider(&class) {
            elements.push(slider(
                child,
                index_of.get(&(parent.0 as isize)).copied(),
                {
                    let labels = labels
                        .iter()
                        .filter(|(owner, _, _)| *owner == parent.0 as isize)
                        .map(|(_, rect, text)| (*rect, text.as_str()));
                    label_beside(rect_of(child), labels)
                        .unwrap_or_default()
                        .to_string()
                },
            ));
            has_control = true;
            continue;
        }
        let Some(mut role) = role_of(&class, style) else {
            // A container is read through the controls inside it.
            let rect = rect_of(child);
            // The buttons that step a number field's value, which is listed.
            let steps_a_field = class.eq_ignore_ascii_case("msctls_updown32");
            if !has_visible_child(child)
                && !steps_a_field
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                unlisted.push((rect, class));
            }
            continue;
        };
        if role == Role::Button && style & BS_TYPEMASK == BS_OWNERDRAW {
            role = drawn_button(child).map_or(role, |(drawn, _)| drawn);
        }
        let text = window_text(child).unwrap_or_default();
        let enabled = unsafe { IsWindowEnabled(child) }.as_bool();
        let mut actions = Vec::new();
        let mut states = Vec::new();
        let mut value = String::new();
        let mut placeholder = String::new();
        let (control_type, name) = match role {
            Role::Label => {
                let label = strip_mnemonic(&text);
                if label.trim().is_empty() {
                    continue;
                }
                pending_label.insert(parent.0 as isize, label.clone());
                (UIA_TextControlTypeId.0, label)
            }
            Role::Button => {
                actions.push(SupportedAction::Invoke);
                (UIA_ButtonControlTypeId.0, strip_mnemonic(&text))
            }
            Role::CheckBox => {
                actions.push(SupportedAction::Toggle);
                states.push(match check_state(child) {
                    Some(1) => "checked",
                    Some(2) => "partly checked",
                    _ => "unchecked",
                });
                (UIA_CheckBoxControlTypeId.0, strip_mnemonic(&text))
            }
            Role::Radio => {
                actions.push(SupportedAction::SelectionItem);
                if check_state(child) == Some(1) {
                    states.push("selected");
                }
                (UIA_RadioButtonControlTypeId.0, strip_mnemonic(&text))
            }
            Role::Edit | Role::ComboBox => {
                if role == Role::ComboBox {
                    actions.push(SupportedAction::ExpandCollapse);
                    states.push(match send(child, CB_GETDROPPEDSTATE, 0, 0) {
                        Some(0) | None => "collapsed",
                        Some(_) => "expanded",
                    });
                }
                if !(role == Role::Edit && style & ES_PASSWORD != 0) {
                    // An extended combo box keeps its text in the field
                    // inside its list, which is not listed on its own.
                    let text = if role == Role::ComboBox && text.is_empty() {
                        edit_inside(child).and_then(window_text).unwrap_or_default()
                    } else {
                        text.clone()
                    };
                    value = shorten(&text);
                    if role == Role::Edit && value.is_empty() {
                        placeholder = cue_banner(child);
                    }
                }
                if role == Role::Edit && style & ES_READONLY != 0 {
                    states.push("read-only");
                }
                // The list of an extended combo box sits inside it, and the
                // label beside the box belongs to the form around it.
                let form = if class_name(parent) == "ComboBoxEx32" {
                    unsafe { GetParent(parent) }.unwrap_or(parent)
                } else {
                    parent
                };
                let pending = pending_label.remove(&(form.0 as isize));
                let beside = label_beside(
                    rect_of(child),
                    labels
                        .iter()
                        .filter(|(owner, _, _)| *owner == form.0 as isize)
                        .map(|(_, rect, text)| (*rect, text.as_str())),
                );
                let label = beside.map(str::to_string).or(pending).unwrap_or_default();
                let control_type = if role == Role::Edit {
                    UIA_EditControlTypeId.0
                } else {
                    UIA_ComboBoxControlTypeId.0
                };
                (control_type, label)
            }
        };
        if role != Role::Label {
            has_control = true;
        }
        let rect = rect_of(child);
        index_of.insert(child.0 as isize, elements.len());
        elements.push(RawElement {
            parent_index: index_of.get(&(parent.0 as isize)).copied(),
            runtime_id: vec![RUNTIME_ID_MARK, child.0 as isize as i32],
            supported_actions: actions,
            control_type,
            name,
            automation_id: String::new(),
            rect,
            is_enabled: enabled,
            is_offscreen: false,
            has_keyboard_focus: false,
            is_modal: false,
            clickable_point: None,
            is_scrollable: false,
            scroll_position: Default::default(),
            value,
            placeholder,
            states,
            native_window: Some(child.0 as isize),
            list_view: None,
        });
    }
    if !has_control && !allow_empty {
        return None;
    }
    elements.extend(close_button(window));
    let root = RawElement {
        parent_index: None,
        runtime_id: vec![RUNTIME_ID_MARK, window.0 as isize as i32],
        supported_actions: Vec::new(),
        control_type: WINDOW_CONTROL_TYPE,
        name: window_text(window).unwrap_or_default(),
        automation_id: String::new(),
        rect: rect_of(window),
        is_enabled: unsafe { IsWindowEnabled(window) }.as_bool(),
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        value: String::new(),
        placeholder: String::new(),
        states: Vec::new(),
        native_window: Some(window.0 as isize),
        list_view: None,
    };
    let partial_lists = elements
        .iter()
        .filter(|element| element.control_type == UIA_ListControlTypeId.0)
        .filter_map(|element| {
            let list = HWND(element.native_window? as *mut _);
            Some((element.rect, crate::item_list::left_out(list)?))
        })
        .collect();
    Some(Win32Read {
        root,
        elements,
        unlisted,
        partial_lists,
    })
}

/// Whether a window of this class is a slider (a trackbar).
fn is_slider(class: &str) -> bool {
    class
        .split('.')
        .any(|part| part.eq_ignore_ascii_case("msctls_trackbar32"))
}

/// The visible slider whose box is `rect` in `window`.
fn slider_at(window: HWND, rect: RECT) -> Option<HWND> {
    struct Search {
        rect: RECT,
        found: Option<HWND>,
    }
    unsafe extern "system" fn look(child: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        if rect_of(child) == search.rect
            && is_slider(&class_name(child))
            && unsafe { IsWindowVisible(child) }.as_bool()
        {
            search.found = Some(child);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search { rect, found: None };
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(look),
            LPARAM(&mut search as *mut Search as isize),
        );
    }
    search.found
}

/// Where the slider `window` stands and its ends, as a value. What a position
/// means, such as an amount shown beside it, only the application knows.
fn slider_value(window: HWND) -> Option<String> {
    const TBM_GETPOS: u32 = 0x0400;
    const TBM_GETRANGEMIN: u32 = 0x0401;
    const TBM_GETRANGEMAX: u32 = 0x0402;
    let ask = |message| send(window, message, 0, 0).map(|answer| f64::from(answer as i32));
    Some(crate::uia::format_range(
        ask(TBM_GETPOS)?,
        ask(TBM_GETRANGEMIN),
        ask(TBM_GETRANGEMAX),
    ))
}

/// The slider `window` as an element.
fn slider(window: HWND, parent_index: Option<usize>, name: String) -> RawElement {
    use windows::Win32::UI::Accessibility::UIA_SliderControlTypeId;
    let value = slider_value(window);
    RawElement {
        parent_index,
        runtime_id: vec![RUNTIME_ID_MARK, window.0 as isize as i32],
        supported_actions: Vec::new(),
        control_type: UIA_SliderControlTypeId.0,
        name,
        automation_id: String::new(),
        rect: rect_of(window),
        is_enabled: unsafe { IsWindowEnabled(window) }.as_bool(),
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        states: if value.is_some() {
            Vec::new()
        } else {
            vec!["value unavailable"]
        },
        value: value.unwrap_or_default(),
        placeholder: String::new(),
        native_window: Some(window.0 as isize),
        list_view: None,
    }
}

/// Most rows of one list view listed.
const MAX_LIST_ROWS: usize = 60;

/// Lists the list view `list` and the rows it shows, each named by its first
/// cell with the other cells as its value, the way UI Automation lists them.
fn push_list_view(
    list: HWND,
    parent: HWND,
    elements: &mut Vec<RawElement>,
    index_of: &mut HashMap<isize, usize>,
) {
    let handle = list.0 as isize;
    let enabled = unsafe { IsWindowEnabled(list) }.as_bool();
    let list_index = elements.len();
    index_of.insert(handle, list_index);
    elements.push(RawElement {
        parent_index: index_of.get(&(parent.0 as isize)).copied(),
        runtime_id: vec![RUNTIME_ID_MARK, handle as i32],
        supported_actions: Vec::new(),
        control_type: UIA_ListControlTypeId.0,
        name: String::new(),
        automation_id: String::new(),
        rect: rect_of(list),
        is_enabled: enabled,
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        value: String::new(),
        placeholder: String::new(),
        states: Vec::new(),
        native_window: Some(handle),
        list_view: None,
    });
    for (row, name, rest) in crate::list_view::shown_rows(list, MAX_LIST_ROWS) {
        let Some(rect) = crate::list_view::row_rect(list, row) else {
            continue;
        };
        let mut states = Vec::new();
        if name.is_empty() {
            states.push("name-unavailable");
        }
        if crate::list_view::is_row_selected(list, row) == Some(true) {
            states.push("selected");
        }
        states.extend(crate::list_view::row_check(list, row));
        elements.push(RawElement {
            parent_index: Some(list_index),
            runtime_id: vec![RUNTIME_ID_MARK, handle as i32, row as i32],
            supported_actions: vec![SupportedAction::SelectionItem],
            control_type: UIA_ListItemControlTypeId.0,
            name: shorten(&name),
            automation_id: crate::list_view::row_id(row),
            rect,
            is_enabled: enabled,
            is_offscreen: false,
            has_keyboard_focus: false,
            is_modal: false,
            clickable_point: None,
            is_scrollable: false,
            scroll_position: Default::default(),
            value: shorten(&rest),
            placeholder: String::new(),
            states,
            native_window: Some(handle),
            list_view: Some(handle),
        });
    }
}

/// The item of a list box or the tab an element read here is.
pub(crate) fn listed_item(identity: &crate::state::ElementNode) -> Option<(HWND, usize)> {
    if !read_here(&identity.runtime_id)
        || identity.list_view.is_some()
        || !matches!(identity.control_type.as_str(), "listitem" | "tabitem")
    {
        return None;
    }
    let [_, _, index] = identity.runtime_id.as_slice() else {
        return None;
    };
    Some((
        HWND(identity.native_window? as *mut _),
        usize::try_from(*index).ok()?,
    ))
}

/// Lists a list box or a tab control with the items it shows.
fn push_items(
    control: HWND,
    parent: HWND,
    labels: &[(isize, RECT, String)],
    elements: &mut Vec<RawElement>,
    index_of: &mut HashMap<isize, usize>,
) {
    use windows::Win32::UI::Accessibility::{UIA_TabControlTypeId, UIA_TabItemControlTypeId};
    let handle = control.0 as isize;
    let enabled = unsafe { IsWindowEnabled(control) }.as_bool();
    let is_tabs = crate::item_list::kind_of(control) == Some(crate::native::Kind::Tabs);
    let (kind, item_kind) = if is_tabs {
        (UIA_TabControlTypeId.0, UIA_TabItemControlTypeId.0)
    } else {
        (UIA_ListControlTypeId.0, UIA_ListItemControlTypeId.0)
    };
    let bare = |control_type, name: String, rect, parent_index| RawElement {
        parent_index,
        runtime_id: vec![RUNTIME_ID_MARK, handle as i32],
        supported_actions: Vec::new(),
        control_type,
        name,
        automation_id: String::new(),
        rect,
        is_enabled: enabled,
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        value: String::new(),
        placeholder: String::new(),
        states: Vec::new(),
        native_window: Some(handle),
        list_view: None,
    };
    let own = elements.len();
    index_of.insert(handle, own);
    let name = label_beside(
        rect_of(control),
        labels
            .iter()
            .filter(|(owner, _, _)| !is_tabs && *owner == parent.0 as isize)
            .map(|(_, rect, text)| (*rect, text.as_str())),
    );
    elements.push(bare(
        kind,
        name.unwrap_or_default().to_string(),
        rect_of(control),
        index_of.get(&(parent.0 as isize)).copied(),
    ));
    for item in crate::item_list::shown_items(control, MAX_LIST_ROWS) {
        let mut element = bare(item_kind, shorten(&item.text), item.rect, Some(own));
        element.runtime_id.push(item.index as i32);
        element.supported_actions = vec![SupportedAction::SelectionItem];
        if item.selected {
            element.states.push("selected");
        }
        element.states.extend(item.check);
        elements.push(element);
    }
}

/// Adds what a standard control of `window` holds but UI Automation did not
/// tell: the items of a tree view it lists as an empty one, the number in a
/// field with up and down buttons, and where a slider stands in its range. A
/// toolkit that answers for its controls itself can leave these out, while the
/// control still knows them. With `part`, only what is inside that area.
pub(crate) fn complete_controls(window: HWND, part: Option<RECT>, elements: &mut Vec<RawElement>) {
    use windows::Win32::UI::Accessibility::{UIA_SliderControlTypeId, UIA_SpinnerControlTypeId};
    unsafe extern "system" fn collect(child: HWND, list: LPARAM) -> BOOL {
        if crate::tree_view::is_tree_view(child) && unsafe { IsWindowVisible(child) }.as_bool() {
            unsafe { (*(list.0 as *mut Vec<HWND>)).push(child) };
        }
        BOOL(1)
    }
    let mut trees: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(collect),
            LPARAM(&mut trees as *mut Vec<HWND> as isize),
        );
    }
    for tree in trees {
        let area = rect_of(tree);
        if part.is_some_and(|part| !holds(&part, &area)) {
            continue;
        }
        let listed = elements.iter().any(|element| {
            element.control_type == UIA_TreeItemControlTypeId.0 && holds(&area, &element.rect)
        });
        if !listed {
            push_tree_view(tree, window, elements, &mut HashMap::new());
        }
    }
    // Without the ends of its range, a slider's value can be a percentage
    // where the control itself counts otherwise.
    for element in elements.iter_mut().filter(|element| {
        element.control_type == UIA_SliderControlTypeId.0 && !element.value.contains('(')
    }) {
        if let Some(value) = slider_at(window, element.rect).and_then(slider_value) {
            element.value = value;
        }
    }
    for element in elements.iter_mut().filter(|element| {
        element.control_type == UIA_SpinnerControlTypeId.0 && element.value.is_empty()
    }) {
        if let Some(text) = number_field(window, element.rect).and_then(window_text) {
            element.value = shorten(&text);
        }
    }
}

/// Whether the middle of `inner` is in `outer`.
fn holds(outer: &RECT, inner: &RECT) -> bool {
    let (x, y) = (
        inner.left.midpoint(inner.right),
        inner.top.midpoint(inner.bottom),
    );
    (outer.left..outer.right).contains(&x) && (outer.top..outer.bottom).contains(&y)
}

/// The text field inside `rect` of `window`, the box of a control made of a
/// field and buttons.
pub(crate) fn number_field(window: HWND, rect: RECT) -> Option<HWND> {
    struct Search {
        rect: RECT,
        found: Option<HWND>,
    }
    unsafe extern "system" fn look(child: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        let own = rect_of(child);
        let inside = own.left >= search.rect.left
            && own.top >= search.rect.top
            && own.right <= search.rect.right
            && own.bottom <= search.rect.bottom;
        if inside
            && role_of(&class_name(child), style(child)) == Some(Role::Edit)
            && style(child) & ES_PASSWORD == 0
            && unsafe { IsWindowVisible(child) }.as_bool()
        {
            search.found = Some(child);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search { rect, found: None };
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(look),
            LPARAM(&mut search as *mut Search as isize),
        );
    }
    search.found
}

/// Most items of one tree view listed.
const MAX_TREE_ITEMS: usize = 200;

/// Lists the tree view `tree` and the items it shows, each under the item it
/// is under.
fn push_tree_view(
    tree: HWND,
    parent: HWND,
    elements: &mut Vec<RawElement>,
    index_of: &mut HashMap<isize, usize>,
) {
    let handle = tree.0 as isize;
    let enabled = unsafe { IsWindowEnabled(tree) }.as_bool();
    let tree_index = elements.len();
    index_of.insert(handle, tree_index);
    let bare = |control_type, name: String, rect, parent_index| RawElement {
        parent_index,
        runtime_id: vec![RUNTIME_ID_MARK, handle as i32],
        supported_actions: Vec::new(),
        control_type,
        name,
        automation_id: String::new(),
        rect,
        is_enabled: enabled,
        is_offscreen: false,
        has_keyboard_focus: false,
        is_modal: false,
        clickable_point: None,
        is_scrollable: false,
        scroll_position: Default::default(),
        value: String::new(),
        placeholder: String::new(),
        states: Vec::new(),
        native_window: Some(handle),
        list_view: None,
    };
    elements.push(bare(
        UIA_TreeControlTypeId.0,
        String::new(),
        rect_of(tree),
        index_of.get(&(parent.0 as isize)).copied(),
    ));
    let items = crate::tree_view::shown_items(tree, MAX_TREE_ITEMS);
    let first = elements.len();
    for item in &items {
        let mut actions = vec![SupportedAction::SelectionItem];
        let mut states = Vec::new();
        if item.selected {
            states.push("selected");
        }
        if item.has_children {
            actions.push(SupportedAction::ExpandCollapse);
            states.push(if item.expanded {
                "expanded"
            } else {
                "collapsed"
            });
        }
        let mut element = bare(
            UIA_TreeItemControlTypeId.0,
            shorten(&item.text),
            item.rect.unwrap_or_else(|| rect_of(tree)),
            Some(item.parent.map_or(tree_index, |parent| first + parent)),
        );
        element.runtime_id = crate::tree_view::runtime_id(RUNTIME_ID_MARK, tree, item.handle);
        element.supported_actions = actions;
        if item.rect.is_none() {
            // Keep scrolled-out items addressable so InvokeElement can scroll
            // them into view, without exposing misleading coordinates.
            states.push(ROW_NOT_IN_VIEW);
        }
        element.states = states;
        element.is_offscreen = false;
        elements.push(element);
    }
}

/// The edit control directly inside `window`, if it has one.
fn edit_inside(window: HWND) -> Option<HWND> {
    let class: Vec<u16> = "Edit\0".encode_utf16().collect();
    unsafe {
        FindWindowExW(
            Some(window),
            None,
            windows::core::PCWSTR(class.as_ptr()),
            windows::core::PCWSTR::null(),
        )
    }
    .ok()
    .filter(|edit| !edit.0.is_null())
}

fn has_visible_child(window: HWND) -> bool {
    unsafe extern "system" fn visible(child: HWND, found: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(child) }.as_bool() {
            unsafe { *(found.0 as *mut bool) = true };
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(visible),
            LPARAM(&mut found as *mut bool as isize),
        );
    }
    found
}

/// Whether `window` is a dialog an application waits on: a standard dialog
/// box (`#32770`), or a window of its own class that its application shows
/// modally, disabling the window it belongs to, as WinForms and MFC do.
/// Only window classes and states are read, which sends no message to the
/// application.
pub(crate) fn is_dialog(window: HWND) -> bool {
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return false;
    }
    if class_name(window) == "#32770" {
        return true;
    }
    let Ok(owner) = (unsafe { GetWindow(window, GW_OWNER) }) else {
        return false;
    };
    let pid = |window: HWND| crate::window::process_id(window.0 as isize);
    !owner.0.is_null()
        && pid(owner) == pid(window)
        && unsafe { IsWindowEnabled(window) }.as_bool()
        && !unsafe { IsWindowEnabled(owner) }.as_bool()
}

/// Whether one of `pids` shows a dialog (see [`is_dialog`]), one that only
/// shows progress not counted when `progress_is_fine`.
pub(crate) fn has_dialog(pids: &[u32], except: &[isize], progress_is_fine: bool) -> bool {
    open_dialogs().into_iter().any(|handle| {
        if except.contains(&handle) || !pids.contains(&crate::window::process_id(handle)) {
            return false;
        }
        if !progress_is_fine {
            return true;
        }
        let title = crate::window::window_title(HWND(handle as *mut core::ffi::c_void));
        if is_progress_title(&title) {
            return false;
        }
        // A dialog with a progress bar, no buttons, or only a non-OK button
        // (such as Cancel) may be showing progress rather than asking.
        dialog_at(handle).is_none_or(|dialog| dialog.asks() || dialog.unread)
    })
}

/// Whether a dialog with this title tells that work is under way, rather than
/// asks something.
pub(crate) fn is_progress_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    let lower = lower.trim_end_matches(['.', '…']).trim_end();
    [
        "処理中",
        "適用中",
        "保存中",
        "読み込み中",
        "書き込み中",
        "processing",
        "applying changes",
        "saving",
        "loading",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

/// The dialogs on the desktop (see [`is_dialog`]).
pub(crate) fn open_dialogs() -> Vec<isize> {
    crate::window::all_top_level()
        .into_iter()
        .filter(|&handle| is_dialog(HWND(handle as *mut core::ffi::c_void)))
        .collect()
}

/// A dialog on screen, read with window messages.
pub(crate) struct Dialog {
    pub handle: isize,
    pub pid: u32,
    pub title: String,
    /// Its static text, lines joined with spaces.
    pub text: String,
    pub buttons: Vec<String>,
    /// Whether each entry in `buttons` is currently enabled (parallel to `buttons`).
    pub button_enabled: Vec<bool>,
    /// Its check boxes and radio buttons, each with its role and state.
    pub choices: Vec<String>,
    /// Whether it shows a progress bar.
    pub progress: bool,
    /// Whether a part of it did not answer, so that it may say more.
    pub unread: bool,
}

impl Dialog {
    /// Formats button labels for display, marking disabled ones with `[disabled]`.
    pub fn formatted_buttons(&self) -> Vec<String> {
        self.buttons
            .iter()
            .enumerate()
            .map(|(index, button)| {
                if self.button_enabled.get(index).copied().unwrap_or(true) {
                    format!("{button:?}")
                } else {
                    format!("{button:?} [disabled]")
                }
            })
            .collect()
    }

    /// Whether it asks something that only an answer takes away, rather than
    /// shows how far some work is: it offers a choice, or only to be
    /// acknowledged.
    pub fn asks(&self) -> bool {
        !self.progress
            && !is_progress_title(&self.title)
            && match self.buttons.as_slice() {
                [] => false,
                [button] => button.trim().eq_ignore_ascii_case("ok"),
                _ => true,
            }
    }
}

/// Reads `handle` when it is a dialog (see [`is_dialog`]).
pub(crate) fn dialog_at(handle: isize) -> Option<Dialog> {
    let window = HWND(handle as *mut _);
    is_dialog(window).then(|| {
        read_dialog(
            window,
            std::time::Instant::now() + std::time::Duration::from_millis(300),
        )
    })
}

/// The dialogs on the desktop (see [`is_dialog`]), such as the message boxes
/// that applications wait on. Reading their text sends each
/// control a message that a busy application answers only after a timeout,
/// so past `budget` the rest are listed without their text.
pub(crate) fn dialogs(budget: std::time::Duration) -> Vec<Dialog> {
    let until = std::time::Instant::now() + budget;
    crate::window::all_top_level()
        .into_iter()
        .map(|handle| HWND(handle as *mut core::ffi::c_void))
        .filter(|&window| is_dialog(window))
        .map(|window| read_dialog(window, until))
        .collect()
}

fn read_dialog(window: HWND, until: std::time::Instant) -> Dialog {
    let mut children: Vec<HWND> = Vec::new();
    unsafe extern "system" fn collect(child: HWND, list: LPARAM) -> BOOL {
        let list = unsafe { &mut *(list.0 as *mut Vec<HWND>) };
        list.push(child);
        BOOL(1)
    }
    unsafe {
        let _ = EnumChildWindows(
            Some(window),
            Some(collect),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        );
    }
    let mut labels: Vec<(Option<RECT>, String)> = Vec::new();
    let mut fields: Vec<(Option<RECT>, String)> = Vec::new();
    let mut buttons = Vec::new();
    let mut button_enabled = Vec::new();
    let mut choices = Vec::new();
    let mut progress = false;
    let mut unread = false;
    for child in children {
        if std::time::Instant::now() >= until {
            unread = true;
            break;
        }
        if !unsafe { IsWindowVisible(child) }.as_bool() {
            continue;
        }
        let class = class_name(child);
        progress |= class.to_ascii_lowercase().contains("msctls_progress32");
        let child_style = style(child);
        let mut role = role_of(&class, child_style);
        if role == Some(Role::Button) && child_style & BS_TYPEMASK == BS_OWNERDRAW {
            role = drawn_button(child).map_or(role, |(drawn, _)| Some(drawn));
        }
        // Never read text from password fields.
        if role == Some(Role::Edit) && child_style & ES_PASSWORD != 0 {
            continue;
        }
        let Some(label) = window_text(child).map(|label| {
            if role == Some(Role::Edit) {
                label
            } else {
                strip_mnemonic(&label)
            }
        }) else {
            unread = true;
            continue;
        };
        let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
        if label.is_empty() {
            continue;
        }
        match role {
            Some(Role::Button) => {
                buttons.push(label);
                button_enabled.push(unsafe { IsWindowEnabled(child) }.as_bool());
            }
            Some(Role::Label) => labels.push((window_rect(child), label)),
            Some(Role::Edit) => fields.push((window_rect(child), label)),
            Some(kind @ (Role::CheckBox | Role::Radio)) => {
                let (kind, off, on) = if kind == Role::CheckBox {
                    ("checkbox", "unchecked", "checked")
                } else {
                    ("radiobutton", "not selected", "selected")
                };
                let state = match check_state(child) {
                    Some(0) => off,
                    Some(1) => on,
                    Some(_) => "partly checked",
                    None => "state unknown",
                };
                choices.push(format!("{kind} {label:?} ({state})"));
            }
            _ => {}
        }
    }
    let text = pair_dialog_labels_and_fields(labels, fields);
    Dialog {
        handle: window.0 as isize,
        pid: crate::window::process_id(window.0 as isize),
        title: crate::window::window_title(window),
        text: shorten(&text.join(" ")),
        buttons,
        button_enabled,
        choices,
        progress,
        unread,
    }
}

/// Joins dialog labels with nearby non-password field values on the same row.
fn pair_dialog_labels_and_fields(
    labels: Vec<(Option<RECT>, String)>,
    fields: Vec<(Option<RECT>, String)>,
) -> Vec<String> {
    let mut text: Vec<String> = labels.iter().map(|(_, label)| label.clone()).collect();
    let mut used = vec![false; labels.len()];
    for (field_rect, value) in fields {
        let matched = field_rect.and_then(|field| {
            let field_mid_y = (field.top + field.bottom) / 2;
            labels
                .iter()
                .enumerate()
                .filter(|(i, (rect, _))| {
                    !used[*i]
                        && rect.is_some_and(|label| {
                            let label_mid_y = (label.top + label.bottom) / 2;
                            label.right <= field.left + 8
                                && field.left - label.right <= 200
                                && (label_mid_y - field_mid_y).abs() <= 20
                        })
                })
                .min_by_key(|(_, (rect, _))| {
                    let label = rect.unwrap();
                    let label_mid_y = (label.top + label.bottom) / 2;
                    (
                        (label_mid_y - field_mid_y).abs(),
                        (field.left - label.right).max(0),
                    )
                })
                .map(|(i, _)| i)
        });
        if let Some(index) = matched {
            used[index] = true;
            text[index] = format!("{}: {value}", text[index].trim_end_matches([':', '：']));
        } else {
            text.push(value);
        }
    }
    text
}

fn window_rect(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }
        .ok()
        .map(|_| rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_buttons_marks_only_disabled_buttons() {
        let dialog = Dialog {
            handle: 0,
            pid: 0,
            title: "Entry Check".into(),
            text: String::new(),
            buttons: vec!["OK".into(), "Cancel".into()],
            button_enabled: vec![false, true],
            choices: Vec::new(),
            progress: false,
            unread: false,
        };
        assert_eq!(
            dialog.formatted_buttons(),
            vec!["\"OK\" [disabled]", "\"Cancel\""]
        );
    }

    #[test]
    fn pair_dialog_labels_and_fields_joins_same_row_values() {
        let rect = |left, top, right, bottom| {
            Some(RECT {
                left,
                top,
                right,
                bottom,
            })
        };
        let labels = vec![
            (rect(20, 20, 120, 42), "Total Words".to_string()),
            (rect(20, 52, 120, 74), "Total Steps:".to_string()),
            (rect(20, 90, 200, 112), "Done".to_string()),
        ];
        let fields = vec![
            (rect(130, 18, 250, 42), "42".to_string()),
            (rect(130, 50, 250, 74), "7".to_string()),
        ];
        assert_eq!(
            pair_dialog_labels_and_fields(labels, fields),
            vec!["Total Words: 42", "Total Steps: 7", "Done"]
        );
    }

    #[test]
    fn a_progress_title_says_that_work_is_under_way() {
        for title in ["変更の適用中", "ファイルを保存中...", "Loading…"] {
            assert!(is_progress_title(title), "{title}");
        }
        for title in ["", "Editor", "Loading failed", "保存しますか"] {
            assert!(!is_progress_title(title), "{title}");
        }
    }

    #[test]
    fn a_grid_row_is_placed_only_where_the_grid_tells_its_place() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let grid = rect(0, 0, 100, 60);
        let first = rect(0, 0, 100, 20);
        let last = rect(0, 50, 100, 70);
        let places = row_places(
            grid,
            vec![Some(first), Some(last), Some(rect(0, 80, 100, 100)), None],
        );
        assert_eq!(places[0], (first, vec![]));
        assert_eq!(places[1], (rect(0, 50, 100, 60), vec![]));
        assert_eq!(places[2], (grid, vec![ROW_NOT_IN_VIEW]));
        assert_eq!(places[3], (grid, vec![ROW_UNPLACED]));
        // The same bounds for every row, or the grid's own, place none.
        for told in [first, grid] {
            for (_, states) in row_places(grid, vec![Some(told), Some(told)]) {
                assert_eq!(states, [ROW_UNPLACED]);
            }
        }
    }

    #[test]
    fn a_field_takes_the_label_on_its_row_over_the_one_before_it() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let field = rect(240, 100, 320, 120);
        let labels = [
            (rect(10, 95, 230, 125), "Cycle"),
            (rect(150, 130, 230, 145), "Help"),
            (rect(330, 100, 400, 120), "ms"),
        ];
        assert_eq!(label_beside(field, labels.into_iter()), Some("Cycle"));
        assert_eq!(label_beside(field, labels[1..].iter().copied()), None);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn a_message_box_is_read_with_its_text_and_buttons() {
        use windows::Win32::UI::WindowsAndMessaging::{
            MB_OKCANCEL, MessageBoxW, PostMessageW, WM_CLOSE,
        };
        use windows::core::w;
        let shown = std::thread::spawn(|| unsafe {
            MessageBoxW(
                None,
                w!("Save the changes?"),
                w!("Deadline dialog test"),
                MB_OKCANCEL,
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let dialog = loop {
            if let Some(dialog) = dialogs(std::time::Duration::from_secs(5))
                .into_iter()
                .find(|dialog| dialog.title == "Deadline dialog test")
            {
                break dialog;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the message box was not found"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let read = walk_window(HWND(dialog.handle as *mut core::ffi::c_void), false);
        let close = read
            .iter()
            .flat_map(|read| &read.elements)
            .find(|element| close_button_of(&element.runtime_id, dialog.handle).is_some())
            .map(|element| (element.name.clone(), element.rect));
        unsafe {
            let _ = PostMessageW(
                Some(HWND(dialog.handle as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        shown.join().unwrap();
        assert_eq!(dialog.text, "Save the changes?");
        assert_eq!(dialog.buttons.len(), 2, "{:?}", dialog.buttons);
        assert_eq!(dialog.pid, std::process::id());
        let (name, rect) = close.expect("the title bar's close button is listed");
        assert!(!name.is_empty());
        assert!(rect.right > rect.left && rect.bottom > rect.top);
    }

    #[test]
    fn mnemonics_are_removed_and_doubled_ampersands_kept() {
        assert_eq!(strip_mnemonic("プログラム名(&N)"), "プログラム名(N)");
        assert_eq!(strip_mnemonic("Save && Exit"), "Save & Exit");
        assert_eq!(strip_mnemonic("OK"), "OK");
    }

    #[test]
    fn controls_are_told_apart_by_class_and_style() {
        assert_eq!(role_of("Button", 0x01), Some(Role::Button));
        assert_eq!(role_of("Button", BS_AUTOCHECKBOX), Some(Role::CheckBox));
        assert_eq!(role_of("Button", BS_AUTORADIOBUTTON), Some(Role::Radio));
        assert_eq!(role_of("Button", BS_GROUPBOX), Some(Role::Label));
        assert_eq!(
            role_of("WindowsForms10.BUTTON.app.0.1", 0),
            Some(Role::Button)
        );
        assert_eq!(role_of("Edit", 0), Some(Role::Edit));
        assert_eq!(role_of("ComboBox", 0), Some(Role::ComboBox));
        assert_eq!(role_of("Static", 0), Some(Role::Label));
        assert_eq!(role_of("SysListView32", 0), None);
    }
}
