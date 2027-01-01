//! UIA (UI Automation) COM wrapper used by the `Snapshot`/`WaitFor` tools.
//!
//! Snapshot caches browser DOM subtrees in bulk and walks other windows
//! level by level so slow providers can return partial results. Both paths
//! cache the properties and patterns used to read each element.
//!
//! COM must be initialized MTA (`COINIT_MULTITHREADED`) on the calling
//! thread before any function here is used; see [`ensure_com_initialized`].

use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, POINT, RECT, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_ARRAY, VT_BOOL, VT_BSTR, VT_I4, VT_R8, VariantToBoolean,
};
use windows::Win32::UI::Accessibility::*;
use windows::core::{Interface, Result as WinResult};

use crate::state::SupportedAction;

pub(crate) mod changes;

/// A UI element read from the UIA cache after a `FindAllBuildCache` call.
/// Every field here is a `Cached*` read — no COM round trip per field.
#[derive(Debug, Clone)]
pub struct RawElement {
    pub parent_index: Option<usize>,
    pub runtime_id: Vec<i32>,
    pub supported_actions: Vec<crate::state::SupportedAction>,
    pub control_type: i32,
    pub name: String,
    pub automation_id: String,
    pub rect: RECT,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub has_keyboard_focus: bool,
    /// Only meaningful when `control_type == UIA_WindowControlTypeId`.
    pub is_modal: bool,
    /// The provider's own clickable point, when it supplies one. Preferred
    /// over the bounding rectangle's geometric center, which lands outside
    /// the control for non-rectangular shapes and for containers whose
    /// middle is covered by a child.
    pub clickable_point: Option<(i32, i32)>,
    /// Whether the provider can scroll on either axis.
    pub is_scrollable: bool,
    pub scroll_position: crate::state::ScrollPosition,
    /// `ValuePattern.Value`, cut to [`MAX_VALUE_CHARS`]: what an input field
    /// holds, which its `Name` (the field's label) does not say. Empty for a
    /// password field.
    pub value: String,
    /// What the control is set to: `checked`, `selected`, `expanded` and so on.
    pub states: Vec<&'static str>,
    /// The control's own window, when it was read through window messages
    /// because UI Automation could not read it (see `win32_tree`).
    pub native_window: Option<isize>,
    /// The list view whose row this is, when UI Automation gave the row no
    /// name and it was named from the list view's own text (see `list_view`).
    pub list_view: Option<isize>,
}

impl RawElement {
    pub(crate) fn is_interactive(&self) -> bool {
        INTERACTIVE_CONTROL_TYPES.contains(&self.control_type) || !self.supported_actions.is_empty()
    }
}

/// Longest value kept per element. Values are read to report what changed,
/// not to transfer documents.
pub const MAX_VALUE_CHARS: usize = 200;

thread_local! {
    static COM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

/// Initializes COM as MTA on the current thread, once. Safe to call
/// repeatedly (including from multiple functions on the same thread).
pub fn ensure_com_initialized() -> Result<(), String> {
    COM_INITIALIZED.with(|initialized| {
        if initialized.get() {
            return Ok(());
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            initialized.set(true);
            Ok(())
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    })
}

/// COM initialized as MTA for as long as the guard lives, for a short-lived
/// worker thread. [`ensure_com_initialized`] is for threads that live on and
/// never uninitialize; a worker that exits should.
pub struct ComApartment(());

impl ComApartment {
    pub fn enter() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self(()))
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Loads UI Automation on a thread that keeps the process's multithreaded
/// apartment open for as long as the server runs.
///
/// Every walk runs on a thread of its own, and the first one in a process
/// paid for loading UI Automation and its providers, about half a second,
/// which was enough to put the first scan over its time. With an apartment
/// that stays open, what was loaded stays loaded between calls too.
pub fn prefetch_ui_automation() {
    std::thread::spawn(|| {
        if ensure_com_initialized().is_err() {
            return;
        }
        if let Ok(automation) = create_automation() {
            unsafe {
                if let (Ok(root), Ok(condition)) = (
                    automation.GetRootElement(),
                    automation.CreateTrueCondition(),
                ) {
                    let _ = root.FindAll(TreeScope_Children, &condition);
                }
            }
        }
        loop {
            std::thread::park();
        }
    });
}

/// How long a connection to a provider, and one call into it, may take before
/// UI Automation gives up on it. A slow provider still needs seconds for a
/// whole subtree; a hung one is what these stop.
const CONNECTION_TIMEOUT_MS: u32 = 2_000;
const TRANSACTION_TIMEOUT_MS: u32 = 20_000;

/// Creates the UI Automation client every tool uses.
///
/// `AutoSetFocus` is off. Left at its default, each control pattern call first
/// sets focus to its target, which brings the target's window in front of
/// whatever the user is doing.
///
/// `CUIAutomation8` rather than `CUIAutomation`: the older object has no
/// `IUIAutomation2`, so neither that setting nor a timeout can be applied to it
/// and a call into a hung window never returns.
pub fn create_automation() -> WinResult<IUIAutomation> {
    unsafe {
        let automation: IUIAutomation2 =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        automation.SetAutoSetFocus(false)?;
        automation.SetConnectionTimeout(CONNECTION_TIMEOUT_MS)?;
        automation.SetTransactionTimeout(TRANSACTION_TIMEOUT_MS)?;
        automation.cast()
    }
}

/// Bounds how long the next calls into a provider may take.
/// The name UI Automation gives a top-level window. Snapshot shows a window
/// without a title by it: a menu's popup carries the name of its menu.
pub fn window_root_name(handle: isize) -> Option<String> {
    ensure_com_initialized().ok()?;
    if !crate::window::is_responding(handle, Duration::from_millis(300)) {
        return None;
    }
    let automation = create_automation().ok()?;
    let element = unsafe { automation.ElementFromHandle(HWND(handle as *mut _)) }.ok()?;
    let name = unsafe { element.CurrentName() }.ok()?.to_string();
    (!name.trim().is_empty()).then_some(name)
}

pub fn set_transaction_timeout(automation: &IUIAutomation, timeout: Duration) -> WinResult<()> {
    let millis = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
    unsafe {
        automation
            .cast::<IUIAutomation2>()?
            .SetTransactionTimeout(millis)
    }
}

/// A short scan also has to bound connection setup with a new provider.
pub(crate) fn set_scan_timeouts(
    automation: &IUIAutomation,
    remaining: Duration,
    grace: Duration,
) -> WinResult<()> {
    let connection_ms = remaining
        .as_millis()
        .clamp(1, CONNECTION_TIMEOUT_MS as u128) as u32;
    let transaction_ms = remaining.max(grace).as_millis().clamp(1, u32::MAX as u128) as u32;
    unsafe {
        let automation = automation.cast::<IUIAutomation2>()?;
        automation.SetConnectionTimeout(connection_ms)?;
        automation.SetTransactionTimeout(transaction_ms)
    }
}

/// Control-type ids considered "interactive" (docs/SPEC.md §6 item 4):
/// Button/CheckBox/ComboBox/Edit/Hyperlink/ListItem/MenuItem/RadioButton/
/// TabItem/TreeItem/SplitButton, table rows and headers, and numeric controls.
pub const INTERACTIVE_CONTROL_TYPES: &[i32] = &[
    UIA_ButtonControlTypeId.0,
    UIA_CheckBoxControlTypeId.0,
    UIA_ComboBoxControlTypeId.0,
    UIA_EditControlTypeId.0,
    UIA_HyperlinkControlTypeId.0,
    UIA_ListItemControlTypeId.0,
    UIA_MenuItemControlTypeId.0,
    UIA_RadioButtonControlTypeId.0,
    UIA_TabItemControlTypeId.0,
    UIA_TreeItemControlTypeId.0,
    UIA_SplitButtonControlTypeId.0,
    UIA_SliderControlTypeId.0,
    UIA_DataItemControlTypeId.0,
    UIA_HeaderItemControlTypeId.0,
    UIA_SpinnerControlTypeId.0,
];

const ACTION_AVAILABILITY: [(UIA_PROPERTY_ID, SupportedAction); 4] = [
    (
        UIA_IsInvokePatternAvailablePropertyId,
        SupportedAction::Invoke,
    ),
    (
        UIA_IsSelectionItemPatternAvailablePropertyId,
        SupportedAction::SelectionItem,
    ),
    (
        UIA_IsTogglePatternAvailablePropertyId,
        SupportedAction::Toggle,
    ),
    (
        UIA_IsExpandCollapsePatternAvailablePropertyId,
        SupportedAction::ExpandCollapse,
    ),
];

pub const WINDOW_CONTROL_TYPE: i32 = UIA_WindowControlTypeId.0;
pub const DOCUMENT_CONTROL_TYPE: i32 = UIA_DocumentControlTypeId.0;
pub const TITLE_BAR_CONTROL_TYPE: i32 = UIA_TitleBarControlTypeId.0;

/// Lower-cased display name for a `UIA_*ControlTypeId` value, used to render
/// UI Tree lines (`(x,y) controltype "name" [action: ...]`).
#[allow(non_upper_case_globals)] // matching the windows crate's UIA_*ControlTypeId consts
pub fn control_type_name(control_type: i32) -> String {
    let id = UIA_CONTROLTYPE_ID(control_type);
    let name = match id {
        UIA_ButtonControlTypeId => "button",
        UIA_CalendarControlTypeId => "calendar",
        UIA_CheckBoxControlTypeId => "checkbox",
        UIA_ComboBoxControlTypeId => "combobox",
        UIA_EditControlTypeId => "edit",
        UIA_HyperlinkControlTypeId => "hyperlink",
        UIA_ImageControlTypeId => "image",
        UIA_ListItemControlTypeId => "listitem",
        UIA_ListControlTypeId => "list",
        UIA_MenuBarControlTypeId => "menubar",
        UIA_MenuControlTypeId => "menu",
        UIA_MenuItemControlTypeId => "menuitem",
        UIA_ProgressBarControlTypeId => "progressbar",
        UIA_RadioButtonControlTypeId => "radiobutton",
        UIA_ScrollBarControlTypeId => "scrollbar",
        UIA_SliderControlTypeId => "slider",
        UIA_SpinnerControlTypeId => "spinner",
        UIA_StatusBarControlTypeId => "statusbar",
        UIA_TabControlTypeId => "tab",
        UIA_TabItemControlTypeId => "tabitem",
        UIA_TextControlTypeId => "text",
        UIA_ToolBarControlTypeId => "toolbar",
        UIA_ToolTipControlTypeId => "tooltip",
        UIA_TreeControlTypeId => "tree",
        UIA_TreeItemControlTypeId => "treeitem",
        UIA_CustomControlTypeId => "custom",
        UIA_GroupControlTypeId => "group",
        UIA_ThumbControlTypeId => "thumb",
        UIA_DataGridControlTypeId => "datagrid",
        UIA_DataItemControlTypeId => "dataitem",
        UIA_DocumentControlTypeId => "document",
        UIA_SplitButtonControlTypeId => "splitbutton",
        UIA_WindowControlTypeId => "window",
        UIA_PaneControlTypeId => "pane",
        UIA_HeaderControlTypeId => "header",
        UIA_HeaderItemControlTypeId => "headeritem",
        UIA_TableControlTypeId => "table",
        UIA_TitleBarControlTypeId => "titlebar",
        UIA_SeparatorControlTypeId => "separator",
        UIA_SemanticZoomControlTypeId => "semanticzoom",
        UIA_AppBarControlTypeId => "appbar",
        _ => "control",
    };
    name.to_string()
}

/// Builds a `VARIANT` holding a `VT_I4` value (used for property conditions).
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

/// Builds a `VARIANT` holding an array of `VT_I4`, the type of a runtime id.
fn variant_i4_array(values: &[i32]) -> VARIANT {
    let mut variant = VARIANT::default();
    unsafe {
        let array = SafeArrayCreateVector(VT_I4, 0, values.len() as u32);
        let mut data = std::ptr::null_mut();
        if !array.is_null() && SafeArrayAccessData(array, &mut data).is_ok() {
            std::ptr::copy_nonoverlapping(values.as_ptr(), data.cast::<i32>(), values.len());
            let _ = SafeArrayUnaccessData(array);
        }
        variant.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
            vt: VT_ARRAY | VT_I4,
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: VARIANT_0_0_0 { parray: array },
        });
    }
    variant
}

/// Builds a `VARIANT` holding a `VT_BOOL` value (used for property conditions).
pub(crate) fn variant_bool(value: bool) -> VARIANT {
    let mut variant = VARIANT::default();
    variant.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_BOOL,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 {
            boolVal: if value { VARIANT_TRUE } else { VARIANT_FALSE },
        },
    });
    variant
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadMode {
    Snapshot,
    TextPoll,
    ElementPoll,
}

/// Requests only the fields used by this reader. Element waits still use
/// layout and modal/scroll patterns to recognize the same controls as Snapshot.
pub(crate) fn build_cache_request(
    automation: &IUIAutomation,
    mode: ReadMode,
) -> WinResult<IUIAutomationCacheRequest> {
    let cache = unsafe { automation.CreateCacheRequest()? };
    unsafe {
        // Every read is a cached one, so the elements need no live reference
        // back to their provider. Marshaling one per element cost ~20% of a
        // whole-desktop sweep.
        cache.SetAutomationElementMode(AutomationElementMode_None)?;
        cache.SetTreeScope(TreeScope_Subtree)?;
        cache.SetTreeFilter(&automation.RawViewCondition()?)?;
        for property in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_RuntimeIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_ClickablePointPropertyId,
            UIA_WindowIsModalPropertyId,
            UIA_ScrollVerticallyScrollablePropertyId,
            UIA_ScrollHorizontallyScrollablePropertyId,
            UIA_ScrollVerticalScrollPercentPropertyId,
            UIA_ScrollHorizontalScrollPercentPropertyId,
        ] {
            cache.AddProperty(property)?;
        }
        for pattern in [UIA_ScrollPatternId, UIA_WindowPatternId] {
            cache.AddPattern(pattern)?;
        }
        if mode != ReadMode::ElementPoll {
            for property in [
                UIA_AutomationIdPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_ValueValuePropertyId,
                UIA_RangeValueValuePropertyId,
                UIA_RangeValueMinimumPropertyId,
                UIA_RangeValueMaximumPropertyId,
                UIA_IsPasswordPropertyId,
            ] {
                cache.AddProperty(property)?;
            }
            cache.AddPattern(UIA_RangeValuePatternId)?;
        }
        if mode == ReadMode::Snapshot {
            for property in [
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
            ] {
                cache.AddProperty(property)?;
            }
            for pattern in [
                UIA_InvokePatternId,
                UIA_TogglePatternId,
                UIA_SelectionItemPatternId,
                UIA_ExpandCollapsePatternId,
            ] {
                cache.AddPattern(pattern)?;
            }
        }
        for (property, _) in ACTION_AVAILABILITY {
            cache.AddProperty(property)?;
        }
    }
    Ok(cache)
}

/// Control types that carry information the caller reads but does not click:
/// a calculator's result, a dialog's message, a status line, a field's label.
///
/// Without these a capture can show every button in a window and none of what
/// the window is telling the user — which is most of what a caller needs in
/// order to decide which button to press.
pub const INFORMATIVE_CONTROL_TYPES: &[i32] = &[
    UIA_TextControlTypeId.0,
    UIA_StatusBarControlTypeId.0,
    UIA_ProgressBarControlTypeId.0,
];

/// Whether a cached node belongs in the normal (non-DOM) window report.
fn is_listed(element: &IUIAutomationElement, role: i32, text: bool) -> bool {
    INTERACTIVE_CONTROL_TYPES.contains(&role)
        || role == WINDOW_CONTROL_TYPE
        || text && INFORMATIVE_CONTROL_TYPES.contains(&role)
        || unsafe {
            element
                .GetCachedPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                .is_ok()
        }
        || [UIA_CustomControlTypeId.0, UIA_PaneControlTypeId.0].contains(&role)
            && ACTION_AVAILABILITY
                .iter()
                .any(|(property, _)| cached_flag(element, *property))
}

fn cached_flag(element: &IUIAutomationElement, property: UIA_PROPERTY_ID) -> bool {
    unsafe {
        element
            .GetCachedPropertyValue(property)
            .and_then(|value| VariantToBoolean(&value))
            .is_ok_and(|value| value.as_bool())
    }
}

/// Reads every `Cached*` member of `element` into a [`RawElement`]. Each
/// property read is independently best-effort (defaults on failure) so one
/// missing property doesn't drop the whole element.
unsafe fn read_element(element: &IUIAutomationElement, mode: ReadMode) -> RawElement {
    unsafe {
        let control_type = element.CachedControlType().map(|c| c.0).unwrap_or_default();
        let name = element
            .CachedName()
            .map(|b| b.to_string())
            .unwrap_or_default();
        let automation_id = if mode != ReadMode::ElementPoll {
            element
                .CachedAutomationId()
                .map(|b| b.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let rect = element.CachedBoundingRectangle().unwrap_or_default();
        let is_enabled = element
            .CachedIsEnabled()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let is_offscreen = element
            .CachedIsOffscreen()
            .map(|b| b.as_bool())
            .unwrap_or(true);
        let has_keyboard_focus = mode != ReadMode::ElementPoll
            && element
                .CachedHasKeyboardFocus()
                .is_ok_and(|focus| focus.as_bool());

        let is_modal = if control_type == WINDOW_CONTROL_TYPE {
            element
                .GetCachedPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId)
                .ok()
                .and_then(|pattern| pattern.CachedIsModal().ok())
                .map(|b| b.as_bool())
                .unwrap_or(false)
        } else {
            false
        };

        let scroll_pattern = element
            .GetCachedPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            .ok();
        let mut scroll_position = crate::state::ScrollPosition::default();
        let mut is_scrollable = false;
        if let Some(pattern) = scroll_pattern {
            let vertical = pattern
                .CachedVerticallyScrollable()
                .is_ok_and(|flag| flag.as_bool());
            let horizontal = pattern
                .CachedHorizontallyScrollable()
                .is_ok_and(|flag| flag.as_bool());
            is_scrollable = vertical || horizontal;
            if vertical {
                scroll_position.vertical = pattern
                    .CachedVerticalScrollPercent()
                    .ok()
                    .filter(|percent| (0.0..=100.0).contains(percent));
            }
            if horizontal {
                scroll_position.horizontal = pattern
                    .CachedHorizontalScrollPercent()
                    .ok()
                    .filter(|percent| (0.0..=100.0).contains(percent));
            }
        }

        let (runtime_id, supported_actions, states) = if mode == ReadMode::Snapshot {
            read_action_details(element)
        } else if !INTERACTIVE_CONTROL_TYPES.contains(&control_type) {
            let actions = ACTION_AVAILABILITY
                .into_iter()
                .filter(|(property, _)| cached_flag(element, *property))
                .map(|(_, action)| action)
                .collect();
            (Vec::new(), actions, Vec::new())
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        // An unreadable flag counts as a password.
        let read_value = mode != ReadMode::ElementPoll
            && element
                .CachedIsPassword()
                .is_ok_and(|secret| !secret.as_bool());

        // The clickable point is read from the cache rather than through
        // `GetClickablePoint`, a live cross-process call measured at ~12ms per
        // element — most of a foreground capture's cost, for a value most
        // providers do not even supply. It is still only used where the
        // geometric center is in doubt (see `needs_clickable_point`).
        let clickable_point = if needs_clickable_point(control_type, &rect) {
            cached_clickable_point(element)
        } else {
            None
        };

        RawElement {
            parent_index: None,
            runtime_id,
            supported_actions,
            control_type,
            name,
            automation_id,
            rect,
            is_enabled,
            is_offscreen,
            has_keyboard_focus,
            is_modal,
            is_scrollable,
            scroll_position,
            clickable_point,
            value: if read_value {
                cached_value(element)
            } else {
                String::new()
            },
            states,
            native_window: None,
            list_view: None,
        }
    }
}

/// Reads the cached `RuntimeId` property without destroying the VARIANT's
/// SAFEARRAY, falling back to `GetRuntimeId` when absent.
unsafe fn runtime_id_of(element: &IUIAutomationElement) -> Vec<i32> {
    unsafe {
        if let Ok(value) = element.GetCachedPropertyValue(UIA_RuntimeIdPropertyId) {
            let raw = &value.Anonymous.Anonymous;
            if raw.vt == VT_ARRAY | VT_I4 {
                let array = raw.Anonymous.parray;
                if let Ok(values) = borrow_i32_safe_array(array) {
                    return values;
                }
            }
        }
        element
            .GetRuntimeId()
            .ok()
            .and_then(|array| runtime_id_from_safe_array(array).ok())
            .unwrap_or_default()
    }
}

unsafe fn borrow_i32_safe_array(
    array: *mut windows::Win32::System::Com::SAFEARRAY,
) -> WinResult<Vec<i32>> {
    unsafe {
        if array.is_null() {
            return Ok(Vec::new());
        }
        let lower = SafeArrayGetLBound(array, 1)?;
        let upper = SafeArrayGetUBound(array, 1)?;
        if upper < lower {
            return Ok(Vec::new());
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data)?;
        let values =
            std::slice::from_raw_parts(data.cast::<i32>(), (upper - lower + 1) as usize).to_vec();
        SafeArrayUnaccessData(array)?;
        Ok(values)
    }
}

unsafe fn read_action_details(
    element: &IUIAutomationElement,
) -> (
    Vec<i32>,
    Vec<crate::state::SupportedAction>,
    Vec<&'static str>,
) {
    use crate::state::SupportedAction;
    unsafe {
        let runtime_id = runtime_id_of(element);
        let mut actions = Vec::new();
        let mut states = Vec::new();
        if element
            .GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok()
        {
            actions.push(SupportedAction::Invoke);
        }
        if let Ok(item) = element
            .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        {
            actions.push(SupportedAction::SelectionItem);
            if item
                .CachedIsSelected()
                .is_ok_and(|selected| selected.as_bool())
            {
                states.push("selected");
            }
        }
        if let Ok(toggle) =
            element.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        {
            actions.push(SupportedAction::Toggle);
            states.extend(
                toggle
                    .CachedToggleState()
                    .map(crate::semantic::toggle_state_name),
            );
        }
        if let Ok(expand) = element
            .GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        {
            actions.push(SupportedAction::ExpandCollapse);
            states.extend(
                expand
                    .CachedExpandCollapseState()
                    .ok()
                    .and_then(crate::semantic::expand_state_name),
            );
        }
        (runtime_id, actions, states)
    }
}

/// Whether an element's geometric center is unreliable enough to prefer the
/// provider's clickable point over it.
///
/// Containers and large controls are the cases that miss in practice: a tab
/// item, list item, or menu item whose middle is covered by a child, and
/// wide/tall controls whose center falls in padding. Small leaf controls
/// (an ordinary button) are hit correctly by their center, so they skip it.
#[allow(non_upper_case_globals)] // matching the windows crate's UIA_*ControlTypeId consts
fn needs_clickable_point(control_type: i32, rect: &RECT) -> bool {
    const LARGE_EDGE: i32 = 200;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return false;
    }
    let is_container_type = matches!(
        UIA_CONTROLTYPE_ID(control_type),
        UIA_ListItemControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_TabItemControlTypeId
            | UIA_TreeItemControlTypeId
            | UIA_ComboBoxControlTypeId
            | UIA_SplitButtonControlTypeId
    );
    is_container_type || width >= LARGE_EDGE || height >= LARGE_EDGE
}

/// Reads the cached `RangeValuePattern` value with its range, or else the
/// `ValuePattern.Value`, or an empty string when the element has neither.
unsafe fn cached_value(element: &IUIAutomationElement) -> String {
    unsafe {
        if let Ok(range) =
            element.GetCachedPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            && let Ok(value) = range.CachedValue()
        {
            return format_range(
                value,
                range.CachedMinimum().ok(),
                range.CachedMaximum().ok(),
            );
        }
        let Ok(value) = element.GetCachedPropertyValue(UIA_ValueValuePropertyId) else {
            return String::new();
        };
        let raw = &value.Anonymous.Anonymous;
        if raw.vt != VT_BSTR {
            return String::new();
        }
        raw.Anonymous
            .bstrVal
            .to_string()
            .chars()
            .take(MAX_VALUE_CHARS)
            .collect()
    }
}

/// How a `RangeValuePattern` value is shown: `5 (0-10)`, so the caller knows
/// what it may set.
pub fn format_range(value: f64, minimum: Option<f64>, maximum: Option<f64>) -> String {
    match (minimum, maximum) {
        (Some(minimum), Some(maximum)) => format!("{value} ({minimum}-{maximum})"),
        _ => value.to_string(),
    }
}

/// Reads the cached `ClickablePoint` property: a `VT_R8` array of `[x, y]`,
/// or empty when the provider supplies none.
unsafe fn cached_clickable_point(element: &IUIAutomationElement) -> Option<(i32, i32)> {
    unsafe {
        let value = element
            .GetCachedPropertyValue(UIA_ClickablePointPropertyId)
            .ok()?;
        let raw = &value.Anonymous.Anonymous;
        if raw.vt != VT_ARRAY | VT_R8 {
            return None;
        }
        let array = raw.Anonymous.parray;
        if array.is_null()
            || SafeArrayGetUBound(array, 1).ok()? - SafeArrayGetLBound(array, 1).ok()? < 1
        {
            return None;
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data).ok()?;
        let point = std::slice::from_raw_parts(data.cast::<f64>(), 2);
        let point = (point[0].round() as i32, point[1].round() as i32);
        let _ = SafeArrayUnaccessData(array);
        Some(point)
    }
}

pub(crate) unsafe fn runtime_id_from_safe_array(
    array: *mut windows::Win32::System::Com::SAFEARRAY,
) -> WinResult<Vec<i32>> {
    unsafe {
        if array.is_null() {
            return Ok(Vec::new());
        }
        let result = (|| {
            let lower = SafeArrayGetLBound(array, 1)?;
            let upper = SafeArrayGetUBound(array, 1)?;
            if upper < lower {
                return Ok(Vec::new());
            }
            let mut data = std::ptr::null_mut();
            SafeArrayAccessData(array, &mut data)?;
            let values =
                std::slice::from_raw_parts(data.cast::<i32>(), (upper - lower + 1) as usize)
                    .to_vec();
            SafeArrayUnaccessData(array)?;
            Ok(values)
        })();
        let _ = SafeArrayDestroy(array);
        result
    }
}

/// Fetches the whole browser subtree in one cache build, then returns the
/// root and descendants in document order.
pub(crate) fn walk_window(
    automation: &IUIAutomation,
    cache_request: &IUIAutomationCacheRequest,
    hwnd: HWND,
    mode: ReadMode,
) -> WinResult<(RawElement, Vec<RawElement>)> {
    unsafe {
        let root = automation.ElementFromHandleBuildCache(hwnd, cache_request)?;
        let root_raw = read_element(&root, mode);
        let mut elements = Vec::new();
        if collect_cached_children(&root, None, &mut elements, mode).is_err() {
            // Some providers cannot supply cached children. A successful
            // empty walk is valid and needs no second scan.
            elements.clear();
            let condition = automation.RawViewCondition()?;
            let live_root = automation.ElementFromHandle(hwnd)?;
            let element_cache = cache_request.Clone()?;
            element_cache.SetTreeScope(TreeScope_Element)?;
            let matches =
                live_root.FindAllBuildCache(TreeScope_Subtree, &condition, &element_cache)?;
            let len = matches.Length()?.max(0);
            elements.reserve(len as usize);
            for index in 0..len {
                elements.push(read_element(&matches.GetElement(index)?, mode));
            }
        }
        // An element poll reads no automation ids, which name a row.
        if mode != ReadMode::ElementPoll {
            crate::list_view::name_rows(hwnd, &mut elements);
        }
        Ok((root_raw, elements))
    }
}

/// What a walk one level at a time has read so far, shared with the thread
/// that waits for it, so that a walk held up by one element still gives what
/// it read before.
#[derive(Default)]
pub(crate) struct LevelWalk {
    root: Mutex<Option<RawElement>>,
    elements: Mutex<Vec<RawElement>>,
    /// The runtime id of the element whose children are being asked for.
    asking: Mutex<Option<Vec<i32>>>,
    /// Why the part of the window that was asked for could not be read.
    missing: Mutex<Option<String>>,
}

impl LevelWalk {
    /// The window's own element and the listed ones read so far, when the
    /// window's own element was read.
    pub(crate) fn read(&self) -> Option<(RawElement, Vec<RawElement>)> {
        let root = lock(&self.root).clone()?;
        Some((root, lock(&self.elements).clone()))
    }

    /// Why the part asked for was not found.
    pub(crate) fn missing(&self) -> Option<String> {
        lock(&self.missing).clone()
    }

    /// The element whose children were asked for and not given yet.
    pub(crate) fn asking(&self) -> Option<Vec<i32>> {
        lock(&self.asking).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Elements that were asked for their children and never answered, with the
/// process they belong to. A provider that stops on one element does so every
/// time, and a request that does not return cannot be called back.
static UNANSWERED: Mutex<Vec<(u32, Vec<i32>)>> = Mutex::new(Vec::new());

/// Remembers that the element `runtime_id` of process `pid` did not answer a
/// request for its children, so that later walks pass over them.
pub(crate) fn mark_unanswered(pid: u32, runtime_id: Vec<i32>) {
    let mut unanswered = lock(&UNANSWERED);
    if !unanswered
        .iter()
        .any(|(p, id)| *p == pid && *id == runtime_id)
    {
        unanswered.push((pid, runtime_id));
    }
}

/// Walks one top-level window like [`walk_window`], but one level at a time:
/// each request asks for the children of one element, and the walk does not
/// descend into an element that is off screen and has no size, nor into one
/// that did not answer before (see [`mark_unanswered`]), nor ask anything once
/// `deadline` has passed.
///
/// A provider answers a whole-subtree request in one piece, so it spends as
/// long on the parts of a window nobody can see (a hidden page of a property
/// grid, a collapsed pane) as on the rest, and the request cannot be cut
/// short: one left running keeps the application's UI thread busy, and every
/// later request to it waits. Here an unfinished walk costs at most one
/// level of one element. What it reads goes to `progress`; the `bool` says
/// whether the walk was complete. With `part`, only that element and what
/// is inside it are read.
pub(crate) fn walk_window_by_level(
    automation: &IUIAutomation,
    (hwnd, part): (HWND, Option<&crate::state::ElementNode>),
    mode: ReadMode,
    include_text: bool,
    deadline: std::time::Instant,
    progress: &LevelWalk,
) -> WinResult<bool> {
    unsafe {
        let everything = automation.CreateTrueCondition()?;
        let shown =
            automation.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &variant_bool(false))?;
        let cache = build_cache_request(automation, mode)?;
        cache.SetTreeScope(TreeScope_Element)?;
        cache.AddProperty(UIA_NativeWindowHandlePropertyId)?;
        // Each element is asked for its children, so it needs a live reference.
        cache.SetAutomationElementMode(AutomationElementMode_Full)?;
        let whole = build_cache_request(automation, mode)?;
        let glance = automation.CreateCacheRequest()?;
        glance.SetTreeFilter(&automation.RawViewCondition()?)?;
        for property in [
            UIA_IsOffscreenPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_NativeWindowHandlePropertyId,
        ] {
            glance.AddProperty(property)?;
        }
        let root = automation.ElementFromHandleBuildCache(hwnd, &cache)?;
        let root_raw = read_element(&root, mode);
        let root_runtime_id = root_raw.runtime_id.clone();
        let root_control_type = root_raw.control_type;
        *lock(&progress.root) = Some(root_raw);
        let pid = crate::window::process_id(hwnd.0 as isize);
        let walker = automation.RawViewWalker()?;
        let walk = Level {
            automation,
            everything: &everything,
            shown: &shown,
            cache: &cache,
            glance: &glance,
            whole: &whole,
            walker: &walker,
            mode,
            include_text,
            deadline,
            unanswered: lock(&UNANSWERED)
                .iter()
                .filter(|(p, _)| *p == pid)
                .map(|(_, id)| id.clone())
                .collect(),
            root: crate::window::root_window(hwnd.0 as isize),
            path: Default::default(),
            progress,
        };
        let complete = match part {
            None => walk.collect_children(&root, None, root_runtime_id, root_control_type),
            Some(part) => match part_element(automation, part) {
                Ok(element) => {
                    let element = element.BuildUpdatedCache(&cache)?;
                    let raw = read_element(&element, mode);
                    let runtime_id = raw.runtime_id.clone();
                    let control_type = raw.control_type;
                    let parent = is_listed(&element, raw.control_type, include_text).then(|| {
                        lock(&progress.elements).push(raw);
                        0
                    });
                    walk.collect_children(&element, parent, runtime_id, control_type)
                }
                Err(error) => {
                    *lock(&progress.missing) = Some(error);
                    true
                }
            },
        };
        if mode != ReadMode::ElementPoll {
            crate::list_view::name_rows(hwnd, &mut lock(&progress.elements));
        }
        Ok(complete)
    }
}

/// The live element a walk is limited to. One known as a window of its own (a
/// control read through its messages) has no runtime id of UI Automation's.
fn part_element(
    automation: &IUIAutomation,
    part: &crate::state::ElementNode,
) -> Result<IUIAutomationElement, String> {
    match part.native_window {
        Some(handle) if part.owner_is_same() && crate::window::is_shown(handle) => unsafe {
            automation
                .ElementFromHandle(HWND(handle as *mut _))
                .map_err(|error| error.message())
        },
        _ => find_matching_element(automation, part),
    }
}

/// Control types whose children are items, many of them possibly out of view.
const ITEM_CONTAINER_TYPES: &[i32] = &[
    UIA_ListControlTypeId.0,
    UIA_TreeControlTypeId.0,
    UIA_DataGridControlTypeId.0,
    UIA_TableControlTypeId.0,
];

/// How far down the rows of a table reach in what it shows.
struct Filling {
    frame: RECT,
    /// Where its horizontal scroll bar, or else its frame, begins.
    end: i32,
    reached: i32,
    /// Whether every child seen comes below the ones before it. The children
    /// of some tables are columns or single cells, side by side, and one of
    /// them being the last tells nothing about the next.
    stacked: bool,
}

impl Filling {
    /// The border of a table, and the line between two rows.
    const SLACK: i32 = 4;

    fn of(frame: RECT) -> Self {
        Self {
            frame,
            end: frame.bottom,
            reached: frame.top,
            stacked: true,
        }
    }

    /// Takes in a child on screen; `window` says it is one of its own, such as
    /// a scroll bar or the field a cell is edited in, and no row.
    fn add(&mut self, rect: RECT, window: bool) {
        if !window {
            // One that takes up all there is can be the first of many columns.
            let whole = rect.top <= self.frame.top + Self::SLACK && rect.bottom >= self.end;
            self.stacked &= !whole && rect.top >= self.reached - Self::SLACK;
            self.reached = self.reached.max(rect.bottom);
        } else if rect.bottom >= self.frame.bottom - Self::SLACK
            && rect.right - rect.left > rect.bottom - rect.top
            && rect.top > self.frame.top
        {
            self.end = self.end.min(rect.top);
        }
    }

    /// Where the row after the ones seen is, near the side rows begin at.
    fn next_place(&self) -> (i32, i32) {
        (
            self.frame.left + 2 * Self::SLACK,
            self.reached + Self::SLACK / 2,
        )
    }

    /// Whether `rect` is above or below what the table shows.
    fn is_outside(&self, rect: RECT) -> bool {
        rect.bottom > rect.top && (rect.top >= self.end || rect.bottom <= self.frame.top)
    }

    /// Whether there is no room for another row below the ones seen.
    fn is_full(&self) -> bool {
        self.stacked && self.reached >= self.end - Self::SLACK
    }
}

/// One walk of [`walk_window_by_level`].
struct Level<'a> {
    automation: &'a IUIAutomation,
    everything: &'a IUIAutomationCondition,
    /// Only the elements on screen, for the items of a list, tree or table.
    shown: &'a IUIAutomationCondition,
    cache: &'a IUIAutomationCacheRequest,
    /// Only what tells whether and where an element is on screen.
    glance: &'a IUIAutomationCacheRequest,
    /// What `cache` asks for, of an element and all that is inside it.
    whole: &'a IUIAutomationCacheRequest,
    walker: &'a IUIAutomationTreeWalker,
    mode: ReadMode,
    include_text: bool,
    deadline: std::time::Instant,
    unanswered: Vec<Vec<i32>>,
    /// The top-level window being read.
    root: isize,
    /// The runtime ids of the element being read and those it is inside of.
    path: std::cell::RefCell<Vec<Vec<i32>>>,
    progress: &'a LevelWalk,
}

impl Level<'_> {
    /// Adds the listed descendants of `element` to the progress, depth first,
    /// and says whether it reached every one before the deadline.
    fn collect_children(
        &self,
        element: &IUIAutomationElement,
        parent_index: Option<usize>,
        runtime_id: Vec<i32>,
        control_type: i32,
    ) -> bool {
        if std::time::Instant::now() >= self.deadline {
            return false;
        }
        if !runtime_id.is_empty() && self.unanswered.contains(&runtime_id) {
            return true;
        }
        // An element some toolkit gives as inside of itself has no end.
        if !runtime_id.is_empty() && self.path.borrow().contains(&runtime_id) {
            return true;
        }
        self.path.borrow_mut().push(runtime_id.clone());
        let complete = self.collect_answered(element, parent_index, runtime_id, control_type);
        self.path.borrow_mut().pop();
        complete
    }

    /// Whether `child` is a window that has nothing to do with the one read.
    /// Some toolkits' combo boxes list their open drop-down list as a child;
    /// it is a window of the desktop, so what comes next to it are the other
    /// windows there, of any application.
    fn is_elsewhere(&self, child: &IUIAutomationElement) -> bool {
        use crate::window;
        let Ok(handle) = (unsafe { child.CachedNativeWindowHandle() }) else {
            return false;
        };
        let top = window::root_window(handle.0 as isize);
        !handle.0.is_null()
            && top != self.root
            && !window::owned_by(top, self.root)
            && (window::process_id(top) != window::process_id(self.root)
                || window::has_caption(top))
    }

    /// The children of a Win32 list view in a form cheaper to get than by
    /// asking for them: those that are no rows, and the rows in view, made
    /// from its first row and what the list view says of each through its
    /// messages. UI Automation goes through every row to find the ones in
    /// view, one by one, which takes as long as the list is.
    ///
    /// `None` when the list is short, or anything about it is not as expected
    /// of a list view that answers for itself: it is then asked as any other.
    unsafe fn list_view_children(
        &self,
        list: &IUIAutomationElement,
    ) -> Option<(Vec<IUIAutomationElement>, Vec<RawElement>)> {
        /// Rows from which on asking for them takes longer than this does.
        const MANY_ROWS: usize = 12;
        /// The header, the scroll bars and the field a cell is edited in.
        const MAX_OTHERS: usize = 12;
        if self.mode == ReadMode::ElementPoll {
            return None;
        }
        unsafe {
            let window = list.CachedNativeWindowHandle().ok()?;
            if window.0.is_null() || !crate::list_view::is_list_view(window) {
                return None;
            }
            let (count, rows) = crate::list_view::rows_in_view(window)?;
            if count < MANY_ROWS {
                return None;
            }
            let row_at = |element: &IUIAutomationElement| {
                element
                    .CachedAutomationId()
                    .ok()
                    .and_then(|id| crate::list_view::row_of(&id.to_string()))
            };
            let mut others = Vec::new();
            let walker = self.walker;
            let mut first = walker
                .GetFirstChildElementBuildCache(list, self.cache)
                .ok()?;
            while row_at(&first).is_none() {
                if others.len() >= MAX_OTHERS {
                    return None;
                }
                let next = walker
                    .GetNextSiblingElementBuildCache(&first, self.cache)
                    .ok()?;
                others.push(std::mem::replace(&mut first, next));
            }
            // Nothing comes after the rows, and they are the ones counted.
            let last = walker
                .GetLastChildElementBuildCache(list, self.cache)
                .ok()?;
            if row_at(&first) != Some(0) || row_at(&last) != Some(count - 1) {
                return None;
            }
            let pattern = read_element(&first, self.mode);
            // Rows are told apart by the last part of their ids: their number.
            let (first_id, last_id) = (&pattern.runtime_id, runtime_id_of(&last));
            let of_row = |row: usize| -> Vec<i32> {
                let mut id = first_id.clone();
                if let Some(number) = id.last_mut() {
                    *number = row as i32;
                }
                id
            };
            if self.mode == ReadMode::Snapshot
                && (*first_id != of_row(0) || last_id != of_row(count - 1))
            {
                return None;
            }
            // What only a provider of its own gives a row: a place to press,
            // a value, or a name other than its text.
            let named = !pattern.name.trim().is_empty();
            if pattern.control_type != UIA_ListItemControlTypeId.0
                || !is_listed(&first, pattern.control_type, self.include_text)
                || pattern.clickable_point.is_some()
                || !pattern.value.is_empty()
                || named
                    && (crate::list_view::row_name(window.0 as isize, 0).as_deref()
                        != Some(pattern.name.trim())
                        || rows.iter().any(|row| row.name.is_none()))
            {
                return None;
            }
            let checks = pattern
                .supported_actions
                .contains(&crate::state::SupportedAction::Toggle);
            let list_focused = crate::window::foreground_handle() == self.root
                && crate::native::thread_focus(window) == Some(window);
            let rows = rows
                .into_iter()
                .map(|row| {
                    let mut states = Vec::new();
                    if row.selected {
                        states.push("selected");
                    }
                    if checks {
                        states.push(crate::list_view::row_check(window, row.row)?);
                    }
                    Some(RawElement {
                        runtime_id: of_row(row.row),
                        automation_id: crate::list_view::row_id(row.row),
                        name: if named {
                            row.name.unwrap_or_default()
                        } else {
                            String::new()
                        },
                        rect: row.rect,
                        is_offscreen: false,
                        has_keyboard_focus: row.focused && list_focused,
                        states,
                        ..pattern.clone()
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some((others, rows))
        }
    }

    /// Whether `element` is a table to read by
    /// [`Self::collect_rows_from_the_top`]: one that is a window of its own. Its
    /// own windows, such as the scroll bars, are listed before its rows; a
    /// table without a window can list them after.
    unsafe fn holds_rows_from_the_top(&self, element: &IUIAutomationElement) -> bool {
        unsafe {
            element.CachedControlType().is_ok_and(is_table)
                && element
                    .CachedNativeWindowHandle()
                    .is_ok_and(|window| !window.0.is_null())
        }
    }

    /// Reads the children in view of a table, asking for one after the other
    /// from the top. Where rows out of view begin, the ones in view are asked
    /// for by their place instead. A table that does not tell what is where is
    /// gone through to the row that reaches the end of what it shows.
    ///
    /// Asking for all children on screen at once makes the application go
    /// through every row the table has, and one that keeps thousands of them
    /// spends seconds on rows nobody can see.
    unsafe fn collect_rows_from_the_top(
        &self,
        table: &IUIAutomationElement,
        parent_index: Option<usize>,
    ) -> bool {
        unsafe {
            let frame = table.CachedBoundingRectangle().unwrap_or_default();
            let mut filling = Filling::of(frame);
            let mut by_place = true;
            // Down to where the rows were read by their place, when only some
            // of them could be.
            let mut placed = frame.top;
            let mut next = self
                .walker
                .GetFirstChildElementBuildCache(table, self.glance)
                .ok();
            while let Some(child) = next {
                if std::time::Instant::now() >= self.deadline {
                    return false;
                }
                // Some applications say of every row that it is on screen.
                let rect = child.CachedBoundingRectangle().unwrap_or_default();
                let out_of_view = child
                    .CachedIsOffscreen()
                    .is_ok_and(|offscreen| offscreen.as_bool())
                    || filling.is_outside(rect);
                if out_of_view {
                    if filling.is_full() {
                        break;
                    }
                    if filling.stacked && std::mem::take(&mut by_place) {
                        match self.collect_rows_by_place(table, &mut filling, parent_index) {
                            Some(true) => break,
                            Some(false) => return false,
                            None => placed = filling.reached,
                        }
                    }
                } else if is_a_window(&child) || rect.bottom > placed {
                    let window = is_a_window(&child);
                    filling.add(rect, window);
                    if !self.collect_table_child(&child, window, parent_index) {
                        return false;
                    }
                }
                next = self
                    .walker
                    .GetNextSiblingElementBuildCache(&child, self.glance)
                    .ok();
            }
            *lock(&self.progress.asking) = None;
            true
        }
    }

    /// Reads the rows from where `filling` has reached down to the end of what
    /// the table shows, each asked for by its place. Says whether that was done
    /// before the deadline; `None` when the table gave no row for a place.
    unsafe fn collect_rows_by_place(
        &self,
        table: &IUIAutomationElement,
        filling: &mut Filling,
        parent_index: Option<usize>,
    ) -> Option<bool> {
        unsafe {
            let window = table.CachedNativeWindowHandle().ok()?;
            while !filling.is_full() {
                if std::time::Instant::now() >= self.deadline {
                    return Some(false);
                }
                let (x, y) = filling.next_place();
                let row = table_row_at(self.automation, self.walker, window, x, y)?;
                let row = row.BuildUpdatedCache(self.glance).ok()?;
                let rect = row.CachedBoundingRectangle().ok()?;
                if rect.bottom <= y || rect.top < filling.reached - Filling::SLACK {
                    return None;
                }
                filling.add(rect, false);
                if !self.collect_table_child(&row, false, parent_index) {
                    return Some(false);
                }
            }
            Some(true)
        }
    }

    /// Adds a table's `child` in view and what is inside it. A row is read with
    /// its cells in one request: asked one cell at a time, some applications
    /// look through all rows of the table for each.
    unsafe fn collect_table_child(
        &self,
        child: &IUIAutomationElement,
        window: bool,
        parent_index: Option<usize>,
    ) -> bool {
        unsafe {
            if !window
                && let Ok(row) = child.BuildUpdatedCache(self.whole)
                && let Ok(cells) = row.GetCachedChildren()
            {
                self.collect_cached(&row, Some(&cells), parent_index);
                return true;
            }
            match child.BuildUpdatedCache(self.cache) {
                Ok(child) => self.collect_child(&child, parent_index),
                // It went away since it was seen.
                Err(_) => true,
            }
        }
    }

    /// Adds `element` and what is inside it, all of it read already.
    unsafe fn collect_cached(
        &self,
        element: &IUIAutomationElement,
        children: Option<&IUIAutomationElementArray>,
        parent_index: Option<usize>,
    ) {
        unsafe {
            let mut raw = read_element(element, self.mode);
            if raw.is_offscreen
                && (raw.rect.right <= raw.rect.left || raw.rect.bottom <= raw.rect.top)
            {
                return;
            }
            let child_parent = if is_listed(element, raw.control_type, self.include_text) {
                raw.parent_index = parent_index;
                let mut elements = lock(&self.progress.elements);
                elements.push(raw);
                Some(elements.len() - 1)
            } else {
                parent_index
            };
            let Some(children) = children else { return };
            for index in 0..children.Length().unwrap_or(0) {
                if let Ok(child) = children.GetElement(index) {
                    let inside = child.GetCachedChildren().ok();
                    self.collect_cached(&child, inside.as_ref(), child_parent);
                }
            }
        }
    }

    /// [`Self::collect_children`] of an element that is asked for them.
    fn collect_answered(
        &self,
        element: &IUIAutomationElement,
        parent_index: Option<usize>,
        runtime_id: Vec<i32>,
        control_type: i32,
    ) -> bool {
        unsafe {
            *lock(&self.progress.asking) = Some(runtime_id);
            if let Some((others, rows)) = self.list_view_children(element) {
                *lock(&self.progress.asking) = None;
                for child in &others {
                    if !self.collect_child(child, parent_index) {
                        return false;
                    }
                }
                lock(&self.progress.elements).extend(rows.into_iter().map(|row| RawElement {
                    parent_index,
                    ..row
                }));
                return true;
            }
            // A list holds its items whether they are scrolled into view or
            // not, and the ones out of view are not shown to the caller.
            // Asking for those on screen only spares reading the rest.
            let holds_items = ITEM_CONTAINER_TYPES.contains(&control_type);
            if self.holds_rows_from_the_top(element) {
                return self.collect_rows_from_the_top(element, parent_index);
            }
            let condition = if holds_items {
                self.shown
            } else {
                self.everything
            };
            let answer = element.FindAllBuildCache(TreeScope_Children, condition, self.cache);
            *lock(&self.progress.asking) = None;
            // A leaf answers with S_OK and a null array (see
            // `collect_cached_children`); an element that went away answers
            // with an error. Neither has anything more to read.
            let Ok(array) = answer else {
                return true;
            };
            let len = array.Length().unwrap_or(0).max(0);
            for index in 0..len {
                let Ok(child) = array.GetElement(index) else {
                    continue;
                };
                if !self.collect_child(&child, parent_index) {
                    return false;
                }
            }
            true
        }
    }

    /// Adds `child` and what is inside it to the progress, as
    /// [`Self::collect_children`] does.
    unsafe fn collect_child(
        &self,
        child: &IUIAutomationElement,
        parent_index: Option<usize>,
    ) -> bool {
        unsafe {
            if self.is_elsewhere(child) {
                return true;
            }
            let mut raw = read_element(child, self.mode);
            let hidden = raw.is_offscreen
                && (raw.rect.right <= raw.rect.left || raw.rect.bottom <= raw.rect.top);
            // A Win32 list view's row holds only its cells, which the list
            // view gives through its messages far faster (see
            // `list_view::name_rows`).
            let list_view_row = raw.control_type == UIA_ListItemControlTypeId.0
                && crate::list_view::row_of(&raw.automation_id).is_some();
            let runtime_id = raw.runtime_id.clone();
            let control_type = raw.control_type;
            let child_parent = if is_listed(child, raw.control_type, self.include_text) {
                raw.parent_index = parent_index;
                let mut elements = lock(&self.progress.elements);
                elements.push(raw);
                Some(elements.len() - 1)
            } else {
                parent_index
            };
            hidden
                || list_view_row
                || self.collect_children(child, child_parent, runtime_id, control_type)
        }
    }
}

/// Control types that stand for a piece of data. A list that recycles its rows
/// hands a row's runtime id to the next item shown there, so for these the name
/// has to match as well.
const ITEM_CONTROL_TYPES: &[&str] = &[
    "listitem",
    "treeitem",
    "dataitem",
    "headeritem",
    "menuitem",
    "tabitem",
];

pub(crate) const OWNER_REPLACED: &str = "The element's window is closed, and its handle now belongs to another \
     application. Call Snapshot again";

/// Finds the live element a Snapshot recorded, or refuses.
///
/// The runtime id names the element itself. Toolkits that rebuild their tree
/// (web content, above all) give the same control a new one, and a Win32 list
/// gives its items none in a capture, so without it the control is recognized by its type, automation id and name — but only if
/// nothing else in the window had those when the Snapshot was taken, and
/// exactly one element has them now. Acting on a look-alike is worse than an
/// error.
pub(crate) fn find_matching_element(
    automation: &IUIAutomation,
    identity: &crate::state::ElementNode,
) -> Result<IUIAutomationElement, String> {
    if !crate::window::exists(identity.owner_handle) {
        return Err("Element owner window is closed".to_string());
    }
    if !identity.owner_is_same() {
        return Err(OWNER_REPLACED.to_string());
    }
    if !crate::window::is_responding(identity.owner_handle, Duration::from_secs(2)) {
        return Err("The element's window is not responding".to_string());
    }
    let hwnd = HWND(identity.owner_handle as *mut _);
    unsafe {
        let root = automation
            .ElementFromHandle(hwnd)
            .map_err(|_| "Element owner window is closed".to_string())?;
        let by_runtime_id = || {
            let id = variant_i4_array(&identity.runtime_id);
            let condition = automation.CreatePropertyCondition(UIA_RuntimeIdPropertyId, &id)?;
            // The child window the control was seen in is mostly a small part
            // of the tree. A runtime id names one element, so what is found
            // there is what the whole tree would give.
            for (part, scope, _) in parts_at(automation, hwnd, identity.center) {
                if let Ok(element) = part.FindFirst(scope, &condition) {
                    return Ok(element);
                }
            }
            root.FindFirst(TreeScope_Subtree, &condition)
        };
        if !identity.runtime_id.is_empty()
            && let Ok(element) = by_runtime_id()
        {
            let same_type = element
                .CurrentControlType()
                .is_ok_and(|value| control_type_name(value.0) == identity.control_type);
            let name = live_name(&element, identity);
            let is_item = ITEM_CONTROL_TYPES.contains(&identity.control_type.as_str());
            if same_type && (!is_item || name == identity.name) {
                return Ok(element);
            }
            if same_type {
                return Err(format!(
                    "Element {} was {:?} and now shows {name:?}; the list changed since the \
                     last Snapshot. Call Snapshot again",
                    identity.element_id, identity.name
                ));
            }
        }

        if identity.unique
            && let Some(element) = look_alike_in_place(automation, hwnd, identity)
        {
            return Ok(element);
        }
        let mut candidates = look_alikes(automation, &root, TreeScope_Subtree, identity)?;
        if candidates.len() == 1 && identity.unique {
            return Ok(candidates.remove(0));
        }
        // One control can be exposed twice: a popup menu's item is listed
        // under the popup and again, with no size, under the window that owns
        // it. A look-alike that has no size is not one that could be meant;
        // the ones left that sit where the Snapshot saw the control are it.
        candidates.retain(|candidate| has_size(candidate));
        if !candidates.is_empty()
            && candidates
                .iter()
                .all(|candidate| at_place(candidate, identity.bounding_box))
        {
            return Ok(candidates.remove(0));
        }
        Err(format!(
            "Element {} ({:?}) is no longer there{}. Call Snapshot again",
            identity.element_id,
            identity.name,
            match candidates.len() {
                0 => String::new(),
                count => format!(", and {count} similar element(s) cannot be told apart from it"),
            }
        ))
    }
}

/// The parts of the window `hwnd` at a screen point, the innermost first, each
/// with how far down to look in it and whether it is a row of a table: the
/// child windows there, but of a table only the row there, and of a window
/// that holds others only what is in it directly.
///
/// Looking through the whole window makes an application with a long table go
/// through every cell of it, and it answers nothing until it is done.
unsafe fn parts_at(
    automation: &IUIAutomation,
    hwnd: HWND,
    (x, y): (i32, i32),
) -> Vec<(IUIAutomationElement, TreeScope, bool)> {
    use windows::Win32::UI::WindowsAndMessaging::{GW_CHILD, GetParent, GetWindow};
    let mut parts = Vec::new();
    unsafe {
        let mut window = crate::native::deepest_window_at(hwnd, x, y);
        while window != hwnd && !window.0.is_null() {
            if let Ok(part) = automation.ElementFromHandle(window) {
                if part.CurrentControlType().is_ok_and(is_table) {
                    if let Some(row) = table_child_at(automation, &part, x, y) {
                        parts.push((row, TreeScope_Subtree, true));
                    }
                    parts.push((part, TreeScope_Element, false));
                } else if GetWindow(window, GW_CHILD).is_ok() {
                    let near = TreeScope(TreeScope_Element.0 | TreeScope_Children.0);
                    parts.push((part, near, false));
                } else {
                    parts.push((part, TreeScope_Subtree, false));
                }
            }
            let Ok(parent) = GetParent(window) else { break };
            window = parent;
        }
    }
    parts
}

/// The one element with `identity`'s type, automation id and name there where
/// the Snapshot saw it.
unsafe fn look_alike_in_place(
    automation: &IUIAutomation,
    hwnd: HWND,
    identity: &crate::state::ElementNode,
) -> Option<IUIAutomationElement> {
    unsafe {
        for (part, scope, row) in parts_at(automation, hwnd, identity.center) {
            let mut found = look_alikes(automation, &part, scope, identity).ok()?;
            found.retain(|element| at_place(element, identity.bounding_box));
            if found.len() == 1 && (!row || is_same_row(automation, &part, identity)) {
                return found.pop();
            }
            if !found.is_empty() {
                break;
            }
        }
        None
    }
}

/// Whether the `row` of a table is still the one the Snapshot saw at its place:
/// a table scrolled since can show a cell of the same name there, in a row
/// whose other cells are named differently.
unsafe fn is_same_row(
    automation: &IUIAutomation,
    row: &IUIAutomationElement,
    identity: &crate::state::ElementNode,
) -> bool {
    let Some(before) = crate::state::kept_state_of(identity.owner_handle) else {
        return false;
    };
    let live = || -> WinResult<Vec<(String, RECT)>> {
        unsafe {
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_NamePropertyId)?;
            cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
            let cells = row.FindAllBuildCache(
                TreeScope_Subtree,
                &automation.CreateTrueCondition()?,
                &cache,
            )?;
            (0..cells.Length()?)
                .map(|index| {
                    let cell = cells.GetElement(index)?;
                    Ok((
                        cell.CachedName()?.to_string(),
                        cell.CachedBoundingRectangle()?,
                    ))
                })
                .collect()
        }
    };
    let (Ok(live), Ok(row)) = (live(), unsafe { row.CurrentBoundingRectangle() }) else {
        return false;
    };
    before
        .nodes()
        .filter(|node| {
            let (x, y) = node.center;
            node.owner_handle == identity.owner_handle
                && (row.left..row.right).contains(&x)
                && (row.top..row.bottom).contains(&y)
        })
        .all(|node| {
            live.iter().any(|(name, rect)| {
                *name == node.name
                    && (rect.left, rect.top, rect.right, rect.bottom) == node.bounding_box
            })
        })
}

/// The row of `table` that covers the screen point.
unsafe fn table_child_at(
    automation: &IUIAutomation,
    table: &IUIAutomationElement,
    x: i32,
    y: i32,
) -> Option<IUIAutomationElement> {
    /// Rows scrolled away at the top are passed one by one.
    const PATIENCE: Duration = Duration::from_millis(700);
    unsafe {
        let walker = automation.RawViewWalker().ok()?;
        if let Ok(window) = table.CurrentNativeWindowHandle()
            && let Some(row) = table_row_at(automation, &walker, window, x, y)
        {
            return Some(row);
        }
        let deadline = std::time::Instant::now() + PATIENCE;
        let mut child = walker.GetFirstChildElement(table).ok()?;
        while std::time::Instant::now() < deadline {
            if covers(&child, x, y) {
                return Some(child);
            }
            child = walker.GetNextSiblingElement(&child).ok()?;
        }
        None
    }
}

/// The child of the table that is the window `table` at a screen point, as the
/// table itself tells, whatever covers it on screen.
unsafe fn table_row_at(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    table: HWND,
    x: i32,
    y: i32,
) -> Option<IUIAutomationElement> {
    /// A row can hold its cells in groups.
    const LEVELS: usize = 4;
    unsafe {
        let (accessible, child) = crate::ia2::hit_in_window(table, x, y)?;
        let mut element = automation.ElementFromIAccessible(&accessible, child).ok()?;
        for _ in 0..LEVELS {
            if is_a_window(&element) {
                return None;
            }
            let parent = walker.GetParentElement(&element).ok()?;
            if parent.CurrentNativeWindowHandle().ok() == Some(table) {
                return covers(&element, x, y).then_some(element);
            }
            element = parent;
        }
        None
    }
}

unsafe fn covers(element: &IUIAutomationElement, x: i32, y: i32) -> bool {
    unsafe { element.CurrentBoundingRectangle() }.is_ok_and(|rect| {
        (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
    })
}

/// Whether `element` is a window of its own.
unsafe fn is_a_window(element: &IUIAutomationElement) -> bool {
    unsafe {
        element
            .CachedNativeWindowHandle()
            .or_else(|_| element.CurrentNativeWindowHandle())
    }
    .is_ok_and(|window| !window.0.is_null())
}

fn is_table(kind: UIA_CONTROLTYPE_ID) -> bool {
    [UIA_TableControlTypeId, UIA_DataGridControlTypeId].contains(&kind)
}

/// Whether `element` takes up any room on the screen.
unsafe fn has_size(element: &IUIAutomationElement) -> bool {
    unsafe { element.CurrentBoundingRectangle() }
        .is_ok_and(|rect| rect.right > rect.left && rect.bottom > rect.top)
}

/// Whether `element` covers the rectangle `(left, top, right, bottom)`, give
/// or take a pixel or two of rounding.
unsafe fn at_place(
    element: &IUIAutomationElement,
    (left, top, right, bottom): (i32, i32, i32, i32),
) -> bool {
    const SLACK: i32 = 2;
    if right <= left || bottom <= top {
        return false;
    }
    unsafe { element.CurrentBoundingRectangle() }.is_ok_and(|rect| {
        (rect.left - left).abs() <= SLACK
            && (rect.top - top).abs() <= SLACK
            && (rect.right - right).abs() <= SLACK
            && (rect.bottom - bottom).abs() <= SLACK
    })
}

/// What `element` is called now, the way the Snapshot that recorded
/// `identity` named it: a list view row UI Automation leaves unnamed is named
/// by its text in the list view.
unsafe fn live_name(
    element: &IUIAutomationElement,
    identity: &crate::state::ElementNode,
) -> String {
    let name = unsafe { element.CurrentName() }
        .unwrap_or_default()
        .to_string();
    let Some(list) = identity.list_view.filter(|_| name.trim().is_empty()) else {
        return name;
    };
    unsafe { element.CurrentAutomationId() }
        .ok()
        .and_then(|id| crate::list_view::row_of(&id.to_string()))
        .and_then(|row| crate::list_view::row_name(list, row))
        .unwrap_or(name)
}

/// The elements in `scope` of `root` with `identity`'s type, automation id and
/// name.
unsafe fn look_alikes(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    scope: TreeScope,
    identity: &crate::state::ElementNode,
) -> Result<Vec<IUIAutomationElement>, String> {
    if identity.automation_id.trim().is_empty() && identity.name.trim().is_empty() {
        return Ok(Vec::new());
    }
    let search = || -> WinResult<Vec<IUIAutomationElement>> {
        unsafe {
            let same = |property, value: &str| {
                automation.CreatePropertyCondition(property, &VARIANT::from(value))
            };
            // UI Automation knows a named list view row by its id alone.
            let condition = if identity.list_view.is_some() {
                same(UIA_AutomationIdPropertyId, &identity.automation_id)?
            } else {
                automation.CreateAndCondition(
                    &same(UIA_AutomationIdPropertyId, &identity.automation_id)?,
                    &same(UIA_NamePropertyId, &identity.name)?,
                )?
            };
            let found = root.FindAll(scope, &condition)?;
            let mut matches = Vec::new();
            for index in 0..found.Length()? {
                let element = found.GetElement(index)?;
                if control_type_name(element.CurrentControlType()?.0) == identity.control_type
                    && (identity.list_view.is_none()
                        || live_name(&element, identity) == identity.name)
                {
                    matches.push(element);
                }
            }
            Ok(matches)
        }
    };
    search().map_err(|error| format!("The element's window could not be searched: {error}"))
}

pub(crate) fn control_type_condition(
    automation: &IUIAutomation,
    control_type: UIA_CONTROLTYPE_ID,
) -> WinResult<IUIAutomationCondition> {
    unsafe {
        automation.CreatePropertyCondition(UIA_ControlTypePropertyId, &variant_i4(control_type.0))
    }
}

/// The descendants of `element` with a control type.
pub(crate) fn find_by_type(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    control_type: UIA_CONTROLTYPE_ID,
) -> Vec<IUIAutomationElement> {
    let search = || -> WinResult<Vec<IUIAutomationElement>> {
        unsafe {
            let condition = control_type_condition(automation, control_type)?;
            let found = element.FindAll(TreeScope_Descendants, &condition)?;
            (0..found.Length()?)
                .map(|index| found.GetElement(index))
                .collect()
        }
    };
    search().unwrap_or_default()
}

/// What [`identify_point`] found at a screen coordinate, relative to the
/// element a Snapshot recorded there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointIdentity {
    /// The provider reports the recorded element (or one of its descendants)
    /// at this point — the click will land on what the caller asked for.
    Matches,
    /// Something else is there now. The layout moved under the saved
    /// coordinates.
    Differs,
    /// The provider could not be asked. Callers treat this as "no evidence
    /// either way" and proceed, rather than blocking a click on a UIA hiccup.
    Unknown,
}

/// Checks whether `identity`'s element is still the thing at its saved center.
///
/// Snapshot's generation counter only invalidates ids when a *new* capture is
/// taken; a list that scrolls or a pane that relayouts in between leaves the
/// ids valid and the coordinates stale, so a click lands on whatever moved
/// into that spot. `ElementFromPoint` is one cross-process call that settles
/// it: if the runtime id at the point no longer matches, the element moved.
///
/// A hit on a *descendant* counts as a match. Providers commonly report the
/// innermost element at a point — the text inside a button rather than the
/// button — and that click still reaches the recorded control.
pub fn identify_point(identity: &crate::state::ElementNode, x: i32, y: i32) -> PointIdentity {
    if identity.runtime_id.is_empty() {
        return PointIdentity::Unknown;
    }
    if ensure_com_initialized().is_err() {
        return PointIdentity::Unknown;
    }
    let Ok(automation) = create_automation() else {
        return PointIdentity::Unknown;
    };
    unsafe {
        let Ok(hit) = automation.ElementFromPoint(POINT { x, y }) else {
            return PointIdentity::Unknown;
        };
        let Ok(walker) = automation.RawViewWalker() else {
            return PointIdentity::Unknown;
        };
        // Walk up from the hit element: a match at any ancestor means the
        // point is inside the recorded element.
        let mut current = hit;
        for _ in 0..ANCESTOR_PROBE_LIMIT {
            let Ok(runtime_id) = current.GetRuntimeId() else {
                return PointIdentity::Unknown;
            };
            match runtime_id_from_safe_array(runtime_id) {
                Ok(id) if id == identity.runtime_id => return PointIdentity::Matches,
                Ok(_) => {}
                Err(_) => return PointIdentity::Unknown,
            }
            match walker.GetParentElement(&current) {
                Ok(parent) => current = parent,
                Err(_) => break,
            }
        }
        PointIdentity::Differs
    }
}

/// How far up the ancestor chain [`identify_point`] looks for the recorded
/// element. Deep enough for the wrapper nesting web content produces, bounded
/// so a pathological tree cannot stall a click.
const ANCESTOR_PROBE_LIMIT: usize = 12;

/// Clears the focused element's text through `ValuePattern::SetValue`.
///
/// The keyboard route (Ctrl+A, Backspace) relies on the focused control
/// implementing select-all itself. A bare Win32 `EDIT` does not — in a dialog
/// the dialog manager translates Ctrl+A — so the chord selects nothing and the
/// Backspace deletes a single character, leaving the old text spliced onto the
/// new one. Asking the provider to set an empty value has no such dependency.
///
/// Returns `Ok(false)` when the focused element exposes no writable
/// `ValuePattern`, so the caller can fall back to the keyboard route for
/// controls this cannot serve (a rich-text document, a custom canvas).
pub fn clear_focused_element_value() -> Result<bool, String> {
    ensure_com_initialized()?;
    let automation = create_automation().map_err(|error| error.to_string())?;
    unsafe {
        let Ok(element) = automation.GetFocusedElement() else {
            return Ok(false);
        };
        let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        else {
            return Ok(false);
        };
        if pattern
            .CurrentIsReadOnly()
            .map(|read_only| read_only.as_bool())
            .unwrap_or(true)
        {
            return Ok(false);
        }
        match pattern.SetValue(&windows::core::BSTR::from("")) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }
}

/// Reads the focused element's text through `ValuePattern`, when it exposes
/// one.
///
/// Used to confirm a clipboard paste actually landed: the paste is a key
/// chord whose effect the sender cannot otherwise observe, and the clipboard
/// gets restored moments later, so a target that read it late produced a
/// silent partial failure. `None` means "cannot tell" — no focused element, or
/// one with no `ValuePattern` (a rich-text document, a custom canvas) — which
/// callers treat as inconclusive rather than as failure.
pub fn focused_element_value() -> Option<String> {
    ensure_com_initialized().ok()?;
    let automation = create_automation().ok()?;
    unsafe {
        let element = automation.GetFocusedElement().ok()?;
        let pattern = element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()?;
        pattern.CurrentValue().ok().map(|value| value.to_string())
    }
}

pub(crate) enum CaretTarget<'a> {
    Focused,
    Element(&'a crate::state::ElementNode),
    Window(&'a crate::window::SnapshotWindow),
}

/// Maximum UTF-16 prefix length to count. An extra unit in the read lets
/// providers avoid truncating a surrogate pair just before the limit.
const CARET_PREFIX_LIMIT: usize = 10_000;

fn caret_prefix_position(prefix: &[u16]) -> (usize, bool) {
    let capped = prefix.len() >= CARET_PREFIX_LIMIT;
    let mut end = prefix.len().min(CARET_PREFIX_LIMIT);
    if capped && (0xd800..=0xdbff).contains(&prefix[end - 1]) {
        end -= 1;
    }
    (
        char::decode_utf16(prefix[..end].iter().copied()).count(),
        capped,
    )
}

#[cfg(test)]
#[test]
fn caret_prefix_preserves_character_offsets_and_bounds_long_text() {
    let short: Vec<_> = "a🙂b".encode_utf16().collect();
    assert_eq!(caret_prefix_position(&short), (3, false));

    let ascii = vec![u16::from(b'a'); CARET_PREFIX_LIMIT + 1];
    assert_eq!(caret_prefix_position(&ascii), (CARET_PREFIX_LIMIT, true));

    let mut split_surrogate = vec![u16::from(b'a'); CARET_PREFIX_LIMIT - 1];
    split_surrogate.extend("🙂".encode_utf16());
    assert_eq!(
        caret_prefix_position(&split_surrogate),
        (CARET_PREFIX_LIMIT - 1, true)
    );
}

fn window_text_element(
    automation: &IUIAutomation,
    target: &crate::window::SnapshotWindow,
) -> Result<IUIAutomationElement, String> {
    if !crate::window::exists(target.handle)
        || crate::window::process_id(target.handle) != target.pid
    {
        return Err(format!("Window {:?} is no longer available", target.title));
    }
    let search = || -> WinResult<_> {
        unsafe {
            let root = automation.ElementFromHandle(HWND(target.handle as *mut _))?;
            let available = automation.CreatePropertyCondition(
                UIA_IsTextPatternAvailablePropertyId,
                &variant_bool(true),
            )?;
            let elements = root.FindAll(TreeScope_Subtree, &available)?;
            let walker = automation.RawViewWalker()?;
            let mut unique = None;
            let mut ambiguous = false;
            for index in 0..elements.Length()? {
                let element = elements.GetElement(index)?;
                // Some providers expose other HWNDs among their descendants.
                // Resolve the nearest native host before accepting a provider.
                let mut host = element.clone();
                let in_target = loop {
                    let handle = host.CurrentNativeWindowHandle()?;
                    if !handle.0.is_null() {
                        break crate::window::root_window(handle.0 as isize) == target.handle;
                    }
                    match walker.GetParentElement(&host) {
                        Ok(parent) => host = parent,
                        Err(error) if error.code().is_ok() => break false,
                        Err(error) => return Err(error),
                    }
                };
                if !in_target {
                    continue;
                }
                if element.CurrentHasKeyboardFocus()?.as_bool() {
                    return Ok(Ok(element));
                }
                ambiguous |= unique.replace(element).is_some();
            }
            Ok(match (unique, ambiguous) {
                (_, true) => Err(format!(
                    "Window {:?} has multiple text providers. Use a Snapshot element_id.",
                    target.title
                )),
                (Some(element), false) => Ok(element),
                (None, false) => Err(format!("Window {:?} has no text provider", target.title)),
            })
        }
    };
    search().map_err(|error| format!("Could not search window {:?}: {error}", target.title))?
}

pub(crate) fn caret_info(target: CaretTarget<'_>) -> Result<String, String> {
    ensure_com_initialized()?;
    let automation = create_automation().map_err(|error| error.to_string())?;
    unsafe {
        let (element, label) = match target {
            CaretTarget::Focused => (
                automation
                    .GetFocusedElement()
                    .map_err(|error| format!("Failed to get focused element: {error}"))?,
                "Focused",
            ),
            CaretTarget::Element(identity) => {
                (find_matching_element(&automation, identity)?, "Target")
            }
            CaretTarget::Window(window) => (window_text_element(&automation, window)?, "Target"),
        };
        let is_password = element
            .CurrentIsPassword()
            .map_err(|error| format!("Failed to check whether the text is protected: {error}"))?;
        if is_password.as_bool() {
            return Err("CaretInfo is unavailable for password fields".to_string());
        }
        let name = element
            .CurrentName()
            .map(|name| name.to_string())
            .unwrap_or_default();
        let pattern = element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .map_err(|_| format!("{label} element does not support TextPattern"))?;
        let selections = pattern
            .GetSelection()
            .map_err(|error| format!("Failed to get text selection: {error}"))?;
        if selections.Length().map_err(|error| error.to_string())? == 0 {
            return Err(format!("{label} text element returned no selection range"));
        }
        let range = selections
            .GetElement(0)
            .map_err(|error| error.to_string())?;
        let collapsed = range
            .CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &range,
                TextPatternRangeEndpoint_End,
            )
            .map_err(|error| error.to_string())?
            == 0;
        if collapsed {
            let document = pattern.DocumentRange().map_err(|error| error.to_string())?;
            document
                .MoveEndpointByRange(
                    TextPatternRangeEndpoint_End,
                    &range,
                    TextPatternRangeEndpoint_Start,
                )
                .map_err(|error| error.to_string())?;
            let prefix = document
                .GetText((CARET_PREFIX_LIMIT + 1) as i32)
                .map_err(|error| error.to_string())?;
            let (position, capped) = caret_prefix_position(&prefix);
            let qualifier = if capped { "at least " } else { "" };
            return Ok(format!("Caret position: {qualifier}{position} in {name:?}"));
        }

        let text = range
            .GetText(200)
            .map_err(|error| error.to_string())?
            .to_string();
        Ok(format!(
            "Selected text: {}",
            text.chars().take(200).collect::<String>()
        ))
    }
}

unsafe fn collect_cached_children(
    element: &IUIAutomationElement,
    parent_index: Option<usize>,
    output: &mut Vec<RawElement>,
    mode: ReadMode,
) -> WinResult<()> {
    unsafe {
        // A leaf answers with S_OK and a null array, which windows-rs surfaces
        // as an error carrying no HRESULT.
        let array = match element.GetCachedChildren() {
            Ok(array) => array,
            Err(error) if error.code().is_ok() => return Ok(()),
            Err(error) => return Err(error),
        };
        let len = array.Length()?.max(0);
        for index in 0..len {
            let child = array.GetElement(index)?;
            let child_index = output.len();
            let mut raw = read_element(&child, mode);
            raw.parent_index = parent_index;
            output.push(raw);
            collect_cached_children(&child, Some(child_index), output, mode)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod clickable_point_tests {
    use super::*;

    fn rect(width: i32, height: i32) -> RECT {
        RECT {
            left: 10,
            top: 20,
            right: 10 + width,
            bottom: 20 + height,
        }
    }

    #[test]
    fn container_types_always_ask_the_provider() {
        // These nest children over their own midpoint, so the geometric
        // center is unreliable no matter how small the control is.
        for control_type in [
            UIA_ListItemControlTypeId,
            UIA_MenuItemControlTypeId,
            UIA_TabItemControlTypeId,
            UIA_TreeItemControlTypeId,
            UIA_ComboBoxControlTypeId,
            UIA_SplitButtonControlTypeId,
        ] {
            assert!(
                needs_clickable_point(control_type.0, &rect(40, 20)),
                "{control_type:?} should ask for a clickable point"
            );
        }
    }

    #[test]
    fn a_small_plain_button_uses_its_center() {
        // The common case: skipping the cross-process call here is what keeps
        // the cached walk cheap.
        assert!(!needs_clickable_point(
            UIA_ButtonControlTypeId.0,
            &rect(80, 24)
        ));
    }

    #[test]
    fn a_large_control_asks_even_when_it_is_not_a_container() {
        // Wide or tall controls put their center in padding or over a child.
        assert!(needs_clickable_point(
            UIA_ButtonControlTypeId.0,
            &rect(200, 24)
        ));
        assert!(needs_clickable_point(
            UIA_ButtonControlTypeId.0,
            &rect(80, 200)
        ));
        assert!(!needs_clickable_point(
            UIA_ButtonControlTypeId.0,
            &rect(199, 199)
        ));
    }

    #[test]
    fn a_degenerate_rect_is_never_probed() {
        assert!(!needs_clickable_point(
            UIA_ListItemControlTypeId.0,
            &rect(0, 20)
        ));
        assert!(!needs_clickable_point(
            UIA_ButtonControlTypeId.0,
            &rect(300, 0)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(top: i32, bottom: i32) -> RECT {
        RECT {
            left: 0,
            top,
            right: 200,
            bottom,
        }
    }

    #[test]
    fn a_table_is_full_once_its_rows_reach_its_end_or_its_scroll_bar() {
        let mut filling = Filling::of(rect(0, 100));
        filling.add(rect(0, 40), false);
        // Rows held at the top, with others scrolled away below them.
        assert!(!filling.is_full());
        filling.add(rect(40, 82), false);
        assert!(!filling.is_full());
        filling.add(rect(83, 99), true);
        assert!(filling.is_full());
        assert!(filling.is_outside(rect(83, 104)) && filling.is_outside(rect(-20, 0)));
        assert!(!filling.is_outside(rect(70, 91)));

        // Columns, or the cells of the last row, side by side.
        let mut filling = Filling::of(rect(0, 100));
        filling.add(rect(0, 100), false);
        assert!(!filling.is_full());
        let mut filling = Filling::of(rect(0, 100));
        filling.add(rect(0, 80), false);
        filling.add(rect(80, 100), false);
        filling.add(rect(80, 100), false);
        assert!(!filling.is_full());

        // The field a cell is edited in is no end, and no row either.
        let mut filling = Filling::of(rect(0, 100));
        filling.add(rect(40, 60), true);
        filling.add(rect(20, 40), false);
        assert!(!filling.is_full());
        filling.add(rect(80, 98), false);
        assert!(filling.is_full());
    }
}
