//! Row text of Win32 list views whose UI Automation items carry no name.
//!
//! A list view the application fills or draws in its own way can answer UI
//! Automation with items named `""` whose automation ids are only
//! `ListViewItem-<row>`. The rows still hold their text, which the list view
//! hands out through `LVM_GETITEMTEXTW`. That message passes a pointer, so the
//! buffer it points to is placed in the list view's own process.

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::Threading::{
    IsWow64Process, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION,
    PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows::Win32::UI::Accessibility::{UIA_ListControlTypeId, UIA_ListItemControlTypeId};
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, IsWindowVisible};
use windows::core::BOOL;

use crate::uia::{MAX_VALUE_CHARS, RawElement};
use crate::win32_tree::{class_name, rect_of, send};

const LVM_GETITEMCOUNT: u32 = 0x1004;
const LVM_GETHEADER: u32 = 0x101F;
const LVM_GETITEMTEXTW: u32 = 0x1073;
const HDM_GETITEMCOUNT: u32 = 0x1200;

/// Columns read per row. The first one with text names the row.
const MAX_COLUMNS: usize = 4;

/// Rows named per window. A list shows far fewer at once, and UI Automation
/// reports only the rows on screen.
const MAX_ROWS: usize = 500;

/// Characters read per cell.
const CELL_CHARS: usize = 260;

/// The automation id prefix UI Automation gives a list view's rows.
const ROW_ID_PREFIX: &str = "ListViewItem-";

/// The row a list item's automation id names.
pub(crate) fn row_of(automation_id: &str) -> Option<usize> {
    automation_id.strip_prefix(ROW_ID_PREFIX)?.parse().ok()
}

fn is_list_view(window: HWND) -> bool {
    class_name(window)
        .split('.')
        .any(|part| part.eq_ignore_ascii_case("SysListView32"))
}

/// The visible list views inside `window`.
fn list_views(window: HWND) -> Vec<HWND> {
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
    children
        .into_iter()
        .filter(|&child| unsafe { IsWindowVisible(child) }.as_bool() && is_list_view(child))
        .collect()
}

fn contains(outer: &RECT, inner: &RECT) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

fn area(rect: &RECT) -> i64 {
    i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top)
}

/// The list view among `lists` that a list element with bounds `bounds` is:
/// the one with the same bounds, else the smallest one around them.
fn list_for(lists: &[(HWND, RECT)], bounds: &RECT) -> Option<HWND> {
    lists
        .iter()
        .find(|(_, rect)| rect == bounds)
        .or_else(|| {
            lists
                .iter()
                .filter(|(_, rect)| contains(rect, bounds))
                .min_by_key(|(_, rect)| area(rect))
        })
        .map(|(list, _)| *list)
}

/// The list a row at `parent` belongs to: the nearest list above it (a list
/// that groups its rows puts a group between), else its parent.
fn list_element(elements: &[RawElement], parent: usize) -> usize {
    let mut at = Some(parent);
    while let Some(index) = at {
        if elements[index].control_type == UIA_ListControlTypeId.0 {
            return index;
        }
        at = elements[index].parent_index;
    }
    parent
}

/// Names the unnamed rows of the list views among `elements`, read from the
/// window `window`. A row's other columns, when they hold text, become its
/// value. Rows that cannot be read keep their empty name.
pub(crate) fn name_rows(window: HWND, elements: &mut [RawElement]) {
    let rows: Vec<(usize, usize, usize)> = elements
        .iter()
        .enumerate()
        .filter(|(_, element)| {
            element.control_type == UIA_ListItemControlTypeId.0 && element.name.trim().is_empty()
        })
        .filter_map(|(index, element)| {
            let row = row_of(&element.automation_id)?;
            Some((index, list_element(elements, element.parent_index?), row))
        })
        .take(MAX_ROWS)
        .collect();
    if rows.is_empty() {
        return;
    }
    let lists: Vec<(HWND, RECT)> = list_views(window)
        .into_iter()
        .map(|list| (list, rect_of(list)))
        .collect();
    if lists.is_empty() {
        return;
    }
    let mut readers: Vec<(isize, Option<RowReader>)> = Vec::new();
    for (index, parent, row) in rows {
        let Some(list) = list_for(&lists, &elements[parent].rect) else {
            continue;
        };
        let reader = match readers
            .iter()
            .position(|(handle, _)| *handle == list.0 as isize)
        {
            Some(at) => &readers[at].1,
            None => {
                readers.push((list.0 as isize, RowReader::open(list)));
                &readers[readers.len() - 1].1
            }
        };
        let Some(cells) = reader
            .as_ref()
            .filter(|reader| !reader.unanswered.get())
            .and_then(|reader| reader.row(row))
        else {
            continue;
        };
        let element = &mut elements[index];
        if let Some((name, rest)) = name_and_rest(&cells) {
            element.name = name;
            if element.value.is_empty() {
                element.value = rest.chars().take(MAX_VALUE_CHARS).collect();
            }
            element.list_view = Some(list.0 as isize);
        }
    }
}

/// The text of row `row` of the list view `list`, as `name_rows` names it.
pub(crate) fn row_name(list: isize, row: usize) -> Option<String> {
    let list = HWND(list as *mut _);
    // The handle may have been given to another window since.
    if !is_list_view(list) {
        return None;
    }
    let reader = RowReader::open(list)?;
    name_and_rest(&reader.row(row)?).map(|(name, _)| name)
}

/// The first cell with text, and the cells with text after it joined.
fn name_and_rest(cells: &[String]) -> Option<(String, String)> {
    let mut filled = cells
        .iter()
        .map(|cell| cell.trim())
        .filter(|cell| !cell.is_empty());
    let name = filled.next()?.to_string();
    let rest = filled.collect::<Vec<_>>().join(" / ");
    Some((name, rest))
}

/// Reads one list view's cells through a buffer in its process.
struct RowReader {
    list: HWND,
    process: HANDLE,
    buffer: *mut core::ffi::c_void,
    /// Whether the process is 32-bit, which lays `LVITEMW` out with 4-byte
    /// pointers.
    narrow: bool,
    columns: usize,
    rows: usize,
    /// Set when the list view did not answer in time. The message stays in its
    /// queue and may still write to the buffer, so the buffer is then left in
    /// place rather than freed.
    unanswered: std::cell::Cell<bool>,
}

/// Bytes set aside for `LVITEMW` at the start of the buffer, the cell's text
/// after it.
const ITEM_BYTES: usize = 96;

impl RowReader {
    fn open(list: HWND) -> Option<Self> {
        let rows = send(list, LVM_GETITEMCOUNT, 0, 0)?;
        let header = send(list, LVM_GETHEADER, 0, 0).unwrap_or(0);
        let columns = if header == 0 {
            1
        } else {
            send(HWND(header as *mut _), HDM_GETITEMCOUNT, 0, 0).map_or(1, |count| {
                (count as isize).clamp(1, MAX_COLUMNS as isize) as usize
            })
        };
        let pid = crate::window::process_id(list.0 as isize);
        unsafe {
            let process = OpenProcess(
                PROCESS_VM_OPERATION
                    | PROCESS_VM_READ
                    | PROCESS_VM_WRITE
                    | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            )
            .ok()?;
            let mut wow64 = BOOL(0);
            let narrow = cfg!(target_pointer_width = "32")
                || (IsWow64Process(process, &mut wow64).is_ok() && wow64.as_bool());
            let buffer = VirtualAllocEx(
                process,
                None,
                ITEM_BYTES + CELL_CHARS * 2,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            if buffer.is_null() {
                let _ = CloseHandle(process);
                return None;
            }
            Some(Self {
                list,
                process,
                buffer,
                narrow,
                columns,
                rows,
                unanswered: std::cell::Cell::new(false),
            })
        }
    }

    /// The `LVITEMW` asking for column `column` into the buffer's text area.
    fn item(&self, column: usize) -> Vec<u8> {
        let mut item = vec![0u8; ITEM_BYTES];
        let text = self.buffer as u64 + ITEM_BYTES as u64;
        // mask, iItem, iSubItem, state, stateMask, then pszText and cchTextMax.
        item[8..12].copy_from_slice(&(column as i32).to_le_bytes());
        if self.narrow {
            item[20..24].copy_from_slice(&(text as u32).to_le_bytes());
            item[24..28].copy_from_slice(&(CELL_CHARS as i32).to_le_bytes());
        } else {
            item[24..32].copy_from_slice(&text.to_le_bytes());
            item[32..36].copy_from_slice(&(CELL_CHARS as i32).to_le_bytes());
        }
        item
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        let item = self.item(column);
        unsafe {
            WriteProcessMemory(
                self.process,
                self.buffer,
                item.as_ptr().cast(),
                item.len(),
                None,
            )
            .ok()?;
        }
        let Some(length) = send(self.list, LVM_GETITEMTEXTW, row, self.buffer as isize) else {
            self.unanswered.set(true);
            return None;
        };
        let length = length.min(CELL_CHARS - 1);
        let mut text = vec![0u16; length];
        if length > 0 {
            unsafe {
                ReadProcessMemory(
                    self.process,
                    (self.buffer as usize + ITEM_BYTES) as *const _,
                    text.as_mut_ptr().cast(),
                    length * 2,
                    None,
                )
                .ok()?;
            }
        }
        Some(String::from_utf16_lossy(&text))
    }

    fn row(&self, row: usize) -> Option<Vec<String>> {
        if row >= self.rows {
            return None;
        }
        let mut cells = Vec::with_capacity(self.columns);
        for column in 0..self.columns {
            // A column that cannot be read leaves the others to name the row,
            // but a list view that stopped answering is asked nothing more.
            if self.unanswered.get() {
                break;
            }
            cells.push(self.cell(row, column).unwrap_or_default());
        }
        cells.iter().any(|cell| !cell.is_empty()).then_some(cells)
    }
}

impl Drop for RowReader {
    fn drop(&mut self) {
        unsafe {
            if !self.unanswered.get() {
                let _ = VirtualFreeEx(self.process, self.buffer, 0, MEM_RELEASE);
            }
            let _ = CloseHandle(self.process);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WPARAM;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn the_row_comes_from_the_automation_id() {
        assert_eq!(row_of("ListViewItem-57"), Some(57));
        assert_eq!(row_of("ListViewItem-"), None);
        assert_eq!(row_of("ListViewSubItem-3"), None);
        assert_eq!(row_of(""), None);
    }

    #[test]
    fn the_first_cell_with_text_names_the_row() {
        let cells = [
            "".to_string(),
            "Model-B".to_string(),
            "Description".to_string(),
        ];
        assert_eq!(
            name_and_rest(&cells),
            Some(("Model-B".to_string(), "Description".to_string()))
        );
        assert_eq!(name_and_rest(&[" ".to_string(), String::new()]), None);
    }

    #[test]
    fn a_list_element_is_matched_to_its_own_window_first() {
        let outer = HWND(std::ptr::dangling_mut());
        let inner = HWND(2usize as *mut _);
        let lists = [
            (outer, rect(0, 0, 500, 500)),
            (inner, rect(10, 10, 200, 200)),
        ];
        assert_eq!(list_for(&lists, &rect(0, 0, 500, 500)), Some(outer));
        assert_eq!(list_for(&lists, &rect(20, 20, 100, 100)), Some(inner));
        assert_eq!(list_for(&lists, &rect(600, 600, 700, 700)), None);
    }

    /// A report-style list view on its own thread, with `rows` of two
    /// columns. Returns the list and the top-level window to close.
    fn show_list(rows: &'static [[&'static str; 2]]) -> (isize, isize) {
        use windows::Win32::UI::Controls::{
            ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, LVCF_TEXT,
            LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW, LVS_REPORT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, GetMessageW, MSG, SendMessageW, TranslateMessage,
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};
        const LVM_INSERTCOLUMNW: u32 = 0x1061;
        const LVM_INSERTITEMW: u32 = 0x104D;
        const LVM_SETITEMTEXTW: u32 = 0x1074;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            let top = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Static"),
                w!("list_view row test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                400,
                300,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let list = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("SysListView32"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(LVS_REPORT),
                0,
                0,
                380,
                260,
                Some(top),
                None,
                None,
                None,
            )
            .unwrap();
            let mut texts: Vec<Vec<u16>> = Vec::new();
            let mut wide = |text: &str| {
                texts.push(text.encode_utf16().chain([0]).collect());
                texts.last_mut().unwrap().as_mut_ptr()
            };
            for column in 0..2 {
                let header = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH,
                    cx: 150,
                    pszText: windows::core::PWSTR(wide("column")),
                    ..Default::default()
                };
                SendMessageW(
                    list,
                    LVM_INSERTCOLUMNW,
                    Some(WPARAM(column)),
                    Some(LPARAM(&header as *const _ as isize)),
                );
            }
            for (row, cells) in rows.iter().enumerate() {
                let mut item = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: row as i32,
                    pszText: windows::core::PWSTR(wide(cells[0])),
                    ..Default::default()
                };
                SendMessageW(
                    list,
                    LVM_INSERTITEMW,
                    None,
                    Some(LPARAM(&item as *const _ as isize)),
                );
                item.iSubItem = 1;
                item.pszText = windows::core::PWSTR(wide(cells[1]));
                SendMessageW(
                    list,
                    LVM_SETITEMTEXTW,
                    Some(WPARAM(row)),
                    Some(LPARAM(&item as *const _ as isize)),
                );
            }
            sender.send((list.0 as isize, top.0 as isize)).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        });
        receiver.recv().unwrap()
    }

    fn close(top: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        unsafe {
            let _ = PostMessageW(Some(HWND(top as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn unnamed_row(parent: usize, row: usize) -> RawElement {
        RawElement {
            parent_index: Some(parent),
            runtime_id: Vec::new(),
            supported_actions: Vec::new(),
            control_type: UIA_ListItemControlTypeId.0,
            name: String::new(),
            automation_id: format!("{ROW_ID_PREFIX}{row}"),
            rect: RECT::default(),
            is_enabled: true,
            is_offscreen: false,
            has_keyboard_focus: false,
            is_modal: false,
            clickable_point: None,
            is_scrollable: false,
            scroll_position: Default::default(),
            value: String::new(),
            states: Vec::new(),
            native_window: None,
            list_view: None,
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn unnamed_rows_are_named_from_the_list_view() {
        static ROWS: [[&str; 2]; 3] = [["", "見出し"], ["Model-B", "Second item"], ["Model-C", ""]];
        let (list, top) = show_list(&ROWS);
        let list_rect = rect_of(HWND(list as *mut _));
        let mut elements = vec![
            RawElement {
                control_type: UIA_ListControlTypeId.0,
                parent_index: None,
                rect: list_rect,
                automation_id: String::new(),
                ..unnamed_row(0, 0)
            },
            unnamed_row(0, 0),
            unnamed_row(0, 1),
            unnamed_row(0, 2),
            unnamed_row(0, 7),
        ];
        name_rows(HWND(top as *mut _), &mut elements);
        let named = |index: usize| {
            (
                elements[index].name.as_str(),
                elements[index].value.as_str(),
                elements[index].list_view,
            )
        };
        assert_eq!(named(1), ("見出し", "", Some(list)));
        assert_eq!(named(2), ("Model-B", "Second item", Some(list)));
        assert_eq!(named(3), ("Model-C", "", Some(list)));
        // A row past the end keeps its empty name.
        assert_eq!(named(4), ("", "", None));
        assert_eq!(row_name(list, 1).as_deref(), Some("Model-B"));
        assert_eq!(row_name(list, 9), None);
        close(top);
    }
}
