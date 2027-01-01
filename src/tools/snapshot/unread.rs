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

/// Most non-uniform unread areas collected per window so omitted ones can be counted.
const MAX_COLLECTED_AREAS: usize = 64;

/// Maximum per-channel RGB difference tolerated in a blank uniform region.
const UNIFORM_TOLERANCE: u8 = 2;

type WindowPicture = (image::RgbaImage, (i32, i32, i32, i32));

/// The largest rectangles of a window that UI Automation exposes no control
/// or text in, partitioned by visible child window and excluding uniform blank
/// regions, as `(area, line)`.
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
    let empty_flags = empty_containers(elements);
    for (index, element) in elements.iter().enumerate() {
        let rect = element.rect;
        if element.is_offscreen
            || empty_flags[index]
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
    let owners = cell_owners(handle, left, top, columns, rows);
    let mut distinct_owners = owners.clone();
    distinct_owners.sort_unstable();
    distinct_owners.dedup();

    let window_cells = (columns * rows) as f64;
    let mut picture: Option<Option<WindowPicture>> = None;
    let mut areas = Vec::new();
    let mut masked = vec![false; columns * rows];
    for owner in distinct_owners {
        if areas.len() >= MAX_COLLECTED_AREAS {
            break;
        }
        for (index, slot) in masked.iter_mut().enumerate() {
            *slot = taken[index] || owners[index] != owner;
        }
        while areas.len() < MAX_COLLECTED_AREAS {
            let Some((column, row, wide, high)) = largest_free_rectangle(&masked, columns, rows)
            else {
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
                    masked[r * columns + c] = true;
                    taken[r * columns + c] = true;
                }
            }
            let (x, y) = (
                left + column as i32 * UNREAD_CELL,
                top + row as i32 * UNREAD_CELL,
            );
            let (w, h) = (wide as i32 * UNREAD_CELL, high as i32 * UNREAD_CELL);
            let captured = picture.get_or_insert_with(|| {
                crate::capture::capture_window_bounded(handle)
                    .ok()
                    .map(|(image, rect, _)| (image, (rect.left, rect.top, rect.right, rect.bottom)))
            });
            if let Some((image, screen)) = captured
                && region_is_uniform(image, *screen, (x, y, x + w, y + h), UNIFORM_TOLERANCE)
            {
                continue;
            }
            let drawn_by = if owner != handle {
                let class = crate::win32_tree::class_name(windows::Win32::Foundation::HWND(
                    owner as *mut _,
                ));
                if class.is_empty() {
                    String::new()
                } else {
                    format!(", a {} window", short_class(&class))
                }
            } else {
                String::new()
            };
            areas.push((
                i64::from(w) * i64::from(h),
                format!("({x},{y}) size {w}x{h} in {window_label:?}{drawn_by}"),
            ));
        }
    }
    areas
}

/// Assigns each grid cell the handle of its innermost visible child window
/// (or `root` when no visible child covers the cell).
fn cell_owners(root: isize, left: i32, top: i32, columns: usize, rows: usize) -> Vec<isize> {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetWindowRect, IsWindowVisible,
    };

    let mut children: Vec<(i64, isize, RECT)> = Vec::new();
    unsafe extern "system" fn visit(hwnd: HWND, state: LPARAM) -> windows::core::BOOL {
        if unsafe { IsWindowVisible(hwnd).as_bool() } {
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                let area = i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top);
                let out = unsafe { &mut *(state.0 as *mut Vec<(i64, isize, RECT)>) };
                out.push((area, hwnd.0 as isize, rect));
            }
        }
        true.into()
    }
    let _ = unsafe {
        EnumChildWindows(
            Some(HWND(root as *mut _)),
            Some(visit),
            LPARAM(&mut children as *mut Vec<(i64, isize, RECT)> as isize),
        )
    };
    // Paint outer/larger windows first so inner/smaller children take precedence.
    children.sort_unstable_by_key(|child| std::cmp::Reverse(child.0));
    let mut owners = vec![root; columns * rows];
    for (_, hwnd, rect) in children {
        let cell = |value: i32, origin: i32, count: usize| {
            (((value - origin) / UNREAD_CELL).max(0) as usize).min(count)
        };
        let first_column = cell(rect.left, left, columns);
        let last_column = cell(rect.right - 1, left, columns.saturating_sub(1));
        let first_row = cell(rect.top, top, rows);
        let last_row = cell(rect.bottom - 1, top, rows.saturating_sub(1));
        if rect.right <= left || rect.bottom <= top || first_column >= columns || first_row >= rows
        {
            continue;
        }
        for row in first_row..=last_row.min(rows - 1) {
            for column in first_column..=last_column.min(columns - 1) {
                owners[row * columns + column] = hwnd;
            }
        }
    }
    owners
}

/// Returns whether the sampled interior pixels of `area` inside `image`
/// (which shows screen rect `screen`) share one uniform colour within `tolerance`.
fn region_is_uniform(
    image: &image::RgbaImage,
    screen: (i32, i32, i32, i32),
    area: (i32, i32, i32, i32),
    tolerance: u8,
) -> bool {
    let (width, height) = image.dimensions();
    let screen_w = (screen.2 - screen.0).max(1);
    let screen_h = (screen.3 - screen.1).max(1);
    let to_x = |x: i32| {
        ((f64::from(x - screen.0) * f64::from(width) / f64::from(screen_w))
            .round()
            .clamp(0.0, f64::from(width))) as u32
    };
    let to_y = |y: i32| {
        ((f64::from(y - screen.1) * f64::from(height) / f64::from(screen_h))
            .round()
            .clamp(0.0, f64::from(height))) as u32
    };
    let (mut x0, mut y0, mut x1, mut y1) = (to_x(area.0), to_y(area.1), to_x(area.2), to_y(area.3));
    if x1.saturating_sub(x0) > 8 && y1.saturating_sub(y0) > 8 {
        x0 += 2;
        y0 += 2;
        x1 -= 2;
        y1 -= 2;
    }
    if x1 <= x0 || y1 <= y0 {
        return true;
    }
    let first = image.get_pixel(x0, y0).0;
    let step = 2usize;
    for y in (y0..y1).step_by(step) {
        for x in (x0..x1).step_by(step) {
            let p = image.get_pixel(x, y).0;
            if p[0].abs_diff(first[0]) > tolerance
                || p[1].abs_diff(first[1]) > tolerance
                || p[2].abs_diff(first[2]) > tolerance
            {
                return false;
            }
        }
    }
    true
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

/// Marks container elements that hold no visible, non-frame element inside them.
/// Sorts candidate centers by X so each container only checks overlapping X ranges.
fn empty_containers(elements: &[uia::RawElement]) -> Vec<bool> {
    use windows::Win32::UI::Accessibility::{
        UIA_ButtonControlTypeId, UIA_CustomControlTypeId, UIA_DataGridControlTypeId,
        UIA_GroupControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
        UIA_ListControlTypeId, UIA_PaneControlTypeId, UIA_ScrollBarControlTypeId,
        UIA_TableControlTypeId, UIA_ThumbControlTypeId, UIA_TreeControlTypeId,
    };
    let is_container = |control_type: i32| {
        [
            UIA_PaneControlTypeId.0,
            UIA_TableControlTypeId.0,
            UIA_DataGridControlTypeId.0,
            UIA_ListControlTypeId.0,
            UIA_TreeControlTypeId.0,
            UIA_GroupControlTypeId.0,
            UIA_CustomControlTypeId.0,
        ]
        .contains(&control_type)
    };
    let area = |rect: &windows::Win32::Foundation::RECT| {
        i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top)
    };
    let frame_part = |container: &uia::RawElement, part: &uia::RawElement| {
        const EDGE: i32 = 24;
        let (outer, inner) = (container.rect, part.rect);
        let at_edge = inner.left - outer.left < EDGE
            || outer.right - inner.right < EDGE
            || inner.top - outer.top < EDGE
            || outer.bottom - inner.bottom < EDGE;
        [
            UIA_ScrollBarControlTypeId.0,
            UIA_ThumbControlTypeId.0,
            UIA_HeaderControlTypeId.0,
            UIA_HeaderItemControlTypeId.0,
        ]
        .contains(&part.control_type)
            || (part.control_type == UIA_ButtonControlTypeId.0 && at_edge)
    };
    let mut candidates: Vec<(i32, i32, i64, usize)> = elements
        .iter()
        .enumerate()
        .filter(|(_, other)| !other.is_offscreen && other.control_type != uia::WINDOW_CONTROL_TYPE)
        .map(|(index, other)| {
            let rect = other.rect;
            (
                rect.left + (rect.right - rect.left) / 2,
                rect.top + (rect.bottom - rect.top) / 2,
                area(&rect),
                index,
            )
        })
        .collect();
    candidates.sort_unstable_by_key(|&(cx, _, _, _)| cx);

    elements
        .iter()
        .enumerate()
        .map(|(index, element)| {
            if element.is_offscreen || !is_container(element.control_type) {
                return false;
            }
            let outer = element.rect;
            let outer_area = area(&outer);
            let start = candidates.partition_point(|&(cx, _, _, _)| cx < outer.left);
            let has_child = candidates[start..]
                .iter()
                .take_while(|&&(cx, _, _, _)| cx < outer.right)
                .any(|&(_, cy, inner_area, other_index)| {
                    other_index != index
                        && (outer.top..outer.bottom).contains(&cy)
                        && inner_area < outer_area
                        && !frame_part(element, &elements[other_index])
                });
            !has_child
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::Accessibility::{
        UIA_ButtonControlTypeId, UIA_PaneControlTypeId, UIA_ScrollBarControlTypeId,
    };

    fn el(control_type: i32, rect: (i32, i32, i32, i32), is_offscreen: bool) -> uia::RawElement {
        uia::RawElement {
            parent_index: None,
            runtime_id: Vec::new(),
            supported_actions: Vec::new(),
            control_type,
            name: String::new(),
            automation_id: String::new(),
            rect: RECT {
                left: rect.0,
                top: rect.1,
                right: rect.2,
                bottom: rect.3,
            },
            is_enabled: true,
            is_offscreen,
            has_keyboard_focus: false,
            is_modal: false,
            is_scrollable: false,
            scroll_position: state::ScrollPosition::default(),
            clickable_point: None,
            value: String::new(),
            placeholder: String::new(),
            states: Vec::new(),
            native_window: None,
            list_view: None,
        }
    }

    #[test]
    fn region_is_uniform_skips_blank_and_keeps_drawn_content() {
        let mut image = image::RgbaImage::from_pixel(200, 200, image::Rgba([255, 255, 255, 255]));
        // Draw a 1px border on the blank left region; interior stays uniform.
        for x in 0..100 {
            image.put_pixel(x, 0, image::Rgba([100, 100, 100, 255]));
        }
        assert!(region_is_uniform(
            &image,
            (0, 0, 200, 200),
            (0, 0, 100, 100),
            UNIFORM_TOLERANCE
        ));
        // Draw a bar inside the right region.
        for y in 20..30 {
            for x in 120..180 {
                image.put_pixel(x, y, image::Rgba([40, 80, 160, 255]));
            }
        }
        assert!(!region_is_uniform(
            &image,
            (0, 0, 200, 200),
            (100, 0, 200, 100),
            UNIFORM_TOLERANCE
        ));
    }

    #[test]
    fn empty_containers_ignores_frame_and_offscreen_children() {
        let elements = vec![
            // Empty pane with only a scrollbar and an edge button.
            el(UIA_PaneControlTypeId.0, (0, 0, 200, 200), false),
            el(UIA_ScrollBarControlTypeId.0, (180, 0, 200, 200), false),
            el(UIA_ButtonControlTypeId.0, (180, 0, 200, 20), false),
            // Pane with a real centered button.
            el(UIA_PaneControlTypeId.0, (300, 0, 500, 200), false),
            el(UIA_ButtonControlTypeId.0, (360, 80, 440, 120), false),
            // Pane with only an offscreen button.
            el(UIA_PaneControlTypeId.0, (600, 0, 800, 200), false),
            el(UIA_ButtonControlTypeId.0, (660, 80, 740, 120), true),
        ];
        let flags = empty_containers(&elements);
        assert_eq!(flags, vec![true, false, false, false, false, true, false]);
    }
}
