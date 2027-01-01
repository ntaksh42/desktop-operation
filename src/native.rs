//! Win32 controls driven with their own messages, where UI Automation's route
//! to them is not what a person's input does: it changes a list's selection
//! without telling the application, marks edited text as unmodified, and runs a
//! button's handler inside the call that pressed it.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::SystemServices::MK_LBUTTON;
use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomationElement};
use windows::Win32::UI::Controls::{
    COMBOBOXINFO, EM_GETLIMITTEXT, EM_REPLACESEL, EM_SETLIMITTEXT, EM_SETSEL, GetComboBoxInfo,
    TCM_GETCURSEL, TCM_SETCURFOCUS, TCM_SETCURSEL, TCS_BUTTONS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, CB_FINDSTRINGEXACT, CB_GETCOUNT, CB_GETCURSEL, CB_GETDROPPEDSTATE, CB_GETLBTEXT,
    CB_GETLBTEXTLEN, CB_SETCURSEL, CB_SHOWDROPDOWN, CBN_SELCHANGE, CBN_SELENDOK, CBS_DROPDOWNLIST,
    CBS_HASSTRINGS, CBS_OWNERDRAWFIXED, CBS_OWNERDRAWVARIABLE, ES_MULTILINE, ES_READONLY,
    FindWindowExW, GWL_STYLE, GetClassNameW, GetDlgCtrlID, GetParent, GetWindowLongPtrW, IsWindow,
    IsWindowVisible, LBN_SELCHANGE, LBS_NOTIFY, PostMessageW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_COMMAND,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, ChildWindowFromPointEx, GCL_STYLE,
    GetClassLongPtrW, GetClientRect, GetWindowThreadProcessId, WM_CHAR, WM_CLEAR, WM_CONTEXTMENU,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_SETFOCUS,
};
use windows::core::PCWSTR;

use crate::semantic::{MAYBE_SENT, NOT_SENT, ValueEdit};

/// How long a control gets to answer one message. An application that takes
/// longer is stuck for the caller, who is told so instead of kept waiting.
const MESSAGE_TIMEOUT_MS: u32 = 1_500;

/// The kinds of control this module knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Edit,
    Button,
    ListBox,
    ComboBox,
    Tabs,
}

/// Toolkits that subclass a system control keep its class name as a part of
/// theirs (`WindowsForms10.EDIT.app.0.1`).
fn kind_of_class(class: &str) -> Option<Kind> {
    class.split('.').find_map(|part| {
        let part = part.to_ascii_lowercase();
        match part.as_str() {
            "edit" => Some(Kind::Edit),
            "button" => Some(Kind::Button),
            // A combo box's drop-down list.
            "listbox" | "combolbox" => Some(Kind::ListBox),
            "combobox" => Some(Kind::ComboBox),
            "systabcontrol32" => Some(Kind::Tabs),
            _ if part.starts_with("richedit") => Some(Kind::Edit),
            _ => None,
        }
    })
}

/// A Win32 control behind a UI Automation element.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Control {
    pub kind: Kind,
    window: HWND,
}

/// A field told that it has the focus. See [`Control::withdraw_hint`].
pub(crate) struct WithdrawnHint(Control);

impl Drop for WithdrawnHint {
    fn drop(&mut self) {
        let _ = self.0.send(WM_KILLFOCUS, 0, 0);
    }
}

impl Control {
    pub fn of(element: &IUIAutomationElement) -> Option<Self> {
        let window = unsafe { element.CurrentNativeWindowHandle() }.ok()?;
        let class = unsafe { element.CurrentClassName() }.ok()?.to_string();
        let kind = kind_of_class(&class)?;
        (!window.0.is_null()).then_some(Self { kind, window })
    }

    /// The control `window`, read through its messages by `win32_tree`.
    pub fn from_window(window: isize) -> Option<Self> {
        let window = HWND(window as *mut _);
        let mut buffer = [0u16; 256];
        let length = unsafe { GetClassNameW(window, &mut buffer) };
        let class = String::from_utf16_lossy(&buffer[..length.max(0) as usize]);
        let kind = kind_of_class(&class)?;
        Some(Self { kind, window })
    }

    /// Whether the control still exists and takes input.
    pub fn is_usable(self) -> bool {
        unsafe { IsWindow(Some(self.window)).as_bool() && IsWindowEnabled(self.window).as_bool() }
    }

    /// A check box's or radio button's state: 0 off, 1 on, 2 partly on.
    pub fn check_state(self) -> Result<isize, String> {
        crate::win32_tree::check_state(self.window)
            .map(|state| state as isize)
            .ok_or_else(|| format!("The control did not answer. {NOT_SENT}"))
    }

    /// Whether this is an edit control that hides what it holds.
    pub fn is_password(self) -> bool {
        const ES_PASSWORD: i32 = 0x20;
        self.kind == Kind::Edit && self.style() & ES_PASSWORD != 0
    }

    /// The control's text, or `None` when it did not answer.
    pub fn text(self) -> Option<String> {
        crate::win32_tree::window_text(self.window)
    }

    /// The control's text to its end, however long it is, as far as it can be
    /// read at once.
    pub fn full_text(self) -> Option<String> {
        self.whole_text().or_else(|| self.text())
    }

    /// The control's text to its end, or `None` when not all of it was read.
    pub fn whole_text(self) -> Option<String> {
        crate::win32_tree::full_window_text(self.window)
    }

    /// The list box, combo box or tab control an item belongs to: its parent, or
    /// the one above it for a list inside a combo box.
    pub fn around_item(automation: &IUIAutomation, item: &IUIAutomationElement) -> Option<Self> {
        let walker = unsafe { automation.RawViewWalker() }.ok()?;
        let mut current = item.clone();
        for _ in 0..2 {
            current = unsafe { walker.GetParentElement(&current) }.ok()?;
            if let Some(control) = Self::of(&current) {
                return match control.kind {
                    Kind::ListBox => Some(control.combo_box().unwrap_or(control)),
                    Kind::ComboBox | Kind::Tabs => Some(control),
                    _ => None,
                };
            }
        }
        None
    }

    /// The combo box whose drop-down list this is.
    pub fn combo_box(self) -> Option<Self> {
        if !crate::win32_tree::class_name(self.window).eq_ignore_ascii_case("combolbox") {
            return None;
        }
        let mut info = COMBOBOXINFO {
            cbSize: size_of::<COMBOBOXINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetComboBoxInfo(self.window, &mut info) }.ok()?;
        (!info.hwndCombo.0.is_null()).then_some(Self {
            kind: Kind::ComboBox,
            window: info.hwndCombo,
        })
    }

    /// The text field of a combo box that has one. Text written there goes
    /// through the field's own messages, so the dialog that owns the combo box
    /// hears of it: the file dialogs keep the name to save under from those
    /// and ignore a text set on the combo box itself.
    pub fn combo_field(self) -> Option<Self> {
        if self.kind != Kind::ComboBox {
            return None;
        }
        // The list of an extended combo box (`ComboBoxEx32`, as in the
        // older file dialogs) is a fixed list with the extended box's text
        // field inside it, which the combo box does not report as its own.
        if let Some(field) = self.edit_child() {
            return Some(field);
        }
        if self.is_fixed_list() {
            return None;
        }
        let mut info = COMBOBOXINFO {
            cbSize: size_of::<COMBOBOXINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetComboBoxInfo(self.window, &mut info) }.ok()?;
        (!info.hwndItem.0.is_null() && info.hwndItem != self.window).then_some(Self {
            kind: Kind::Edit,
            window: info.hwndItem,
        })
    }

    /// A visible edit control directly inside this control.
    fn edit_child(self) -> Option<Self> {
        let class: Vec<u16> = "Edit\0".encode_utf16().collect();
        let child = unsafe {
            FindWindowExW(
                Some(self.window),
                None,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
            )
        }
        .ok()?;
        (!child.0.is_null() && unsafe { IsWindowVisible(child) }.as_bool()).then_some(Self {
            kind: Kind::Edit,
            window: child,
        })
    }

    /// Whether this is an edit control that takes no typing.
    pub fn is_read_only(self) -> bool {
        self.kind == Kind::Edit && self.style() & ES_READONLY != 0
    }

    /// Whether this is an edit control of several lines.
    pub fn is_multi_line(self) -> bool {
        self.kind == Kind::Edit && self.style() & ES_MULTILINE != 0
    }

    /// The lowest and highest number the up and down buttons attached to this
    /// edit control (its up-down control) set. A range can be given the wrong
    /// way round, for buttons that count down.
    pub fn number_range(self) -> Option<(i32, i32)> {
        const UDM_GETBUDDY: u32 = 0x046A;
        const UDM_GETRANGE32: u32 = 0x0470;
        let parent = unsafe { GetParent(self.window) }.ok()?;
        let mut after = None;
        // The fields of one form can each have their own.
        for _ in 0..64 {
            let buttons = unsafe {
                FindWindowExW(
                    Some(parent),
                    after,
                    windows::core::w!("msctls_updown32"),
                    PCWSTR::null(),
                )
            }
            .ok()
            .filter(|found| !found.0.is_null())?;
            after = Some(buttons);
            if crate::win32_tree::send(buttons, UDM_GETBUDDY, 0, 0)? as isize
                != self.window.0 as isize
            {
                continue;
            }
            let ends = crate::remote_buffer::RemoteBuffer::open(buttons, 8)?;
            ends.ask(buttons, UDM_GETRANGE32, ends.address() as usize + 4)?;
            let mut read = [0u8; 8];
            ends.read(0, &mut read)?;
            let [high, low] = [0, 4]
                .map(|at| i32::from_le_bytes([read[at], read[at + 1], read[at + 2], read[at + 3]]));
            return Some((low.min(high), low.max(high)));
        }
        None
    }

    fn style(self) -> i32 {
        unsafe { GetWindowLongPtrW(self.window, GWL_STYLE) as i32 }
    }

    fn send(self, message: u32, wparam: usize, lparam: isize) -> Result<isize, String> {
        let mut result = 0usize;
        let answered = unsafe {
            SendMessageTimeoutW(
                self.window,
                message,
                WPARAM(wparam),
                LPARAM(lparam),
                SMTO_ABORTIFHUNG,
                MESSAGE_TIMEOUT_MS,
                Some(&mut result),
            )
        };
        if answered.0 == 0 {
            Err(format!("The control did not answer. {MAYBE_SENT}"))
        } else {
            Ok(result as isize)
        }
    }

    /// Tells the application what the control would tell it after a person's
    /// input. Posted, because the handler may open a dialog and not return.
    fn notify(self, code: u32) -> Result<(), String> {
        let parent = unsafe { GetParent(self.window) }
            .map_err(|error| format!("The control has no parent: {error}. {MAYBE_SENT}"))?;
        let id = unsafe { GetDlgCtrlID(self.window) } as usize & 0xFFFF;
        let wparam = WPARAM((code as usize) << 16 | id);
        unsafe {
            PostMessageW(
                Some(parent),
                WM_COMMAND,
                wparam,
                LPARAM(self.window.0 as isize),
            )
        }
        .map_err(|error| format!("The application was not told: {error}. {MAYBE_SENT}"))
    }

    /// Clicks a button. Returns before the click is handled.
    pub fn click(self) -> Result<(), String> {
        unsafe { PostMessageW(Some(self.window), BM_CLICK, WPARAM(0), LPARAM(0)) }
            .map_err(|error| format!("The click was refused: {}. {NOT_SENT}", error.message()))
    }

    /// Makes a field that shows its hint as ordinary text take it back, as it
    /// does when it gets the focus. The application takes what such a field
    /// holds for the hint until then, and ignores text written over it.
    ///
    /// The field is only told that it has the focus, which stays where it is:
    /// the person may be typing elsewhere. `None` when there was no hint, or
    /// the field has the focus. The field is told it lost the focus when the
    /// returned guard is dropped.
    pub fn withdraw_hint(self) -> Option<WithdrawnHint> {
        // A multi-line field holds a document, whose text is no hint.
        if self.kind != Kind::Edit
            || self.style() & ES_MULTILINE != 0
            || thread_focus(self.window) == Some(self.window)
        {
            return None;
        }
        let shown = self.text().filter(|text| !text.is_empty())?;
        let told = WithdrawnHint(self);
        self.send(WM_SETFOCUS, 0, 0).ok()?;
        (self.text()? != shown).then_some(told)
    }

    /// Edits an edit control's text the way typing does.
    ///
    /// `ValuePattern.SetValue` on these is `WM_SETTEXT`, which clears the
    /// modified flag: the application then closes the document without offering
    /// to save it. Replacing the selection marks the text modified, notifies
    /// the application, respects the field's length limit and can be undone.
    ///
    /// Says whether the text was given one character at a time, to a field that
    /// fits each into a pattern (see [`Self::keeps_own_text`]).
    pub fn edit_text(self, text: &str, edit: ValueEdit) -> Result<bool, String> {
        if self.keeps_own_text() {
            self.type_characters(text, edit)?;
            return Ok(true);
        }
        let text = if self.style() & ES_MULTILINE != 0 {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text.to_string()
        };
        let text = wide(&text);
        let (start, end) = match edit {
            ValueEdit::Replace => (0, -1),
            // Past the end, which the control clamps to the end.
            ValueEdit::Append => (i32::MAX as usize, i32::MAX as isize),
            ValueEdit::Prepend => (0, 0),
        };
        self.send(EM_SETSEL, start, end)?;
        self.send(EM_REPLACESEL, 1, text.as_ptr() as isize)?;
        Ok(false)
    }

    /// Whether the application keeps what this field holds itself and only
    /// shows it in the edit control, as a field for a phone number or a postal
    /// code does that fits each character typed into a pattern. Text put into
    /// the control is then shown and read back, but the application never has
    /// it.
    ///
    /// Such a field takes no length limit from outside, since its pattern sets
    /// the length. Any other edit control does; its own limit is put back.
    fn keeps_own_text(self) -> bool {
        if self.kind != Kind::Edit || self.style() & ES_MULTILINE != 0 {
            return false;
        }
        let limit = || self.send(EM_GETLIMITTEXT, 0, 0);
        let Ok(before) = limit() else { return false };
        // A limit of 0 stands for the longest possible.
        if before <= 1 || self.send(EM_SETLIMITTEXT, before as usize - 1, 0).is_err() {
            return false;
        }
        let ignored = limit().is_ok_and(|now| now == before);
        if !ignored {
            let _ = self.send(EM_SETLIMITTEXT, before as usize, 0);
        }
        ignored
    }

    /// Gives the field `text` as typing does, one character after the other.
    fn type_characters(self, text: &str, edit: ValueEdit) -> Result<(), String> {
        let caret = match edit {
            ValueEdit::Replace => {
                self.send(EM_SETSEL, 0, -1)?;
                self.send(WM_CLEAR, 0, 0)?;
                0
            }
            ValueEdit::Prepend => 0,
            // The places left to fill in come after the last one filled.
            ValueEdit::Append => after_last_entry(&self.text().unwrap_or_default()),
        };
        self.send(EM_SETSEL, caret, caret as isize)?;
        for unit in text.encode_utf16().filter(|unit| *unit >= 0x20) {
            self.send(WM_CHAR, unit as usize, 1)?;
        }
        Ok(())
    }

    /// Reports a list box's new selection to the application.
    pub fn notify_list_selection(self) -> Result<(), String> {
        if self.style() & LBS_NOTIFY == 0 {
            return Ok(());
        }
        self.notify(LBN_SELCHANGE)
    }

    /// The selected tab of a tab control, when selecting one needs
    /// [`Self::switch_tab`].
    pub fn current_tab(self) -> Option<isize> {
        (self.kind == Kind::Tabs && self.style() as u32 & TCS_BUTTONS == 0)
            .then(|| self.send(TCM_GETCURSEL, 0, 0).ok())
            .flatten()
    }

    /// Turns a tab selected without the application knowing into one it is told
    /// about. The message that tells it does nothing for a tab that is selected
    /// already, so the tab from before comes first.
    pub fn switch_tab(self, before: isize) -> Result<(), String> {
        let now = self.send(TCM_GETCURSEL, 0, 0)?;
        if now >= 0 && now != before {
            self.send(TCM_SETCURSEL, before as usize, 0)?;
            self.send(TCM_SETCURFOCUS, now as usize, 0)?;
        }
        Ok(())
    }

    /// Whether this is a combo box that knows its items by their text.
    pub fn offers_item_text(self) -> bool {
        let style = self.style();
        self.kind == Kind::ComboBox
            && (style & (CBS_OWNERDRAWFIXED | CBS_OWNERDRAWVARIABLE) == 0
                || style & CBS_HASSTRINGS != 0)
    }

    /// Whether a combo box holds nothing but its items, with no text to edit.
    pub fn is_fixed_list(self) -> bool {
        self.style() & CBS_DROPDOWNLIST == CBS_DROPDOWNLIST && self.edit_child().is_none()
    }

    /// Whether a combo box has an item with exactly this text, ignoring case.
    pub fn has_item(self, text: &str) -> Result<bool, String> {
        let wide = wide(text);
        Ok(self.send(CB_FINDSTRINGEXACT, usize::MAX, wide.as_ptr() as isize)? >= 0)
    }

    /// Selects a combo box's item by its exact text, ignoring case. Returns
    /// whether that changed anything, or `None` when it has no such item.
    pub fn select_combo_item(self, text: &str) -> Result<Option<bool>, String> {
        let wide = wide(text);
        let find =
            |after: isize| self.send(CB_FINDSTRINGEXACT, after as usize, wide.as_ptr() as isize);
        let index = find(-1)?;
        if index < 0 {
            return Ok(None);
        }
        // The search wraps around, so a second match is any other index.
        if find(index)? != index {
            return Err(format!(
                "The combo box has several items {text:?}. {NOT_SENT}"
            ));
        }
        if self.send(CB_GETCURSEL, 0, 0)? == index {
            return Ok(Some(false));
        }
        self.choose_item(index as usize)?;
        Ok(Some(true))
    }

    /// Selects a combo box's item `index`, as a person's choice does.
    pub fn choose_item(self, index: usize) -> Result<(), String> {
        // A person's choice closes the list it was made in. Closing it by
        // message takes back what was chosen in it, so that comes first.
        if self.is_dropped_down().unwrap_or(false) {
            self.drop_down(false)
                .map_err(|error| error.replace(NOT_SENT, MAYBE_SENT))?;
        }
        if self.send(CB_SETCURSEL, index, 0)? != index as isize {
            return Err(format!("The combo box did not take its item. {NOT_SENT}"));
        }
        self.notify(CBN_SELENDOK)?;
        self.notify(CBN_SELCHANGE)
    }

    /// The texts of a combo box's items, the first `limit` of them. Items
    /// that do not answer are left out.
    pub fn item_texts(self, limit: usize) -> Vec<String> {
        let count = self.send(CB_GETCOUNT, 0, 0).unwrap_or(0).max(0) as usize;
        (0..count.min(limit))
            .filter_map(|index| {
                let length = self.send(CB_GETLBTEXTLEN, index, 0).ok()?;
                if length < 0 {
                    return None;
                }
                let mut buffer = vec![0u16; length as usize + 1];
                let copied = self
                    .send(CB_GETLBTEXT, index, buffer.as_mut_ptr() as isize)
                    .ok()?;
                (copied >= 0).then(|| {
                    String::from_utf16_lossy(&buffer[..(copied as usize).min(length as usize)])
                })
            })
            .collect()
    }

    pub fn is_dropped_down(self) -> Result<bool, String> {
        Ok(self.send(CB_GETDROPPEDSTATE, 0, 0)? != 0)
    }

    pub fn drop_down(self, open: bool) -> Result<(), String> {
        self.send(CB_SHOWDROPDOWN, open as usize, 0).map(|_| ())
    }
}

/// Double-clicks the point `(x, y)` of the screen inside `host` by posting the
/// window under it the second half of a person's double-click: the
/// double-click message and the release. The cursor does not move and nothing
/// comes to the front.
///
/// Lists and canvases that act on a double-click alone, such as a parts list
/// whose row is added to a layout by double-clicking it, offer UI Automation
/// nothing that does the same. The first press of a double-click is left out:
/// a list that gets a posted press asks the real mouse whether a drag began,
/// and as its button is not down there, starts one that waits for a release
/// that never comes. Returns before the application has handled it.
pub(crate) fn post_double_click(host: isize, x: i32, y: i32) -> Result<(), String> {
    let host = HWND(host as *mut _);
    if !unsafe { IsWindow(Some(host)).as_bool() } {
        return Err(format!("The window is gone. {NOT_SENT}"));
    }
    let target = double_click_target(host, x, y);
    let (x, y) = if crate::list_view::is_list_view(target) {
        crate::list_view::pressable_point(target, x, y)
    } else {
        (x, y)
    };
    // Without this class style the window never gets a double-click message
    // and tells two presses apart itself, which posted ones cannot imitate.
    if unsafe { GetClassLongPtrW(target, GCL_STYLE) } as u32 & CS_DBLCLKS.0 == 0 {
        return Err(format!(
            "The window under the control does not take double-clicks; use Click with clicks=2 and headed=true. {NOT_SENT}"
        ));
    }
    let mut point = POINT { x, y };
    if !unsafe { ScreenToClient(target, &mut point) }.as_bool() {
        return Err(format!(
            "The point could not be placed in the window. {NOT_SENT}"
        ));
    }
    let mut client = RECT::default();
    unsafe { GetClientRect(target, &mut client) }
        .map_err(|error| format!("The window has no client area: {error}. {NOT_SENT}"))?;
    if point.x < client.left
        || point.y < client.top
        || point.x >= client.right
        || point.y >= client.bottom
    {
        return Err(format!(
            "The control's center ({x}, {y}) is outside the window that shows it. {NOT_SENT}"
        ));
    }
    let at = LPARAM(((point.y as u16 as u32) << 16 | point.x as u16 as u32) as i32 as isize);
    let messages = [
        (WM_LBUTTONDBLCLK, WPARAM(MK_LBUTTON.0 as usize)),
        (WM_LBUTTONUP, WPARAM(0)),
    ];
    for (index, (message, wparam)) in messages.into_iter().enumerate() {
        if let Err(error) = unsafe { PostMessageW(Some(target), message, wparam, at) } {
            let sent = if index == 0 { NOT_SENT } else { MAYBE_SENT };
            return Err(format!(
                "The double-click was cut short: {}. {sent}",
                error.message()
            ));
        }
    }
    crate::delivery::landed();
    Ok(())
}

/// The window in `host` that gets a double-click at `(x, y)`.
///
/// A list or a tree draws its rows itself. A child window over a row is an
/// editor left where another row was before the list scrolled, and would act
/// on that one.
pub(crate) fn double_click_target(host: HWND, x: i32, y: i32) -> HWND {
    if crate::list_view::is_list_view(host) || crate::tree_view::is_tree_view(host) {
        host
    } else {
        deepest_window_at(host, x, y)
    }
}

/// Which mouse button a posted click uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostedButton {
    Left,
    Right,
}

/// The top-level window a posted input at the screen point `(x, y)` goes to:
/// the window the latest Snapshot was taken of when it spans the point, even
/// behind other windows, or else the window shown there.
pub(crate) fn host_at(x: i32, y: i32) -> Option<isize> {
    let inside = |handle: isize| {
        crate::window::get_window_rect(handle).is_some_and(|(left, top, width, height)| {
            (left..left + width).contains(&x) && (top..top + height).contains(&y)
        })
    };
    crate::state::latest_target()
        .filter(|&handle| crate::window::is_shown(handle) && inside(handle))
        .or_else(|| crate::window::root_window_at(x, y))
}

/// Clicks the screen point `(x, y)` inside `host` by posting the window under
/// it a press and a release, as a person's click would bring. The cursor does
/// not move and nothing comes to the front, so it works on a window behind
/// others. Returns the window that got the click, before the application has
/// handled it.
///
/// A control that asks the real mouse whether a drag began, as some lists do
/// on a press, sees its button up and takes the click as a plain one.
pub(crate) fn post_click(
    host: isize,
    x: i32,
    y: i32,
    button: PostedButton,
) -> Result<HWND, String> {
    use windows::Win32::System::SystemServices::MK_RBUTTON;
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };
    let host = HWND(host as *mut _);
    if !unsafe { IsWindow(Some(host)).as_bool() } {
        return Err(format!("The window is gone. {NOT_SENT}"));
    }
    if !crate::window::is_enabled(crate::window::root_window(host.0 as isize)) {
        return Err(format!(
            "The window is blocked by a dialog; answer the dialog first. {NOT_SENT}"
        ));
    }
    let target = deepest_window_at(host, x, y);
    let at = client_point(target, x, y)?;
    let (down, up, held) = match button {
        PostedButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON.0),
        PostedButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON.0),
    };
    let messages = [
        (WM_MOUSEMOVE, WPARAM(0)),
        (down, WPARAM(held as usize)),
        (up, WPARAM(0)),
    ];
    let captured_before = capture_of(target);
    for (index, (message, wparam)) in messages.into_iter().enumerate() {
        if let Err(error) = unsafe { PostMessageW(Some(target), message, wparam, at) } {
            let sent = if index == 0 { NOT_SENT } else { MAYBE_SENT };
            return Err(format!(
                "The click was cut short: {}. {sent}",
                error.message()
            ));
        }
    }
    if button == PostedButton::Left && captured_before.is_none() {
        release_press(target, x, y);
    }
    crate::delivery::landed();
    Ok(target)
}

/// How long a press posted to an application gets to take hold of the mouse.
const PRESS_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);

/// The window of `window`'s thread that holds the mouse, if one does.
fn capture_of(window: HWND) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo};
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    (!info.hwndCapture.0.is_null()).then_some(info.hwndCapture)
}

/// Ends a drag that a posted press started. An application that starts
/// dragging on a press takes hold of the mouse, often in a window it opens
/// for the drag, and waits for a release that a posted click already sent to
/// the window under it: the application then takes no input until the real
/// mouse button goes up. The release is posted again to the window that holds
/// the mouse, at the point pressed, so that nothing moves, and Escape after it
/// when that does not end the drag.
fn release_press(target: HWND, x: i32, y: i32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP};
    let held = || capture_of(target);
    let deadline = std::time::Instant::now() + PRESS_SETTLE;
    let mut holder = held();
    while holder.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(15));
        holder = held();
    }
    let Some(holder) = holder else {
        return;
    };
    if let Ok(at) = client_point(holder, x, y) {
        let _ = unsafe { PostMessageW(Some(holder), WM_LBUTTONUP, WPARAM(0), at) };
    }
    if crate::semantic::poll_until(PRESS_SETTLE, || held().is_none()) {
        return;
    }
    if let Some(holder) = held() {
        let escape = WPARAM(VK_ESCAPE.0 as usize);
        let _ = unsafe { PostMessageW(Some(holder), WM_KEYDOWN, escape, LPARAM(1)) };
        let _ = unsafe { PostMessageW(Some(holder), WM_KEYUP, escape, LPARAM(0xC000_0001)) };
    }
}

/// Turns the wheel `notches` times at the screen point `(x, y)` inside `host`
/// by posting the window under it the wheel messages a person's wheel brings,
/// down or right when `forward`. The cursor does not move and nothing comes to
/// the front. Returns before the application has handled them.
pub(crate) fn post_wheel(
    host: isize,
    (x, y): (i32, i32),
    horizontal: bool,
    forward: bool,
    notches: u32,
) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{WHEEL_DELTA, WM_MOUSEHWHEEL, WM_MOUSEWHEEL};
    let host = HWND(host as *mut _);
    if !unsafe { IsWindow(Some(host)).as_bool() } {
        return Err(format!("The window is gone. {NOT_SENT}"));
    }
    if !crate::window::is_enabled(crate::window::root_window(host.0 as isize)) {
        return Err(format!(
            "The window is blocked by a dialog; answer the dialog first. {NOT_SENT}"
        ));
    }
    let target = deepest_window_at(host, x, y);
    // The wheel moves a view down with a negative delta, and right with a
    // positive one.
    let (message, step) = if horizontal {
        (WM_MOUSEHWHEEL, if forward { 1 } else { -1 })
    } else {
        (WM_MOUSEWHEEL, if forward { -1 } else { 1 })
    };
    let delta = (step * WHEEL_DELTA as i32) as i16 as u16 as usize;
    // Wheel messages carry the point in screen coordinates.
    let at = LPARAM(((y as i16 as u16 as isize) << 16) | (x as i16 as u16 as isize));
    for notch in 0..notches {
        if let Err(error) = unsafe { PostMessageW(Some(target), message, WPARAM(delta << 16), at) }
        {
            let sent = if notch == 0 { NOT_SENT } else { MAYBE_SENT };
            return Err(format!(
                "The scrolling was cut short: {}. {sent}",
                error.message()
            ));
        }
    }
    Ok(())
}

/// The window that has the keyboard focus in the thread of `window`. That
/// window need not be in front: each thread keeps its own focus, which a
/// posted click moves.
pub(crate) fn thread_focus(window: HWND) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }
        .ok()
        .map(|_| info.hwndFocus)
        .filter(|focus| !focus.0.is_null())
}

/// Where on the screen the text caret of `window`'s thread is, if it shows one.
pub(crate) fn thread_caret(window: HWND) -> Option<(i32, i32)> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo};
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    if info.hwndCaret.0.is_null() {
        return None;
    }
    let mut point = POINT {
        x: info.rcCaret.left,
        y: (info.rcCaret.top + info.rcCaret.bottom) / 2,
    };
    unsafe { ClientToScreen(info.hwndCaret, &mut point) }
        .as_bool()
        .then_some((point.x, point.y))
}

/// Whether `window` has a child window that is shown and takes input.
pub(crate) fn has_usable_child(window: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, IsWindowVisible};
    unsafe extern "system" fn look(child: HWND, found: LPARAM) -> windows::core::BOOL {
        let usable =
            unsafe { IsWindowVisible(child).as_bool() && IsWindowEnabled(child).as_bool() };
        if usable {
            unsafe { *(found.0 as *mut bool) = true };
        }
        (!usable).into()
    }
    let mut found = false;
    let _ = unsafe {
        EnumChildWindows(
            Some(window),
            Some(look),
            LPARAM(&mut found as *mut bool as isize),
        )
    };
    found
}

/// Whether `window` itself shows a text caret, as a field that is typed into
/// does while it has the focus.
pub(crate) fn has_caret(window: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok() && info.hwndCaret == window
}

/// Whether `window` is `inside` or one of its descendants.
pub(crate) fn is_within(window: HWND, inside: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsChild;
    window == inside || unsafe { IsChild(inside, window) }.as_bool()
}

/// Types `text` into `window` by posting it the characters, and Enter after
/// them when `enter`.
pub(crate) fn post_typing(window: HWND, text: &str, enter: bool) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW, VK_RETURN};
    use windows::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP};
    let post = |message: u32, wparam: usize, lparam: isize, first: bool| {
        unsafe { PostMessageW(Some(window), message, WPARAM(wparam), LPARAM(lparam)) }.map_err(
            |error| {
                let sent = if first { NOT_SENT } else { MAYBE_SENT };
                format!("The typing was cut short: {}. {sent}", error.message())
            },
        )
    };
    let mut first = true;
    for unit in text.encode_utf16() {
        post(WM_CHAR, unit as usize, 1, first)?;
        first = false;
    }
    if enter {
        // The application's own message loop turns the key into its character,
        // as it does for a person's key.
        let scan = unsafe { MapVirtualKeyW(VK_RETURN.0 as u32, MAPVK_VK_TO_VSC) } as isize;
        post(WM_KEYDOWN, VK_RETURN.0 as usize, 1 | scan << 16, first)?;
        post(
            WM_KEYUP,
            VK_RETURN.0 as usize,
            1 | scan << 16 | 1 << 30 | 1 << 31,
            false,
        )?;
    }
    crate::delivery::landed();
    Ok(())
}

/// The window a posted input at the screen point `(x, y)` inside `host` goes
/// to, when the point is in its client area.
pub(crate) fn window_at(host: isize, x: i32, y: i32) -> Result<HWND, String> {
    let host = HWND(host as *mut _);
    if !unsafe { IsWindow(Some(host)).as_bool() } {
        return Err(format!("The window is gone. {NOT_SENT}"));
    }
    let target = deepest_window_at(host, x, y);
    client_point(target, x, y)?;
    Ok(target)
}

/// Visible native popups on the thread that owns the target window.
pub(crate) fn context_menus(owner: isize) -> Vec<isize> {
    let thread = unsafe { GetWindowThreadProcessId(HWND(owner as *mut _), None) };
    if thread == 0 {
        return Vec::new();
    }
    crate::window::all_top_level()
        .into_iter()
        .filter(|&handle| {
            let hwnd = HWND(handle as *mut _);
            crate::window::is_shown(handle)
                && unsafe { GetWindowThreadProcessId(hwnd, None) } == thread
                && crate::win32_tree::class_name(hwnd) == "#32768"
        })
        .collect()
}

/// Posts one WM_CONTEXTMENU to the control at the point inside the known host.
/// It uses screen coordinates and carries the target HWND in wParam, even when
/// the control's default window procedure forwards the message to its parent.
pub(crate) fn post_context_menu(
    owner: isize,
    host: isize,
    exact_window: bool,
    x: i32,
    y: i32,
) -> Result<(), String> {
    let target = HWND(host as *mut _);
    let root = crate::window::root_window(owner);
    if crate::window::root_window(host) != root
        || crate::window::process_id(host) != crate::window::process_id(owner)
        || !crate::window::is_shown(host)
        || !crate::window::is_enabled(root)
        || !unsafe { IsWindowEnabled(target) }.as_bool()
    {
        return Err(format!("The target is no longer usable. {NOT_SENT}"));
    }
    client_point(target, x, y)?;
    if !exact_window && deepest_window_at(target, x, y) != target {
        return Err(format!(
            "Another native control occupies the element's point. {NOT_SENT}"
        ));
    }
    let coordinates = i16::try_from(x).ok().zip(i16::try_from(y).ok());
    let Some((x, y)) = coordinates.filter(|&point| point != (-1, -1)) else {
        return Err(format!(
            "The point cannot be represented in WM_CONTEXTMENU. {NOT_SENT}"
        ));
    };
    let at = LPARAM(((y as u16 as u32) << 16 | x as u16 as u32) as i32 as isize);
    unsafe { PostMessageW(Some(target), WM_CONTEXTMENU, WPARAM(target.0 as usize), at) }.map_err(
        |error| {
            format!(
                "The context menu message was refused: {}. {NOT_SENT}",
                error.message()
            )
        },
    )
}

/// The screen point `(x, y)` as the `lParam` of a mouse message to `window`,
/// when it falls in its client area.
fn client_point(window: HWND, x: i32, y: i32) -> Result<LPARAM, String> {
    let mut point = POINT { x, y };
    if !unsafe { ScreenToClient(window, &mut point) }.as_bool() {
        return Err(format!(
            "The point could not be placed in the window. {NOT_SENT}"
        ));
    }
    let mut client = RECT::default();
    unsafe { GetClientRect(window, &mut client) }
        .map_err(|error| format!("The window has no client area: {error}. {NOT_SENT}"))?;
    if point.x < client.left
        || point.y < client.top
        || point.x >= client.right
        || point.y >= client.bottom
    {
        return Err(format!(
            "({x}, {y}) is outside the window that shows it. {NOT_SENT}"
        ));
    }
    Ok(LPARAM(
        ((point.y as u16 as u32) << 16 | point.x as u16 as u32) as i32 as isize,
    ))
}

/// The innermost shown child of `window` at the screen point `(x, y)`: the
/// window that would get a click there if nothing covered it.
pub(crate) fn deepest_window_at(window: HWND, x: i32, y: i32) -> HWND {
    let mut current = window;
    for _ in 0..32 {
        let mut point = POINT { x, y };
        if !unsafe { ScreenToClient(current, &mut point) }.as_bool() {
            break;
        }
        let child = unsafe {
            ChildWindowFromPointEx(current, point, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT)
        };
        if child.0.is_null() || child == current {
            break;
        }
        current = child;
    }
    current
}

/// Where the text after the last letter or digit of `text` begins, in UTF-16
/// units.
fn after_last_entry(text: &str) -> usize {
    text.char_indices()
        .rfind(|(_, c)| c.is_alphanumeric())
        .map_or(0, |(at, c)| {
            text[..at + c.len_utf8()].encode_utf16().count()
        })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Posts Escape to what of `window`'s application takes it: its open popup (a
/// menu or a drop-down) when one is up, else the window holding its mouse,
/// else the control with its keyboard focus, else the window. Nothing comes to
/// the front. Says what took it and whether a popup closed.
pub(crate) fn post_escape(window: isize) -> Result<String, String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, WM_KEYDOWN, WM_KEYUP,
    };
    let root = crate::window::root_window(window);
    if !crate::window::is_shown(root) {
        return Err(format!(
            "The window of the latest Snapshot is closed. {NOT_SENT}"
        ));
    }
    let pid = crate::window::process_id(root);
    // Top-level windows come front to back, so the first is the one on top.
    let popup = crate::window::all_top_level().into_iter().find(|&other| {
        other != root
            && crate::window::process_id(other) == pid
            && crate::window::is_shown(other)
            && crate::window::is_captionless_popup(other)
            && crate::window::owned_by(other, root)
    });
    let thread = unsafe { GetWindowThreadProcessId(HWND(root as *mut _), None) };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let gui = unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok();
    let inside =
        |hwnd: HWND| !hwnd.0.is_null() && crate::window::root_window(hwnd.0 as isize) == root;
    let receiver = popup.map(|popup| HWND(popup as *mut _)).unwrap_or_else(|| {
        if gui && inside(info.hwndCapture) {
            info.hwndCapture
        } else if gui && inside(info.hwndFocus) {
            info.hwndFocus
        } else {
            HWND(root as *mut _)
        }
    });
    let escape = WPARAM(VK_ESCAPE.0 as usize);
    crate::delivery::attempt();
    unsafe { PostMessageW(Some(receiver), WM_KEYDOWN, escape, LPARAM(1)) }
        .map_err(|error| format!("Escape could not be posted: {error}. {NOT_SENT}"))?;
    let _ = unsafe { PostMessageW(Some(receiver), WM_KEYUP, escape, LPARAM(0xC000_0001)) };
    let title = crate::window::window_title(HWND(root as *mut _));
    match popup {
        Some(popup) => {
            let closed = crate::semantic::poll_until(std::time::Duration::from_millis(500), || {
                !crate::window::is_shown(popup)
            });
            crate::delivery::observed(closed);
            Ok(if closed {
                format!(
                    "Escape posted to the popup open over {title:?} (background mode); it closed."
                )
            } else {
                format!(
                    "Escape posted to the popup open over {title:?} (background mode), but it is \
                     still open. Look before repeating it."
                )
            })
        }
        None => {
            // Escape cancels a dialog.
            let closed = crate::semantic::poll_until(std::time::Duration::from_millis(300), || {
                !crate::window::is_shown(root)
            });
            crate::delivery::observed(closed);
            if closed {
                return Ok(format!(
                    "Escape posted to {title:?} (background mode); it closed."
                ));
            }
            Ok(format!(
                "Escape posted to {title:?} (background mode), to the control with its focus. \
                 Look before repeating it."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A posted click focuses an edit box that is not in front and posted
    /// characters and Enter land in it, without the real mouse or keyboard.
    #[test]
    fn posted_click_and_typing_reach_an_edit_box() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetWindowTextW, MSG, PM_REMOVE,
            PeekMessageW, TranslateMessage, WINDOW_STYLE, WS_BORDER, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
        };
        use windows::core::w;
        let edit = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("EDIT"),
                w!(""),
                WS_POPUP | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_MULTILINE as u32),
                40,
                40,
                240,
                60,
                None,
                None,
                None,
                None,
            )
        }
        .expect("edit window");
        let pump = || {
            let mut msg = MSG::default();
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        };
        let mut client = RECT::default();
        unsafe { GetClientRect(edit, &mut client) }.unwrap();
        let mut origin = POINT { x: 0, y: 0 };
        unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(edit, &mut origin) }.unwrap();
        let (x, y) = (origin.x + 10, origin.y + 10);
        let target = post_click(edit.0 as isize, x, y, PostedButton::Left).expect("click");
        assert_eq!(target, edit);
        pump();
        assert_eq!(thread_focus(edit), Some(edit));
        post_typing(edit, "ab", true).expect("typing");
        pump();
        let mut buffer = [0u16; 64];
        let length = unsafe { GetWindowTextW(edit, &mut buffer) } as usize;
        let text = String::from_utf16_lossy(&buffer[..length]);
        unsafe {
            let _ = DestroyWindow(edit);
        }
        assert_eq!(text, "ab\r\n");
    }

    #[test]
    fn controls_are_recognized_inside_toolkit_class_names() {
        for (class, kind) in [
            ("Edit", Some(Kind::Edit)),
            ("RICHEDIT50W", Some(Kind::Edit)),
            ("RichEditD2DPT", Some(Kind::Edit)),
            ("WindowsForms10.EDIT.app.0.1", Some(Kind::Edit)),
            ("Button", Some(Kind::Button)),
            (
                "WindowsForms10.SysTabControl32.app.0.141b42a_r6_ad1",
                Some(Kind::Tabs),
            ),
            ("ComboLBox", Some(Kind::ListBox)),
            (
                "WindowsForms10.COMBOBOX.app.0.141b42a_r6_ad1",
                Some(Kind::ComboBox),
            ),
            ("TextBox", None),
            ("Chrome_RenderWidgetHostHWND", None),
            ("EditorSurface", None),
        ] {
            assert_eq!(kind_of_class(class), kind, "{class}");
        }
    }
}
