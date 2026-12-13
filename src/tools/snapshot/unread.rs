//! Areas of a window that show nothing a capture can read.

use super::*;

/// Most areas without exposed content to list.
pub(super) const MAX_UNREAD_AREAS: usize = 4;

/// Side of the cells a window is divided into to find such areas, in pixels.
pub(super) const UNREAD_CELL: i32 = 24;

/// Smallest such area worth listing, in cells on each side.
pub(super) const MIN_UNREAD_CELLS: (usize, usize) = (5, 4);

/// Smallest share of the window such an area must cover.
pub(super) const MIN_UNREAD_SHARE: f64 = 0.03;

/// The largest rectangles of a window that UI Automation exposes no control
/// or text in, largest first, as `(area, line)`. A grid, canvas or tree the
/// application draws itself shows up here, and so does an empty panel; either
/// way only a picture of the window tells what is there.
pub(super) fn unread_areas_of(
    window_label: &str,
    handle: isize,
    elements: &[uia::RawElement],
) -> Vec<(i64, String)> {
    let Some((left, top, width, height)) = window::get_window_rect(handle) else {
        return Vec::new();
    };
    let columns = (width / UNREAD_CELL).max(0) as usize;
    let rows = (height / UNREAD_CELL).max(0) as usize;
    if columns < MIN_UNREAD_CELLS.0 || rows < MIN_UNREAD_CELLS.1 {
        return Vec::new();
    }
    let mut taken = vec![false; columns * rows];
    let inside = |outer: &windows::Win32::Foundation::RECT,
                  inner: &windows::Win32::Foundation::RECT| {
        let (x, y) = (
            inner.left + (inner.right - inner.left) / 2,
            inner.top + (inner.bottom - inner.top) / 2,
        );
        (outer.left..outer.right).contains(&x) && (outer.top..outer.bottom).contains(&y)
    };
    // Scroll bars, their buttons along the edge, and column headings frame
    // what a container shows rather than show it.
    let frame_part = |container: &uia::RawElement, part: &uia::RawElement| {
        use windows::Win32::UI::Accessibility::{
            UIA_ButtonControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
            UIA_ScrollBarControlTypeId, UIA_ThumbControlTypeId,
        };
        const EDGE: i32 = 24;
        let (outer, inner) = (container.rect, part.rect);
        let at_edge = inner.left - outer.left < EDGE
            || outer.right - inner.right < EDGE
            || inner.top - outer.top < EDGE
            || outer.bottom - inner.bottom < EDGE;
        [
            UIA_ScrollBarControlTypeId,
            UIA_ThumbControlTypeId,
            UIA_HeaderControlTypeId,
            UIA_HeaderItemControlTypeId,
        ]
        .iter()
        .any(|kind| kind.0 == part.control_type)
            || part.control_type == UIA_ButtonControlTypeId.0 && at_edge
    };
    // A container (a pane, a grid, a list) that shows UI Automation nothing
    // inside it is where an application draws what it shows itself.
    let empty_container = |element: &uia::RawElement| {
        use windows::Win32::UI::Accessibility::{
            UIA_CustomControlTypeId, UIA_DataGridControlTypeId, UIA_GroupControlTypeId,
            UIA_ListControlTypeId, UIA_PaneControlTypeId, UIA_TableControlTypeId,
            UIA_TreeControlTypeId,
        };
        [
            UIA_PaneControlTypeId,
            UIA_TableControlTypeId,
            UIA_DataGridControlTypeId,
            UIA_ListControlTypeId,
            UIA_TreeControlTypeId,
            UIA_GroupControlTypeId,
            UIA_CustomControlTypeId,
        ]
        .iter()
        .any(|kind| kind.0 == element.control_type)
            && !elements.iter().any(|other| {
                !std::ptr::eq(other, element)
                    && !other.is_offscreen
                    && !frame_part(element, other)
                    && other.control_type != uia::WINDOW_CONTROL_TYPE
                    && (other.rect.right - other.rect.left) * (other.rect.bottom - other.rect.top)
                        < (element.rect.right - element.rect.left)
                            * (element.rect.bottom - element.rect.top)
                    && inside(&element.rect, &other.rect)
            })
    };
    for element in elements {
        let rect = element.rect;
        if element.is_offscreen
            || empty_container(element)
            || element.control_type == uia::WINDOW_CONTROL_TYPE
            || rect.right <= rect.left
            || rect.bottom <= rect.top
            || rect.right <= left
            || rect.bottom <= top
            || rect.left >= left + width
            || rect.top >= top + height
        {
            continue;
        }
        let cell = |value: i32, origin: i32, count: usize| {
            (((value - origin) / UNREAD_CELL).max(0) as usize).min(count)
        };
        let (first_column, last_column) = (
            cell(rect.left, left, columns),
            cell(rect.right - 1, left, columns - 1),
        );
        let (first_row, last_row) = (
            cell(rect.top, top, rows),
            cell(rect.bottom - 1, top, rows - 1),
        );
        for row in first_row..=last_row.min(rows - 1) {
            for column in first_column..=last_column.min(columns - 1) {
                taken[row * columns + column] = true;
            }
        }
    }
    let window_cells = (columns * rows) as f64;
    let mut areas = Vec::new();
    while areas.len() < MAX_UNREAD_AREAS {
        let Some((column, row, wide, high)) = largest_free_rectangle(&taken, columns, rows) else {
            break;
        };
        if wide < MIN_UNREAD_CELLS.0
            || high < MIN_UNREAD_CELLS.1
            || (wide * high) as f64 / window_cells < MIN_UNREAD_SHARE
        {
            break;
        }
        for r in row..row + high {
            for c in column..column + wide {
                taken[r * columns + c] = true;
            }
        }
        let (x, y) = (
            left + column as i32 * UNREAD_CELL,
            top + row as i32 * UNREAD_CELL,
        );
        let (w, h) = (wide as i32 * UNREAD_CELL, high as i32 * UNREAD_CELL);
        let drawn_by = crate::native::window_at(handle, x + w / 2, y + h / 2)
            .ok()
            .filter(|part| part.0 as isize != handle)
            .map_or_else(String::new, |part| {
                format!(
                    ", a {} window",
                    short_class(&crate::win32_tree::class_name(part))
                )
            });
        areas.push((
            i64::from(w) * i64::from(h),
            format!("({x},{y}) size {w}x{h} in {window_label:?}{drawn_by}"),
        ));
    }
    areas
}

/// A window's class without the part WinForms makes up for every process.
pub(super) fn short_class(class: &str) -> &str {
    class.split_once(".app.").map_or(class, |(kind, _)| kind)
}

/// A child window that could not be read, as `(area, line)`.
pub(super) fn unlisted_area(rect: &windows::Win32::Foundation::RECT, class: &str) -> (i64, String) {
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    (
        i64::from(width) * i64::from(height),
        format!(
            "({},{}) size {width}x{height}, a {} window",
            rect.left,
            rect.top,
            short_class(class)
        ),
    )
}

/// The largest all-free rectangle of a grid, as `(column, row, width,
/// height)` in cells, found row by row from the heights of free columns.
pub(super) fn largest_free_rectangle(
    taken: &[bool],
    columns: usize,
    rows: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut heights = vec![0usize; columns];
    let mut best: Option<(usize, usize, usize, usize)> = None;
    for row in 0..rows {
        for column in 0..columns {
            heights[column] = if taken[row * columns + column] {
                0
            } else {
                heights[column] + 1
            };
        }
        // Largest rectangle under the histogram of `heights`.
        let mut stack: Vec<usize> = Vec::new();
        for column in 0..=columns {
            let height = if column < columns { heights[column] } else { 0 };
            while let Some(&top) = stack.last() {
                if heights[top] <= height {
                    break;
                }
                stack.pop();
                let start = stack.last().map_or(0, |&below| below + 1);
                let (wide, high) = (column - start, heights[top]);
                if best.is_none_or(|(_, _, w, h)| wide * high > w * h) {
                    best = Some((start, row + 1 - high, wide, high));
                }
            }
            stack.push(column);
        }
    }
    best.filter(|(_, _, wide, high)| wide * high > 0)
}
