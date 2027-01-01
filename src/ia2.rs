//! Firefox DOM fallback through Microsoft Active Accessibility/IAccessible.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::IDispatch;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_DISPATCH, VT_I4, VariantToUInt32,
};
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, IAccessible, ROLE_SYSTEM_CHECKBUTTON,
    ROLE_SYSTEM_COMBOBOX, ROLE_SYSTEM_DOCUMENT, ROLE_SYSTEM_LINK, ROLE_SYSTEM_LISTITEM,
    ROLE_SYSTEM_MENUITEM, ROLE_SYSTEM_OUTLINEITEM, ROLE_SYSTEM_PAGETAB, ROLE_SYSTEM_PUSHBUTTON,
    ROLE_SYSTEM_RADIOBUTTON, ROLE_SYSTEM_STATICTEXT, ROLE_SYSTEM_TEXT,
};
use windows::Win32::UI::WindowsAndMessaging::{OBJID_CLIENT, STATE_SYSTEM_FOCUSED};
use windows::core::{AgileReference, IUnknown, Interface};

const STATE_SYSTEM_UNAVAILABLE: u32 = 0x1;
const STATE_SYSTEM_INVISIBLE: u32 = 0x8000;
const STATE_SYSTEM_OFFSCREEN: u32 = 0x10000;
const STATE_SYSTEM_FOCUSABLE: u32 = 0x100000;
const MAX_NODES: usize = 5_000;
const MAX_DEPTH: usize = 128;

pub(crate) type Target = Arc<AgileReference<IAccessible>>;

struct WalkBudget {
    visited: usize,
    deadline: Instant,
    truncated: bool,
}

impl WalkBudget {
    fn visit(&mut self, depth: usize) -> bool {
        if self.visited >= MAX_NODES || depth >= MAX_DEPTH || Instant::now() >= self.deadline {
            self.truncated = true;
            false
        } else {
            self.visited += 1;
            true
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ia2Element {
    pub name: String,
    pub control_type: String,
    pub rect: RECT,
    pub interactive: bool,
    pub enabled: bool,
    pub offscreen: bool,
    pub focused: bool,
    pub(crate) target: Option<Target>,
    pub(crate) has_default_action: bool,
}

#[derive(Debug, Default)]
pub struct Ia2Result {
    pub dom_bounds: Option<RECT>,
    pub elements: Vec<Ia2Element>,
    pub truncated: bool,
}

impl Ia2Element {
    pub(crate) fn is_visible(&self) -> bool {
        !self.offscreen && self.rect.right > self.rect.left && self.rect.bottom > self.rect.top
    }
}

impl Ia2Result {
    /// Whether a page was read that can stand in for the window's other
    /// controls. An empty page, or a walk cut short before one, cannot.
    pub(crate) fn has_page(&self) -> bool {
        self.dom_bounds.is_some() && self.elements.iter().any(Ia2Element::is_visible)
    }
}

#[test]
fn only_a_page_that_shows_something_replaces_the_window() {
    let bounds = RECT {
        left: 0,
        top: 0,
        right: 100,
        bottom: 100,
    };
    let page = |offscreen, rect| Ia2Result {
        dom_bounds: Some(bounds),
        elements: vec![Ia2Element {
            name: "text".into(),
            control_type: "Text".into(),
            rect,
            interactive: false,
            enabled: true,
            offscreen,
            focused: false,
            target: None,
            has_default_action: false,
        }],
        truncated: false,
    };
    assert!(page(false, bounds).has_page());
    assert!(!page(true, bounds).has_page());
    assert!(!page(false, RECT::default()).has_page());
    assert!(
        !Ia2Result {
            dom_bounds: Some(bounds),
            ..Default::default()
        }
        .has_page()
    );
    assert!(
        !Ia2Result {
            truncated: true,
            ..Default::default()
        }
        .has_page()
    );
}

fn variant_i4(value: i32) -> VARIANT {
    let mut variant = VARIANT::default();
    variant.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_I4,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { lVal: value },
    });
    variant
}

fn variant_type(variant: &VARIANT) -> windows::Win32::System::Variant::VARENUM {
    unsafe { variant.Anonymous.Anonymous.vt }
}

fn dispatch_from_variant(variant: &VARIANT) -> Option<IDispatch> {
    if variant_type(variant) != VT_DISPATCH {
        return None;
    }
    unsafe {
        let dispatch = &variant.Anonymous.Anonymous.Anonymous.pdispVal;
        dispatch.as_ref().cloned()
    }
}

fn role_name(role: u32, state: u32) -> &'static str {
    match role {
        ROLE_SYSTEM_CHECKBUTTON => "checkbox",
        ROLE_SYSTEM_COMBOBOX => "combobox",
        ROLE_SYSTEM_DOCUMENT => "document",
        ROLE_SYSTEM_LINK => "hyperlink",
        ROLE_SYSTEM_LISTITEM => "listitem",
        ROLE_SYSTEM_MENUITEM => "menuitem",
        ROLE_SYSTEM_OUTLINEITEM => "treeitem",
        ROLE_SYSTEM_PAGETAB => "tabitem",
        ROLE_SYSTEM_PUSHBUTTON => "button",
        ROLE_SYSTEM_RADIOBUTTON => "radiobutton",
        ROLE_SYSTEM_TEXT if state & STATE_SYSTEM_FOCUSABLE != 0 => "edit",
        ROLE_SYSTEM_STATICTEXT | ROLE_SYSTEM_TEXT => "text",
        _ => "control",
    }
}

fn is_interactive(role: u32, state: u32) -> bool {
    matches!(
        role,
        ROLE_SYSTEM_CHECKBUTTON
            | ROLE_SYSTEM_COMBOBOX
            | ROLE_SYSTEM_LINK
            | ROLE_SYSTEM_LISTITEM
            | ROLE_SYSTEM_MENUITEM
            | ROLE_SYSTEM_OUTLINEITEM
            | ROLE_SYSTEM_PAGETAB
            | ROLE_SYSTEM_PUSHBUTTON
            | ROLE_SYSTEM_RADIOBUTTON
    ) || (role == ROLE_SYSTEM_TEXT && state & STATE_SYSTEM_FOCUSABLE != 0)
}

unsafe fn read_element(accessible: &IAccessible, child: &VARIANT) -> Option<(Ia2Element, u32)> {
    unsafe {
        let role = accessible
            .get_accRole(child)
            .ok()
            .and_then(|variant| VariantToUInt32(&variant).ok())?;
        let state = accessible
            .get_accState(child)
            .ok()
            .and_then(|variant| VariantToUInt32(&variant).ok())
            .unwrap_or(0);
        let name = accessible
            .get_accName(child)
            .map(|name| name.to_string())
            .unwrap_or_default();
        let mut left = 0;
        let mut top = 0;
        let mut width = 0;
        let mut height = 0;
        accessible
            .accLocation(&mut left, &mut top, &mut width, &mut height, child)
            .ok()?;
        Some((
            Ia2Element {
                name,
                control_type: role_name(role, state).into(),
                rect: RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + height,
                },
                interactive: is_interactive(role, state),
                enabled: state & STATE_SYSTEM_UNAVAILABLE == 0,
                offscreen: state & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN) != 0,
                focused: state & STATE_SYSTEM_FOCUSED != 0,
                target: None,
                has_default_action: false,
            },
            role,
        ))
    }
}

unsafe fn walk(
    accessible: &IAccessible,
    child: &VARIANT,
    in_document: bool,
    result: &mut Ia2Result,
    budget: &mut WalkBudget,
    depth: usize,
    retain_targets: bool,
) {
    if !budget.visit(depth) {
        return;
    }
    let Some((mut element, role)) = (unsafe { read_element(accessible, child) }) else {
        return;
    };
    let is_self =
        variant_type(child) == VT_I4 && unsafe { child.Anonymous.Anonymous.Anonymous.lVal } == 0;
    let in_document = in_document || role == ROLE_SYSTEM_DOCUMENT;
    if role == ROLE_SYSTEM_DOCUMENT && result.dom_bounds.is_none() {
        result.dom_bounds = Some(element.rect);
    }
    if in_document
        && role != ROLE_SYSTEM_DOCUMENT
        && (element.interactive || !element.name.trim().is_empty())
    {
        // Firefox exposes actionable DOM controls as objects. A simple MSAA
        // child index can be reused by its parent, so do not retain it as a target.
        if retain_targets && is_self && element.interactive && element.enabled && !element.offscreen
        {
            element.target = AgileReference::new(accessible).ok().map(Arc::new);
            element.has_default_action = element.target.is_some() && has_default_action(accessible);
        }
        result.elements.push(element);
    }

    if !is_self {
        return;
    }
    let count = unsafe { accessible.accChildCount() }.unwrap_or(0).max(0) as usize;
    if count == 0 {
        return;
    }
    let limit = count.min(MAX_NODES.saturating_sub(budget.visited));
    result.truncated |= limit < count;
    let mut children = vec![VARIANT::default(); limit];
    let mut obtained = 0;
    if unsafe { AccessibleChildren(accessible, 0, &mut children, &mut obtained) }.is_err() {
        return;
    }
    for child_variant in children.iter().take(obtained.max(0) as usize) {
        if let Some(dispatch) = dispatch_from_variant(child_variant) {
            if let Ok(child_accessible) = dispatch.cast::<IAccessible>() {
                unsafe {
                    walk(
                        &child_accessible,
                        &variant_i4(0),
                        in_document,
                        result,
                        budget,
                        depth + 1,
                        retain_targets,
                    )
                };
            }
        } else if variant_type(child_variant) == VT_I4 {
            unsafe {
                walk(
                    accessible,
                    child_variant,
                    in_document,
                    result,
                    budget,
                    depth + 1,
                    retain_targets,
                )
            };
        }
        if budget.truncated {
            break;
        }
    }
}

pub fn walk_firefox(hwnd: HWND) -> Result<Ia2Result, String> {
    walk_firefox_with_deadline(hwnd, Instant::now() + Duration::from_secs(2), true)
}

pub(crate) fn walk_firefox_with_deadline(
    hwnd: HWND,
    deadline: Instant,
    retain_targets: bool,
) -> Result<Ia2Result, String> {
    if Instant::now() >= deadline {
        return Ok(Ia2Result {
            truncated: true,
            ..Default::default()
        });
    }
    crate::uia::ensure_com_initialized()?;
    let accessible = accessible_root(hwnd)
        .map_err(|error| format!("AccessibleObjectFromWindow failed: {error}"))?;
    unsafe {
        let mut result = Ia2Result::default();
        let mut budget = WalkBudget {
            visited: 0,
            deadline,
            truncated: false,
        };
        walk(
            &accessible,
            &variant_i4(0),
            false,
            &mut result,
            &mut budget,
            0,
            retain_targets,
        );
        result.truncated |= budget.truncated;
        Ok(result)
    }
}

/// XTPGrid exposes column headers and rows as dispatch children. Cells
/// are simple, one-based MSAA children, not HWNDs or actionable elements.
/// Each row comes with the part of the screen it says it takes, if any.
pub(crate) fn grid_rows(hwnd: HWND) -> Option<Vec<(String, Option<RECT>)>> {
    use windows::Win32::UI::Accessibility::{ROLE_SYSTEM_COLUMNHEADER, ROLE_SYSTEM_ROW};
    use windows::Win32::UI::WindowsAndMessaging::STATE_SYSTEM_PROTECTED;
    crate::uia::ensure_com_initialized().ok()?;
    let root = accessible_root(hwnd).ok()?;
    let deadline = Instant::now() + Duration::from_millis(350);
    let mut headers = Vec::new();
    let mut rows = Vec::new();
    unsafe {
        let n = usize::try_from(root.accChildCount().ok()?).ok()?;
        if n > 128 {
            return None;
        }
        if n == 0 {
            return Some(rows);
        }
        let mut children = vec![VARIANT::default(); n];
        let mut got = 0;
        AccessibleChildren(&root, 0, &mut children, &mut got).ok()?;
        if got as usize != n {
            return None;
        }
        for child in &children {
            let item = dispatch_from_variant(child)?.cast::<IAccessible>().ok()?;
            let role = VariantToUInt32(&item.get_accRole(&variant_i4(0)).ok()?).ok()?;
            if role != ROLE_SYSTEM_COLUMNHEADER && role != ROLE_SYSTEM_ROW {
                return None;
            }
            let count = item.accChildCount().ok()?;
            if !(1..=32).contains(&count) {
                return None;
            }
            let mut cells = Vec::new();
            for i in 1..=count {
                if Instant::now() >= deadline {
                    return None;
                }
                let id = variant_i4(i);
                if let Ok(state) = item.get_accState(&id)
                    && VariantToUInt32(&state).ok()? & STATE_SYSTEM_PROTECTED != 0
                {
                    return None;
                }
                let cell = item
                    .get_accName(&id)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                cells.push(cell);
            }
            if role == ROLE_SYSTEM_COLUMNHEADER {
                headers = cells;
            } else {
                if cells.iter().all(String::is_empty) {
                    return None;
                }
                let (mut left, mut top, mut width, mut height) = (0, 0, 0, 0);
                let place = item
                    .accLocation(&mut left, &mut top, &mut width, &mut height, &variant_i4(0))
                    .is_ok()
                    .then_some(RECT {
                        left,
                        top,
                        right: left + width,
                        bottom: top + height,
                    });
                rows.push((grid_line(&headers, &cells), place));
            }
        }
    }
    Some(rows)
}

fn grid_line(headers: &[String], cells: &[String]) -> String {
    cells
        .iter()
        .enumerate()
        .map(
            |(i, cell)| match headers.get(i).filter(|s| !s.trim().is_empty()) {
                Some(label) => format!("{label}={cell}"),
                None => format!("col{}={cell}", i + 1),
            },
        )
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn grid_columns_do_not_shift_when_headers_or_cells_are_missing() {
    assert_eq!(
        grid_line(
            &["Item".into(), "".into()],
            &["A".into(), "".into(), "0.7".into()]
        ),
        "Item=A | col2= | col3=0.7"
    );
}

fn accessible_root(hwnd: HWND) -> windows::core::Result<IAccessible> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        AccessibleObjectFromWindow(hwnd, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut raw)?;
        if raw.is_null() {
            return Err(windows::Win32::Foundation::E_POINTER.into());
        }
        Ok(IAccessible::from_raw(raw))
    }
}

/// What the window `hwnd` itself says is at a screen point inside it, whatever
/// covers it: an object and the id of its child meant, 0 for itself. `None`
/// when that is nothing but the window.
pub(crate) fn hit_in_window(hwnd: HWND, x: i32, y: i32) -> Option<(IAccessible, i32)> {
    let window = accessible_root(hwnd).ok()?;
    let hit = unsafe { window.accHitTest(x, y) }.ok()?;
    if let Some(object) = dispatch_from_variant(&hit) {
        return Some((object.cast().ok()?, 0));
    }
    let child = i32::try_from(&hit).ok().filter(|child| *child != 0)?;
    Some((window, child))
}

pub(crate) fn matches_point(node: &crate::state::ElementNode, x: i32, y: i32) -> bool {
    fn hit_test(node: &crate::state::ElementNode, x: i32, y: i32) -> windows::core::Result<bool> {
        let Some(reference) = &node.ia2_target else {
            return Ok(false);
        };
        let target = reference.resolve()?;
        let state = live_state(&target)?;
        if !can_act(state) || !matches_identity(&target, node, state) {
            return Ok(false);
        }
        let identity = target.cast::<IUnknown>()?;
        let mut current = accessible_root(HWND(node.owner_handle as *mut _))?;
        for _ in 0..MAX_DEPTH {
            let hit = unsafe { current.accHitTest(x, y)? };
            if current.cast::<IUnknown>()? == identity {
                return Ok(variant_type(&hit) == VT_I4 || variant_type(&hit) == VT_DISPATCH);
            }
            let Some(child) = dispatch_from_variant(&hit) else {
                return Ok(false);
            };
            current = child.cast()?;
        }
        Ok(false)
    }
    crate::uia::ensure_com_initialized().is_ok() && hit_test(node, x, y).unwrap_or(false)
}

pub(crate) fn live_state(accessible: &IAccessible) -> windows::core::Result<u32> {
    unsafe { VariantToUInt32(&accessible.get_accState(&variant_i4(0))?) }
}

pub(crate) fn can_act(state: u32) -> bool {
    state & (STATE_SYSTEM_UNAVAILABLE | STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN) == 0
}

pub(crate) fn matches_identity(
    accessible: &IAccessible,
    node: &crate::state::ElementNode,
    state: u32,
) -> bool {
    let child = variant_i4(0);
    let role = unsafe {
        accessible
            .get_accRole(&child)
            .and_then(|role| VariantToUInt32(&role))
    };
    role.is_ok_and(|role| role_name(role, state) == node.control_type)
        && unsafe { accessible.get_accName(&child) }.unwrap_or_default() == node.name
}

pub(crate) fn has_default_action(accessible: &IAccessible) -> bool {
    unsafe { accessible.get_accDefaultAction(&variant_i4(0)) }.is_ok_and(|name| !name.is_empty())
}

pub(crate) fn invoke(accessible: &IAccessible) -> windows::core::Result<()> {
    unsafe { accessible.accDoDefaultAction(&variant_i4(0)) }
}

pub(crate) fn read_value(accessible: &IAccessible) -> windows::core::Result<String> {
    unsafe { accessible.get_accValue(&variant_i4(0)) }.map(|value| value.to_string())
}

pub(crate) fn write_value(
    accessible: &IAccessible,
    value: &windows::core::BSTR,
) -> windows::core::Result<()> {
    unsafe { accessible.put_accValue(&variant_i4(0), value) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unnamed_nodes_depth_and_deadline_are_bounded() {
        let mut budget = WalkBudget {
            visited: 0,
            deadline: Instant::now() + Duration::from_secs(1),
            truncated: false,
        };
        for _ in 0..MAX_NODES {
            assert!(budget.visit(0));
        }
        assert!(!budget.visit(0));
        budget.visited = 0;
        assert!(!budget.visit(MAX_DEPTH));
        budget.deadline = Instant::now();
        assert!(!budget.visit(0));
    }
}
