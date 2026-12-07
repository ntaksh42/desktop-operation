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
    UIA_EditControlTypeId, UIA_RadioButtonControlTypeId, UIA_TextControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, EnumChildWindows, GW_OWNER, GWL_STYLE, GetClassNameW, GetParent, GetWindow,
    GetWindowLongPtrW, GetWindowRect, IsWindowVisible, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    WM_GETTEXT, WM_GETTEXTLENGTH,
};
use windows::core::BOOL;

use crate::state::SupportedAction;
use crate::uia::{MAX_VALUE_CHARS, RawElement, WINDOW_CONTROL_TYPE};

/// Starts the runtime id of a control read here, which UI Automation never
/// hands out, so a later Snapshot finds it again by its window handle.
const RUNTIME_ID_MARK: i32 = 0x5732_3332; // "W232"

/// How long one control gets to answer a message.
const MESSAGE_TIMEOUT_MS: u32 = 500;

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
const ES_PASSWORD: i32 = 0x20;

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
    let mut result = 0usize;
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            message,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            MESSAGE_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    (answered.0 != 0).then_some(result)
}

/// A control's text, or `None` when it did not answer.
pub(crate) fn window_text(window: HWND) -> Option<String> {
    let length = send(window, WM_GETTEXTLENGTH, 0, 0)?.min(MAX_TEXT_CHARS);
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
    send(window, BM_GETCHECK, 0, 0)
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
    /// Whether the window shows child windows of a kind this cannot read,
    /// which can be controls the application draws itself.
    pub unlisted: bool,
}

/// Reads the visible standard controls of `window`. `None` when it has none
/// and `allow_empty` is false: that says nothing about the window, whose
/// controls may be drawn by the application rather than be windows.
pub(crate) fn walk_window(window: HWND, allow_empty: bool) -> Option<Win32Read> {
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
    let mut unlisted = false;
    for child in children {
        if !unsafe { IsWindowVisible(child) }.as_bool() {
            continue;
        }
        let parent = unsafe { GetParent(child) }.unwrap_or_default();
        // A combo box's own text field belongs to the combo box.
        if parent != window && role_of(&class_name(parent), style(parent)) == Some(Role::ComboBox) {
            continue;
        }
        let style = style(child);
        let Some(role) = role_of(&class_name(child), style) else {
            // A container is read through the controls inside it.
            unlisted |= !has_visible_child(child);
            continue;
        };
        let text = window_text(child).unwrap_or_default();
        let enabled = unsafe { IsWindowEnabled(child) }.as_bool();
        let mut actions = Vec::new();
        let mut states = Vec::new();
        let mut value = String::new();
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
                    states.push("collapsed");
                }
                if !(role == Role::Edit && style & ES_PASSWORD != 0) {
                    value = shorten(&text);
                }
                let pending = pending_label.remove(&(parent.0 as isize));
                let beside = label_beside(
                    rect_of(child),
                    labels
                        .iter()
                        .filter(|(owner, _, _)| *owner == parent.0 as isize)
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
            states,
            native_window: Some(child.0 as isize),
            list_view: None,
        });
    }
    if !has_control && !allow_empty {
        return None;
    }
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
        states: Vec::new(),
        native_window: Some(window.0 as isize),
        list_view: None,
    };
    Some(Win32Read {
        root,
        elements,
        unlisted,
    })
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

/// Whether one of `pids` shows a dialog (see [`is_dialog`]).
pub(crate) fn has_dialog(pids: &[u32], except: &[isize]) -> bool {
    open_dialogs().into_iter().any(|handle| {
        !except.contains(&handle) && pids.contains(&crate::window::process_id(handle))
    })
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
        .map(|window| {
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
            let mut text = Vec::new();
            let mut buttons = Vec::new();
            for child in children {
                if std::time::Instant::now() >= until {
                    break;
                }
                if !unsafe { IsWindowVisible(child) }.as_bool() {
                    continue;
                }
                let Some(label) = window_text(child).map(|label| strip_mnemonic(&label)) else {
                    continue;
                };
                let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
                if label.is_empty() {
                    continue;
                }
                match role_of(&class_name(child), style(child)) {
                    Some(Role::Button) => buttons.push(label),
                    Some(Role::Label) => text.push(label),
                    _ => {}
                }
            }
            Dialog {
                handle: window.0 as isize,
                pid: crate::window::process_id(window.0 as isize),
                title: crate::window::window_title(window),
                text: shorten(&text.join(" ")),
                buttons,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
