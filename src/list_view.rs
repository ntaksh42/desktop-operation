//! Row text of Win32 list views whose UI Automation items carry no name.
//!
//! A list view the application fills or draws in its own way can answer UI
//! Automation with items named `""` whose automation ids are only
//! `ListViewItem-<row>`. The rows still hold their text, which the list view
//! hands out through `LVM_GETITEMTEXTW`. That message passes a pointer, so the
//! buffer it points to is placed in the list view's own process.

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::Accessibility::{UIA_ListControlTypeId, UIA_ListItemControlTypeId};
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, IsWindowVisible};
use windows::core::BOOL;

use crate::remote_buffer::RemoteBuffer;
use crate::uia::{MAX_VALUE_CHARS, RawElement};
use crate::win32_tree::{MESSAGE_TIMEOUT_MS, class_name, rect_of, send, send_with_timeout};

const LVM_GETITEMCOUNT: u32 = 0x1004;
const LVM_GETHEADER: u32 = 0x101F;
const LVM_GETITEMTEXTW: u32 = 0x1073;
const LVM_GETITEMRECT: u32 = 0x100E;
const LVM_ENSUREVISIBLE: u32 = 0x1013;
const LVM_GETTOPINDEX: u32 = 0x1027;
const LVM_GETCOUNTPERPAGE: u32 = 0x1028;
const LVM_SETITEMSTATE: u32 = 0x102B;
const LVM_GETITEMSTATE: u32 = 0x102C;
const LVIS_FOCUSED: u32 = 0x1;
const LVIS_SELECTED: u32 = 0x2;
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

/// The automation id UI Automation gives row `row`.
pub(crate) fn row_id(row: usize) -> String {
    format!("{ROW_ID_PREFIX}{row}")
}

/// The row a list item's automation id names.
pub(crate) fn row_of(automation_id: &str) -> Option<usize> {
    automation_id.strip_prefix(ROW_ID_PREFIX)?.parse().ok()
}

pub(crate) fn is_list_view(window: HWND) -> bool {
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

/// The smallest list view among `lists` around a row with bounds `row`.
fn list_around(lists: &[(HWND, RECT)], row: &RECT) -> Option<HWND> {
    let center_x = (row.left + row.right) / 2;
    let center_y = (row.top + row.bottom) / 2;
    lists
        .iter()
        .filter(|(_, rect)| {
            (rect.left..rect.right).contains(&center_x)
                && (rect.top..rect.bottom).contains(&center_y)
        })
        .min_by_key(|(_, rect)| area(rect))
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
/// value, for a named row too. Rows that cannot be read keep what they had.
pub(crate) fn name_rows(window: HWND, elements: &mut [RawElement]) {
    let rows: Vec<(usize, Option<usize>, usize)> = elements
        .iter()
        .enumerate()
        .filter(|(_, element)| {
            element.control_type == UIA_ListItemControlTypeId.0
                && (element.name.trim().is_empty() || element.value.is_empty())
        })
        .filter_map(|(index, element)| {
            let row = row_of(&element.automation_id)?;
            let list = element
                .parent_index
                .map(|parent| list_element(elements, parent));
            Some((index, list, row))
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
        // A list with nothing to scroll is not among the elements, so the
        // row's parent can be the pane around it, or none for a list right in
        // its window; the row itself is inside its list view.
        let Some(list) = parent
            .and_then(|parent| list_for(&lists, &elements[parent].rect))
            .or_else(|| list_around(&lists, &elements[index].rect))
        else {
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
            .filter(|reader| !reader.remote.is_unanswered())
            .and_then(|reader| reader.row(row))
        else {
            continue;
        };
        let element = &mut elements[index];
        if let Some((name, rest)) = name_and_rest(&cells) {
            if element.name.trim().is_empty() {
                element.name = name;
            }
            if element.value.is_empty() {
                element.value = rest.chars().take(MAX_VALUE_CHARS).collect();
            }
            element.list_view = Some(list.0 as isize);
        } else if element.name.trim().is_empty() {
            // A blank, owner-drawn row is not necessarily a group header.
            // Only use a heading supplied by the accessibility provider.
            let heading = elements
                .iter()
                .find(|child| {
                    use windows::Win32::UI::Accessibility::{
                        UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
                    };
                    child.parent_index == Some(index)
                        && !child.name.trim().is_empty()
                        && [UIA_HeaderItemControlTypeId.0, UIA_HeaderControlTypeId.0]
                            .contains(&child.control_type)
                })
                .map(|child| child.name.clone());
            mark_unnamed_row(&mut elements[index], heading);
        }
    }
}

fn mark_unnamed_row(row: &mut RawElement, heading: Option<String>) {
    if let Some(title) = heading {
        row.name = title;
        row.states.push("heading");
    } else {
        row.states.push("name-unavailable");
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

/// The rows of the list view `list` it shows, at most `limit` of them, as
/// Visible rows including those whose custom label cannot be read.
pub(crate) fn shown_rows(list: HWND, limit: usize) -> Vec<(usize, String, String)> {
    let top = send(list, LVM_GETTOPINDEX, 0, 0).unwrap_or(0);
    // One more row than fits whole: the last one may show in part.
    let shown = send(list, LVM_GETCOUNTPERPAGE, 0, 0).unwrap_or(limit) + 1;
    let Some(reader) = RowReader::open(list) else {
        return Vec::new();
    };
    (top..reader.rows.min(top + shown.min(limit)))
        .filter_map(|row| {
            let (name, rest) = name_and_rest(&reader.row(row)?).unwrap_or_default();
            Some((row, name, rest))
        })
        .collect()
}

/// A row a list view shows, with the part of it that shows on the screen.
pub(crate) struct ShownRow {
    pub row: usize,
    pub rect: RECT,
    pub selected: bool,
    pub focused: bool,
    /// Its text, as [`name_rows`] names it.
    pub name: Option<String>,
}

/// How many rows the list view `list` has and the ones it shows, read through
/// its messages. `None` unless its rows are under one another in order, so
/// that the ones shown are known, and every one shown answered.
pub(crate) fn rows_in_view(list: HWND) -> Option<(usize, Vec<ShownRow>)> {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetClientRect, GetWindowLongPtrW};
    const LVS_TYPEMASK: isize = 0x3;
    const LVS_REPORT: isize = 0x1;
    const LVM_GETVIEW: u32 = 0x108F;
    const LVM_ISGROUPVIEWENABLED: u32 = 0x10AF;
    const LV_VIEW_DETAILS: usize = 1;
    const LVIR_BOUNDS: i32 = 0;
    // An older list view knows its view by its style alone, and answers 0.
    if ![0, LV_VIEW_DETAILS].contains(&send(list, LVM_GETVIEW, 0, 0)?)
        || unsafe { GetWindowLongPtrW(list, GWL_STYLE) } & LVS_TYPEMASK != LVS_REPORT
        || send(list, LVM_ISGROUPVIEWENABLED, 0, 0)? != 0
    {
        return None;
    }
    let reader = RowReader::open(list)?;
    let mut area = RECT::default();
    unsafe { GetClientRect(list, &mut area) }.ok()?;
    let header = HWND(send(list, LVM_GETHEADER, 0, 0)? as *mut _);
    if !header.0.is_null() && unsafe { IsWindowVisible(header) }.as_bool() {
        let header = rect_of(header);
        area.top += header.bottom - header.top;
    }
    let mut origin = [windows::Win32::Foundation::POINT::default()];
    unsafe {
        windows::Win32::Graphics::Gdi::MapWindowPoints(Some(list), None, &mut origin);
    }
    let top = send(list, LVM_GETTOPINDEX, 0, 0)?;
    // One more row than fits whole: the last one may show in part.
    let last = reader
        .rows
        .min(top + send(list, LVM_GETCOUNTPERPAGE, 0, 0)? + 1);
    if last - top.min(last) > MAX_ROWS {
        return None;
    }
    let mut shown = Vec::with_capacity(last - top.min(last));
    for row in top..last {
        let rect = reader.item_rect(row, LVIR_BOUNDS)?;
        let rect = RECT {
            left: rect.left.max(area.left),
            top: rect.top.max(area.top),
            right: rect.right.min(area.right),
            bottom: rect.bottom.min(area.bottom),
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            continue;
        }
        let both = (LVIS_SELECTED | LVIS_FOCUSED) as isize;
        let state = send(list, LVM_GETITEMSTATE, row, both)? as u32;
        shown.push(ShownRow {
            row,
            rect: RECT {
                left: rect.left + origin[0].x,
                top: rect.top + origin[0].y,
                right: rect.right + origin[0].x,
                bottom: rect.bottom + origin[0].y,
            },
            selected: state & LVIS_SELECTED != 0,
            focused: state & LVIS_FOCUSED != 0,
            name: name_and_rest(&reader.row(row)?).map(|(name, _)| name),
        });
    }
    (!reader.remote.is_unanswered()).then_some((reader.rows, shown))
}

/// Inspect row names without changing selection or paging through the list.
/// None means the scan was incomplete or the visitor stopped it.
pub(crate) fn visit_names(
    lists: &[isize],
    visit: impl FnMut(isize, usize, &str, &dyn Fn() -> Option<String>) -> bool,
) -> Option<()> {
    visit_unseen_names(lists, |_, _| false, visit)
}

/// Like [`visit_names`], skipping rows already read before sending any message
/// for them, and reading only columns after the name column when `value` runs.
pub(crate) fn visit_unseen_names(
    lists: &[isize],
    mut skip: impl FnMut(isize, usize) -> bool,
    mut visit: impl FnMut(isize, usize, &str, &dyn Fn() -> Option<String>) -> bool,
) -> Option<()> {
    let mut remaining = MAX_ROWS;
    let end = std::time::Instant::now() + std::time::Duration::from_millis(400);
    for &handle in lists {
        let list = HWND(handle as *mut _);
        if !is_list_view(list)
            || !crate::window::is_shown(handle)
            || !crate::window::is_enabled(handle)
        {
            return None;
        }
        let reader = RowReader::open(list)?;
        remaining = remaining.checked_sub(reader.rows)?;
        for row in 0..reader.rows {
            if std::time::Instant::now() >= end || reader.remote.is_unanswered() {
                return None;
            }
            if skip(handle, row) {
                continue;
            }
            for column in 0..reader.columns {
                let cell = reader.cell(row, column)?;
                if cell.trim().is_empty() {
                    continue;
                }
                // Columns up to `column` were already read; only read the rest
                // when the caller asks for the row's value.
                let value = || reader.rest_after(row, column);
                if !visit(handle, row, cell.trim(), &value) {
                    return None;
                }
                break;
            }
        }
    }
    Some(())
}

/// Element polls omit automation ids, so owner-drawn rows can have empty
/// UIA names. Look through the lists of the polled windows on a miss only.
pub(crate) fn matching_row(roots: &[isize], needle: &str) -> Option<String> {
    let mut lists = Vec::new();
    for &root in roots {
        if !crate::window::is_enabled(root) {
            continue;
        }
        for list in list_views(HWND(root as *mut _)) {
            let handle = list.0 as isize;
            if crate::window::is_enabled(handle) && !lists.contains(&handle) {
                lists.push(handle);
            }
        }
    }
    let needle = crate::tools::snapshot::display_name(needle).to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut found = None;
    visit_names(&lists, |_, _, text, _| {
        if crate::tools::snapshot::display_name(text)
            .to_lowercase()
            .contains(&needle)
        {
            found = Some(text.to_string());
            return false;
        }
        true
    });
    found
}

/// Only used after a visible lookup misses. Refuse incomplete and ambiguous searches.
pub(crate) fn reveal_named_row(lists: &[isize], name: &str) -> Option<(isize, usize)> {
    let needle = name.to_lowercase();
    let mut found = None;
    visit_names(lists, |handle, row, cell, _| {
        cell.to_lowercase() != needle || found.replace((handle, row)).is_none()
    })?;
    let (handle, row) = found?;
    if crate::deadline::current().is_some_and(|call| call.is_abandoned())
        || row_name(handle, row)?.to_lowercase() != needle
    {
        return None;
    }
    let shown = send(HWND(handle as *mut _), LVM_ENSUREVISIBLE, row, 0)?;
    (shown != 0).then_some((handle, row))
}

/// Whether row `row` of the list view `list` is selected, `None` when it does
/// not answer.
pub(crate) fn is_row_selected(list: HWND, row: usize) -> Option<bool> {
    is_row_selected_with_timeout(list, row, MESSAGE_TIMEOUT_MS)
}

pub(crate) fn is_row_selected_with_timeout(
    list: HWND,
    row: usize,
    timeout_ms: u32,
) -> Option<bool> {
    send_with_timeout(
        list,
        LVM_GETITEMSTATE,
        row,
        LVIS_SELECTED as isize,
        timeout_ms,
    )
    .map(|state| state as u32 & LVIS_SELECTED != 0)
}

/// Whether the box of row `row` is checked, in a list view that shows boxes.
pub(crate) fn row_check(list: HWND, row: usize) -> Option<&'static str> {
    const LVM_GETEXTENDEDLISTVIEWSTYLE: u32 = 0x1037;
    const LVS_EX_CHECKBOXES: usize = 0x4;
    const LVIS_STATEIMAGEMASK: isize = 0xF000;
    if send(list, LVM_GETEXTENDEDLISTVIEWSTYLE, 0, 0)? & LVS_EX_CHECKBOXES == 0 {
        return None;
    }
    // The box is one of the state pictures, counted from one: off, then on.
    match send(list, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK)? >> 12 & 0xF {
        1 => Some("unchecked"),
        2 => Some("checked"),
        _ => None,
    }
}

/// Makes row `row` the only selected row of the list view `list`, the way a
/// click on it does, and scrolls it into view. The list view tells its window
/// of the change itself.
pub(crate) fn select_row(list: HWND, row: usize) -> Result<(), String> {
    if !is_list_view(list) {
        return Err("The list is gone".to_string());
    }
    let reader = RowReader::open(list).ok_or("The list could not be read")?;
    // Every row (-1) loses its selection first.
    reader.set_state(usize::MAX, 0, LVIS_SELECTED)?;
    let both = LVIS_SELECTED | LVIS_FOCUSED;
    reader.set_state(row, both, both)?;
    let _ = send(list, LVM_ENSUREVISIBLE, row, 0);
    Ok(())
}

/// Where row `row` of the list view `list` is on the screen.
pub(crate) fn row_rect(list: HWND, row: usize) -> Option<RECT> {
    let reader = RowReader::open(list)?;
    const LVIR_BOUNDS: i32 = 0;
    let mut rect = reader.item_rect(row, LVIR_BOUNDS)?;
    let mut corners = [
        windows::Win32::Foundation::POINT {
            x: rect.left,
            y: rect.top,
        },
        windows::Win32::Foundation::POINT {
            x: rect.right,
            y: rect.bottom,
        },
    ];
    unsafe {
        windows::Win32::Graphics::Gdi::MapWindowPoints(Some(list), None, &mut corners);
    }
    rect = RECT {
        left: corners[0].x,
        top: corners[0].y,
        right: corners[1].x,
        bottom: corners[1].y,
    };
    Some(rect)
}

/// Where on the screen the list view `list` takes a press as one on its row at
/// `(x, y)`. A list view that does not select whole rows takes only its icon
/// and text so: a press beside them clears the selection instead.
pub(crate) fn pressable_point(list: HWND, x: i32, y: i32) -> (i32, i32) {
    text_point(list, x, y).unwrap_or((x, y))
}

fn text_point(list: HWND, x: i32, y: i32) -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
    const LVM_HITTEST: u32 = 0x1012;
    const LVIR_BOUNDS: i32 = 0;
    const LVIR_LABEL: i32 = 2;
    /// `LVHT_ONITEMICON` and `LVHT_ONITEMLABEL`, but not the check box.
    const ON_ROW: i32 = 0x2 | 0x4;
    /// From the label's edge to inside its first character.
    const INTO_TEXT: i32 = 6;
    let reader = RowReader::open(list)?;
    // pt, flags, iItem, iSubItem, iGroup.
    let on_row = |at: POINT| {
        let mut asked = [0u8; 24];
        asked[0..4].copy_from_slice(&at.x.to_le_bytes());
        asked[4..8].copy_from_slice(&at.y.to_le_bytes());
        reader.remote.write(&asked)?;
        reader.remote.ask(list, LVM_HITTEST, 0)?;
        reader.remote.read(0, &mut asked)?;
        Some(i32::from_le_bytes(asked[8..12].try_into().unwrap()) & ON_ROW != 0)
    };
    let mut at = POINT { x, y };
    unsafe { ScreenToClient(list, &mut at) }.ok().ok()?;
    if on_row(at)? {
        return None;
    }
    // Rows under one another are of one height. Where they are not under one
    // another, what is found below is not on a row and the point stays.
    let top = send(list, LVM_GETTOPINDEX, 0, 0)?;
    let first = reader.item_rect(top, LVIR_BOUNDS)?;
    let below = usize::try_from(at.y - first.top).ok()?;
    let height = usize::try_from(first.bottom - first.top).ok()?;
    let row = top + below.checked_div(height)?;
    at.x = reader.item_rect(row, LVIR_LABEL)?.left.max(0) + INTO_TEXT;
    if !on_row(at)? {
        return None;
    }
    unsafe { ClientToScreen(list, &mut at) }.ok().ok()?;
    Some((at.x, at.y))
}

/// Joins non-empty trimmed cells with ` / `.
fn join_non_empty<'a>(cells: impl IntoIterator<Item = &'a str>) -> String {
    cells
        .into_iter()
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .collect::<Vec<_>>()
        .join(" / ")
}

/// The first cell with text, and the cells with text after it joined.
fn name_and_rest(cells: &[String]) -> Option<(String, String)> {
    let mut filled = cells
        .iter()
        .map(|cell| cell.trim())
        .filter(|cell| !cell.is_empty());
    let name = filled.next()?.to_string();
    let rest = join_non_empty(filled);
    Some((name, rest))
}

/// Reads one list view's cells through a buffer in its process.
struct RowReader {
    list: HWND,
    remote: RemoteBuffer,
    columns: usize,
    rows: usize,
}

/// Bytes set aside for `LVITEMW` at the start of the buffer, the cell's text
/// after it.
const ITEM_BYTES: usize = 96;

impl RowReader {
    fn open(list: HWND) -> Option<Self> {
        let rows = send(list, LVM_GETITEMCOUNT, 0, 0)?;
        let header = send(list, LVM_GETHEADER, 0, 0).unwrap_or(0);
        // A list view without a header still has its columns, and a column
        // it does not have reads as empty.
        let columns = if header == 0 {
            MAX_COLUMNS
        } else {
            send(HWND(header as *mut _), HDM_GETITEMCOUNT, 0, 0)
                .filter(|&count| count > 0)
                .map_or(MAX_COLUMNS, |count| count.min(MAX_COLUMNS))
        };
        let remote = RemoteBuffer::open(list, ITEM_BYTES + CELL_CHARS * 2)?;
        Some(Self {
            list,
            remote,
            columns,
            rows,
        })
    }

    /// The `LVITEMW` asking for column `column` into the buffer's text area.
    fn item(&self, column: usize) -> Vec<u8> {
        let mut item = vec![0u8; ITEM_BYTES];
        let text = self.remote.address() + ITEM_BYTES as u64;
        // mask, iItem, iSubItem, state, stateMask, then pszText and cchTextMax.
        item[8..12].copy_from_slice(&(column as i32).to_le_bytes());
        if self.remote.narrow {
            item[20..24].copy_from_slice(&(text as u32).to_le_bytes());
            item[24..28].copy_from_slice(&(CELL_CHARS as i32).to_le_bytes());
        } else {
            item[24..32].copy_from_slice(&text.to_le_bytes());
            item[32..36].copy_from_slice(&(CELL_CHARS as i32).to_le_bytes());
        }
        item
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        self.remote.write(&self.item(column))?;
        let length = self
            .remote
            .ask(self.list, LVM_GETITEMTEXTW, row)?
            .min(CELL_CHARS - 1);
        let mut bytes = vec![0u8; length * 2];
        if length > 0 {
            self.remote.read(ITEM_BYTES, &mut bytes)?;
        }
        let text: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        Some(String::from_utf16_lossy(&text))
    }

    /// Reads only the columns after `first_column` and joins the non-empty ones.
    fn rest_after(&self, row: usize, first_column: usize) -> Option<String> {
        let mut cells = Vec::with_capacity(self.columns.saturating_sub(first_column + 1));
        for column in first_column + 1..self.columns {
            cells.push(self.cell(row, column)?);
        }
        Some(join_non_empty(cells.iter().map(String::as_str)))
    }

    /// Sets the `mask` bits of row `row`'s state (every row for `usize::MAX`)
    /// to those of `state`.
    fn set_state(&self, row: usize, state: u32, mask: u32) -> Result<(), String> {
        // mask, iItem, iSubItem, state, stateMask: the same at either width.
        let mut item = vec![0u8; ITEM_BYTES];
        item[12..16].copy_from_slice(&state.to_le_bytes());
        item[16..20].copy_from_slice(&mask.to_le_bytes());
        self.remote
            .write(&item)
            .ok_or("The list's process could not be written to")?;
        match self.remote.ask(self.list, LVM_SETITEMSTATE, row) {
            Some(0) => Err("The list did not take the selection".to_string()),
            Some(_) => Ok(()),
            None => Err("The list did not answer".to_string()),
        }
    }

    /// The box of row `row`'s `part` in the list view's client area.
    fn item_rect(&self, row: usize, part: i32) -> Option<RECT> {
        // The box's left says which part is asked for.
        let mut asked = [0u8; 16];
        asked[0..4].copy_from_slice(&part.to_le_bytes());
        self.remote.write(&asked)?;
        if self.remote.ask(self.list, LVM_GETITEMRECT, row)? == 0 {
            return None;
        }
        let mut bytes = [0u8; 16];
        self.remote.read(0, &mut bytes)?;
        let value = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Some(RECT {
            left: value(0),
            top: value(4),
            right: value(8),
            bottom: value(12),
        })
    }

    fn row(&self, row: usize) -> Option<Vec<String>> {
        if row >= self.rows {
            return None;
        }
        let mut cells = Vec::with_capacity(self.columns);
        for column in 0..self.columns {
            // A column that cannot be read leaves the others to name the row,
            // but a list view that stopped answering is asked nothing more.
            if self.remote.is_unanswered() {
                break;
            }
            cells.push(self.cell(row, column).unwrap_or_default());
        }
        // An existing row with no text still needs a name-unavailable marker.
        Some(cells)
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
    fn missing_labels_are_not_assumed_to_be_headings() {
        let mut row = unnamed_row(0, 0);
        mark_unnamed_row(&mut row, None);
        assert!(row.states.contains(&"name-unavailable"));
        let mut heading = unnamed_row(0, 1);
        mark_unnamed_row(&mut heading, Some("Inputs".into()));
        assert_eq!(heading.name, "Inputs");
        assert!(heading.states.contains(&"heading"));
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
            placeholder: String::new(),
            states: Vec::new(),
            native_window: None,
            list_view: None,
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn unnamed_rows_are_named_from_the_list_view() {
        static ROWS: [[&str; 2]; 4] = [
            ["", "見出し"],
            ["Model-B", "Second item"],
            ["Model-C", ""],
            ["", ""],
        ];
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
            unnamed_row(0, 3),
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
        assert!(elements[5].states.contains(&"name-unavailable"));
        assert_eq!(row_name(list, 1).as_deref(), Some("Model-B"));
        assert_eq!(row_name(list, 9), None);
        close(top);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn reveals_only_unique_exact_rows_and_does_not_select_them() {
        static ROWS: [[&str; 2]; 60] = {
            let mut rows = [["Other", ""]; 60];
            rows[55] = ["Model-X", "Details"];
            rows
        };
        let (handle, top) = show_list(&ROWS);
        let list = HWND(handle as *mut _);
        assert!(!shown_rows(list, 60).iter().any(|(r, _, _)| *r == 55));
        let mut hits = Vec::new();
        visit_names(&[handle], |_, row, name, value| {
            if name.contains("Model") {
                assert_eq!(value().as_deref(), Some("Details"));
                hits.push(row);
            }
            true
        })
        .unwrap();
        assert_eq!(hits, [55]);
        assert_eq!(matching_row(&[top], "MODEL-x").as_deref(), Some("Model-X"));
        assert_eq!(matching_row(&[top], "missing"), None);
        assert!(!shown_rows(list, 60).iter().any(|(r, _, _)| *r == 55));
        assert_eq!(reveal_named_row(&[handle], "Other"), None);
        assert_eq!(reveal_named_row(&[handle], "Model"), None);
        assert_eq!(reveal_named_row(&[handle], "model-x"), Some((handle, 55)));
        assert!(shown_rows(list, 60).iter().any(|(r, _, _)| *r == 55));
        assert_eq!(is_row_selected(list, 55), Some(false));
        close(top);
    }

    #[test]
    fn rest_after_matches_name_and_rest_tail() {
        let cells = vec![
            " ".to_string(),
            "Row-1".to_string(),
            "".to_string(),
            "Alpha".to_string(),
            " Beta ".to_string(),
        ];
        let (name, rest) = name_and_rest(&cells).unwrap();
        assert_eq!(name, "Row-1");
        assert_eq!(rest, "Alpha / Beta");
        assert_eq!(join_non_empty(cells[2..].iter().map(String::as_str)), rest);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn visit_unseen_names_skips_visible_rows_and_reads_each_cell_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::UI::WindowsAndMessaging::{
            CallWindowProcW, GWLP_WNDPROC, SetWindowLongPtrW, WNDPROC,
        };
        static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
        static TEXT_READS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn counting(
            hwnd: HWND,
            msg: u32,
            wparam: windows::Win32::Foundation::WPARAM,
            lparam: windows::Win32::Foundation::LPARAM,
        ) -> LRESULT {
            if msg == LVM_GETITEMTEXTW {
                TEXT_READS.fetch_add(1, Ordering::SeqCst);
            }
            let original: WNDPROC = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::SeqCst)) };
            unsafe { CallWindowProcW(original, hwnd, msg, wparam, lparam) }
        }
        static ROWS: [[&str; 2]; 10] = [
            ["Row 0", "Val 0"],
            ["Row 1", "Val 1"],
            ["Row 2", "Val 2"],
            ["Row 3", "Val 3"],
            ["Row 4", "Val 4"],
            ["Row 5", "Val 5"],
            ["Row 6", "Val 6"],
            ["Row 7", "Val 7"],
            ["Row 8", "Val 8"],
            ["Row 9", "Val 9"],
        ];
        let (handle, top) = show_list(&ROWS);
        let list = HWND(handle as *mut _);
        TEXT_READS.store(0, Ordering::SeqCst);
        let prev = unsafe { SetWindowLongPtrW(list, GWLP_WNDPROC, counting as *const () as isize) };
        ORIGINAL.store(prev as usize, Ordering::SeqCst);
        let mut seen = Vec::new();
        visit_unseen_names(
            &[handle],
            |_, row| row < 3,
            |_, row, name, value| {
                seen.push((row, name.to_string(), value().unwrap()));
                true
            },
        )
        .unwrap();
        let reads = TEXT_READS.load(Ordering::SeqCst);
        unsafe { SetWindowLongPtrW(list, GWLP_WNDPROC, prev) };
        close(top);
        assert_eq!(seen.len(), 7);
        assert_eq!(seen[0], (3, "Row 3".to_string(), "Val 3".to_string()));
        assert_eq!(reads, 14, "expected 7 unseen rows x 2 columns = 14 reads");
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn an_editor_left_over_a_row_does_not_get_its_double_click() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WS_CHILD, WS_VISIBLE,
        };
        use windows::core::w;
        static ROWS: [[&str; 2]; 2] = [["Alpha", "1"], ["Beta", "2"]];
        let (handle, top) = show_list(&ROWS);
        let list = HWND(handle as *mut _);
        let place = row_rect(list, 1).unwrap();
        let shown = rect_of(list);
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Edit"),
                w!("Alpha"),
                WS_CHILD | WS_VISIBLE,
                place.left - shown.left,
                place.top - shown.top,
                place.right - place.left,
                place.bottom - place.top,
                Some(list),
                None,
                None,
                None,
            )
        }
        .unwrap();
        let (x, y) = (
            (place.left + place.right) / 2,
            (place.top + place.bottom) / 2,
        );
        assert_ne!(
            crate::native::window_at(top, x, y).unwrap(),
            list,
            "the editor covers the row"
        );
        assert_eq!(crate::native::double_click_target(list, x, y), list);
        close(top);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn a_row_is_read_selected_and_placed_through_messages() {
        static ROWS: [[&str; 2]; 3] = [["Alpha", "1"], ["Beta", "2"], ["Gamma", "3"]];
        let (list, top) = show_list(&ROWS);
        let list = HWND(list as *mut _);
        let rows = shown_rows(list, 10);
        assert_eq!(
            rows,
            [
                (0, "Alpha".to_string(), "1".to_string()),
                (1, "Beta".to_string(), "2".to_string()),
                (2, "Gamma".to_string(), "3".to_string()),
            ]
        );
        assert_eq!(shown_rows(list, 2).len(), 2);
        select_row(list, 0).unwrap();
        select_row(list, 2).unwrap();
        assert_eq!(is_row_selected(list, 0), Some(false));
        assert_eq!(is_row_selected(list, 2), Some(true));
        let first = row_rect(list, 0).unwrap();
        let third = row_rect(list, 2).unwrap();
        let shown = rect_of(list);
        assert!(first.top >= shown.top && first.left >= shown.left);
        assert!(third.top > first.top && third.bottom <= shown.bottom);

        // Beside the text, a press would clear the selection.
        let (x, y) = (third.right - 5, (third.top + third.bottom) / 2);
        let (on_text, same_row) = pressable_point(list, x, y);
        assert!(on_text < x && on_text > third.left, "{on_text} {third:?}");
        assert_eq!(same_row, y);
        assert_eq!(pressable_point(list, on_text, y), (on_text, y));
        crate::native::post_double_click(list.0 as isize, x, y).unwrap();
        send(list, LVM_GETITEMCOUNT, 0, 0);
        assert_eq!(is_row_selected(list, 2), Some(true));
        close(top);
    }
}
