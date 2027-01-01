//! Acting on elements through UI Automation patterns: pressing, selecting,
//! checking, expanding, writing text, scrolling. Nothing here moves the cursor,
//! sends keys or takes the focus.
//!
//! Every action re-identifies its element, waits briefly for it to be enabled,
//! and reads the result back where the pattern has one. Errors say whether the
//! action can have reached the application, because a caller that repeats one
//! that did submits a form twice or undoes its own toggle.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, POINT};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{STATE_SYSTEM_PROTECTED, STATE_SYSTEM_READONLY};
use windows::core::{BSTR, Interface, Result as WinResult};

use crate::foreground::FrontGuard;
use crate::ia2;
use crate::native::{Control, Kind};
use crate::state::{self, ElementNode, SupportedAction};
use crate::tool_policy::wait_for_observers;
use crate::uia::{self, ComApartment};
use crate::window::{self, ProcessIdentity};

/// Ends an error for an action that cannot have reached the application.
pub(crate) const NOT_SENT: &str = "Nothing was sent.";
/// Ends an error for one that may have.
pub(crate) const MAYBE_SENT: &str =
    "It may have taken effect: look at the window before repeating the action.";
/// Ends one for an action the application got and did not carry out.
pub(crate) const WAS_SENT: &str = "The action was sent.";
/// Says, before [`NOT_SENT`], that UI Automation has no way to act at the
/// place, as opposed to refusing to: a disabled control, a text field, a window
/// that does not respond. Only these errors may be answered by posting input.
pub(crate) const NO_UIA_ROUTE: &str = "UI Automation has no way to do it there.";

/// Whether `error` says UI Automation could not act at all, so that the same
/// input may be posted to the window instead.
pub(crate) fn has_no_uia_route(error: &str) -> bool {
    error.ends_with(NOT_SENT) && error.contains(NO_UIA_ROUTE)
}

/// Whether an action reached the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    No,
    Yes,
    Unknown,
}

impl Delivery {
    /// What an error from this module says about it.
    pub fn of_error(error: &str) -> Self {
        if error.ends_with(NOT_SENT) {
            Self::No
        } else if error.ends_with(WAS_SENT) {
            Self::Yes
        } else {
            Self::Unknown
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Yes => "yes",
            Self::Unknown => "unknown",
        }
    }
}

/// What to do with an element.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ElementAction {
    /// The first of press, select, toggle, expand/collapse the element offers.
    #[default]
    Auto,
    /// Press.
    Invoke,
    /// Select, replacing the current selection.
    Select,
    /// Select, keeping what is already selected.
    AddToSelection,
    /// Flip a check box or switch.
    Toggle,
    /// Make sure it is on; leaves it alone when it is.
    Check,
    /// Make sure it is off; leaves it alone when it is.
    Uncheck,
    /// Make sure it is open; leaves it alone when it is.
    Expand,
    /// Make sure it is closed; leaves it alone when it is.
    Collapse,
    /// Double-click it with posted mouse messages, for a row or picture that
    /// does something only when double-clicked. The cursor does not move.
    DoubleClick,
    /// Open the element's context menu in the background.
    ContextMenu,
}

/// What an action did.
#[derive(Debug, Default)]
pub struct Performed {
    /// The pattern used, as Snapshot names it.
    pub action: &'static str,
    /// The state read back afterwards, when the pattern has one.
    pub state: Option<&'static str>,
    /// The element was in the requested state already, so nothing was sent.
    pub already: bool,
    /// Titles of windows the application opened.
    pub opened: Vec<String>,
    /// The window acted on stopped taking input afterwards.
    pub blocked: bool,
    /// The title of the dialog it waits on, when one was found.
    pub dialog: Option<String>,
    /// The application had not finished the action, and its window stopped
    /// answering while it works on it.
    pub busy: bool,
    /// The items of a combo box list that opened, when its list is read
    /// through window messages and so shows no controls of its own.
    pub items: Vec<String>,
    /// Whether a double-click selected its row first, for which the
    /// application can have changed what it shows.
    pub selected_first: Option<bool>,
    /// When a click was posted, while nothing has been seen of it: its window
    /// can still open for [`POSTED_CLICK_SETTLE`] after that.
    pub posted: Option<Instant>,
}

impl Performed {
    /// The outcome as sentences to append to a tool's message, pointing a
    /// window that opened out to Snapshot.
    pub fn describe(&self) -> String {
        let mut text = self.describe_unhinted();
        if !self.opened.is_empty() {
            text += SNAPSHOT_OPENED;
        }
        text
    }

    /// The outcome without the pointer to Snapshot, for a tool that lists the
    /// controls the window brought up itself.
    pub fn describe_unhinted(&self) -> String {
        let mut text = match self.selected_first {
            Some(true) => " Its row was not selected before and now is.",
            Some(false) => " Its row was selected already.",
            None => "",
        }
        .to_string();
        if let Some(state) = self.state {
            text += &if self.already {
                format!(" It was already {state}; nothing was sent.")
            } else {
                format!(" It is now {state}.")
            };
        }
        if !self.opened.is_empty() {
            text += " ";
            text += &describe_opened(&self.opened);
        } else if self.blocked {
            text += " ";
            text += &describe_blocked(self.dialog.as_deref());
        } else if self.busy {
            text += BUSY;
        }
        if !self.items.is_empty() {
            text += &describe_items(&self.items);
        }
        if self.action == "context_menu"
            && self.state.is_none()
            && self.opened.is_empty()
            && !self.blocked
            && !self.busy
        {
            text += " No context menu opened; try the menu bar or another route.";
        }
        text
    }
}

/// Says that the window acted on stopped taking input, for `dialog` if known.
pub(crate) fn describe_blocked(dialog: Option<&str>) -> String {
    match dialog {
        Some(title) => format!(
            "A dialog is now waiting for an answer: {title:?}. Snapshot it with window=<title> for its controls."
        ),
        None => "The window stopped taking input, but no dialog of it was found; the application may be busy."
            .to_string(),
    }
}

/// How many items of an opened combo box list are named.
const ITEMS_SHOWN: usize = 20;

fn describe_items(items: &[String]) -> String {
    let listed: Vec<String> = items
        .iter()
        .take(ITEMS_SHOWN)
        .map(|item| format!("{item:?}"))
        .collect();
    format!(
        " Its items: {}{}. Choose one with Type(clear=true) and the item's text.",
        listed.join(", "),
        if items.len() > ITEMS_SHOWN {
            ", ..."
        } else {
            ""
        }
    )
}

/// Names windows that opened, for a tool's message.
pub(crate) fn describe_opened(titles: &[String]) -> String {
    let titles: Vec<String> = titles.iter().map(|title| format!("{title:?}")).collect();
    format!("Opened window {}.", titles.join(", "))
}

/// Follows [`describe_opened`] when the tool does not list the window's
/// controls itself.
pub(crate) const SNAPSHOT_OPENED: &str = " Snapshot it with window=<title> for its controls.";

/// How long to wait for a control to become enabled before refusing it.
const READY_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for a state change to show.
const VERIFY_TIMEOUT: Duration = Duration::from_millis(600);
const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// How long a tab that refused UI Automation's selection gets to show it
/// took after all, before it is clicked.
const TAB_SETTLE: Duration = Duration::from_millis(150);
/// How long a pattern call may run without returning or opening a window.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a pattern call runs before a window that stopped answering is
/// taken to be busy with it.
const BUSY_AFTER: Duration = Duration::from_millis(800);
/// How long the window gets to answer that check.
const BUSY_PROBE: Duration = Duration::from_millis(100);
const BUSY: &str =
    " The window was busy immediately after the action. Check the result before retrying.";
const CALL_POLL: Duration = Duration::from_millis(30);
/// How long a window that stopped taking input gets to show its dialog.
pub(crate) const DIALOG_SETTLE: Duration = Duration::from_millis(1500);
/// How long a posted click gets to open a window. The click itself gives no
/// sign of being done, and an application can take over 50 ms to open a
/// dialog for it.
pub(crate) const POSTED_CLICK_SETTLE: Duration = Duration::from_millis(300);
/// How long a row selected before a double-click is left to be taken in.
const SELECTION_SETTLE: Duration = Duration::from_millis(300);

pub(crate) fn poll_until(timeout: Duration, mut reached: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if reached() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn client() -> Result<IUIAutomation, String> {
    uia::ensure_com_initialized()?;
    uia::create_automation().map_err(|error| format!("UI Automation is unavailable: {error}"))
}

fn pattern<T: Interface>(element: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { element.GetCurrentPatternAs::<T>(id) }.ok()
}

/// Finds the element and waits for it to be usable: its window not blocked by a
/// dialog, itself enabled, and scrolled into view.
fn ready_element(
    automation: &IUIAutomation,
    identity: &ElementNode,
) -> Result<IUIAutomationElement, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let id = identity.element_id;
    let name = identity.called();
    if identity.native_window.is_some() {
        return Err(refuse(format!(
            "Element {id} ({name}) was read through window messages, because its window \
             does not answer UI Automation; it can be pressed, checked, selected, opened and \
             typed into, nothing else"
        )));
    }
    let element = uia::find_matching_element(automation, identity).map_err(refuse)?;
    let root = window::root_window(identity.owner_handle);
    if !window::is_enabled(root) {
        return Err(refuse(format!(
            "Element {id} ({name}) is in a window a dialog is blocking; answer the dialog first"
        )));
    }
    let enabled = || unsafe { element.CurrentIsEnabled() }.is_ok_and(|value| value.as_bool());
    if !poll_until(READY_TIMEOUT, enabled) {
        return Err(refuse(format!("Element {id} ({name}) is disabled")));
    }
    let offscreen = || unsafe { element.CurrentIsOffscreen() }.is_ok_and(|value| value.as_bool());
    if !offscreen() {
        return Ok(element);
    }
    let Some(scroll_item) =
        pattern::<IUIAutomationScrollItemPattern>(&element, UIA_ScrollItemPatternId)
    else {
        // Patterns work on a minimized window, whose every element is
        // offscreen; only a control that cannot be shown is refused.
        if window::is_minimized(root) {
            return Ok(element);
        }
        return Err(refuse(format!(
            "Element {id} ({name}) is offscreen and does not support ScrollItemPattern"
        )));
    };
    unsafe { scroll_item.ScrollIntoView() }
        .map_err(|error| refuse(format!("Element could not be scrolled into view: {error}")))?;
    // A virtualized list may rebuild the row to show it.
    if poll_until(Duration::from_millis(300), || !offscreen()) {
        return Ok(element);
    }
    uia::find_matching_element(automation, identity).map_err(refuse)
}

/// What became of a pattern call.
#[derive(Debug, Default)]
struct Sent {
    opened: Vec<String>,
    blocked: bool,
    dialog: Option<String>,
    menu_opened: bool,
    busy: bool,
}

impl Sent {
    /// Whether the application went on to something else, so that the control
    /// acted on can no longer be expected to show a result.
    fn moved_on(&self) -> bool {
        self.menu_opened || self.blocked || self.busy || !self.opened.is_empty()
    }

    fn done(self, action: &'static str, state: Option<&'static str>) -> Performed {
        Performed {
            action,
            state,
            already: false,
            opened: self.opened,
            blocked: self.blocked,
            dialog: self.dialog,
            busy: self.busy,
            items: Vec::new(),
            selected_first: None,
            posted: None,
        }
    }
}

fn already(action: &'static str, state: &'static str) -> Performed {
    Performed {
        action,
        state: Some(state),
        already: true,
        ..Default::default()
    }
}

/// Notices windows an application opens because of an action on `root`.
pub(crate) struct OpenedWindows {
    root: isize,
    pid: u32,
    before: Vec<isize>,
    before_menus: Option<Vec<isize>>,
}

impl OpenedWindows {
    pub(crate) fn since_now(root: isize) -> Self {
        let pid = window::process_id(root);
        let before = window::titled_windows_of(pid);
        Self {
            root,
            pid,
            before: before.into_iter().map(|window| window.handle).collect(),
            before_menus: None,
        }
    }

    fn with_context_menus(mut self) -> Self {
        self.before_menus = Some(crate::native::context_menus(self.root));
        self
    }

    fn look(&self) -> Sent {
        Sent {
            opened: self.titles(),
            // A window that closed is not blocked.
            blocked: window::exists(self.root) && !window::is_enabled(self.root),
            dialog: None,
            busy: false,
            menu_opened: self.before_menus.as_ref().is_some_and(|before| {
                crate::native::context_menus(self.root)
                    .iter()
                    .any(|menu| !before.contains(menu))
            }),
        }
    }

    /// [`Self::look`], giving a window that stopped taking input time to show
    /// the dialog it waits on. Applications disable the window before the
    /// dialog is shown, and some disable it while they work, with no dialog.
    fn settled(&self) -> Sent {
        let mut sent = self.look();
        if sent.blocked && sent.opened.is_empty() {
            poll_until(DIALOG_SETTLE, || {
                sent = self.look();
                !sent.blocked || !sent.opened.is_empty()
            });
        }
        if sent.blocked && sent.opened.is_empty() {
            sent.dialog = window::owned_dialog_of(self.root).map(|window| window.title);
        }
        sent
    }

    /// The windows the application opened in answer to what was just posted to
    /// it, and whether the window acted on stopped taking input. Returns as
    /// soon as the application took what was posted: a message sent to it is
    /// answered only once it is done with that, or shows a dialog for it.
    pub(crate) fn answered(&self) -> (Vec<window::WindowInfo>, bool) {
        self.await_taken();
        let blocked = self.settled().blocked;
        (self.windows(), blocked)
    }

    /// Waits, for a moment at most, until the application took what was just
    /// posted to it.
    fn await_taken(&self) {
        /// The first can be answered before what was posted is taken up.
        const ROUNDS: usize = 3;
        for round in 0..ROUNDS {
            if round > 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            if !window::is_responding(self.root, VERIFY_TIMEOUT) {
                break;
            }
        }
    }

    /// Whether the window acted on is gone, as a dialog is once its button
    /// is pressed.
    fn closed(&self) -> bool {
        !window::exists(self.root)
    }

    pub(crate) fn titles(&self) -> Vec<String> {
        self.windows()
            .into_iter()
            .map(|window| window.title)
            .collect()
    }

    /// The titled windows of the application that were not there before.
    pub(crate) fn windows(&self) -> Vec<window::WindowInfo> {
        window::titled_windows_of(self.pid)
            .into_iter()
            .filter(|now| !self.before.contains(&now.handle))
            .collect()
    }
}

/// A COM call handed to the worker thread that makes it.
///
/// Safety: every thread here is in the process's multithreaded apartment, whose
/// interface pointers any of its threads may use.
struct WorkerCall(Box<dyn FnOnce() -> WinResult<()>>);
unsafe impl Send for WorkerCall {}

/// Makes a pattern call without being held up by what it starts.
///
/// Many providers run the click handler inside the call, so a button that opens
/// a modal dialog keeps the call open until the dialog is answered — by the
/// very caller waiting here. The call goes out on a worker thread, and this
/// returns when it does or when the application shows a new window or disables
/// the one acted on.
fn send(owner: isize, call: impl FnOnce() -> WinResult<()> + 'static) -> Result<Sent, String> {
    let watch = OpenedWindows::since_now(window::root_window(owner));
    let sent = send_watched(&watch, call)?;
    crate::delivery::landed();
    Ok(sent)
}

/// Processes with a pattern call that has not returned, once for each call.
static UNFINISHED_CALLS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Whether a pattern call to process `pid` has not returned yet. One that
/// opened a modal dialog returns when the dialog is answered, and until then
/// the application answers no other UI Automation request.
pub(crate) fn has_unfinished_call(pid: u32) -> bool {
    UNFINISHED_CALLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&pid)
        || crate::deadline::is_stalled(pid)
}

/// Whether UI Automation gets an answer from the window `handle` within
/// `wait`.
///
/// While a modal dialog is open, an application that opened it from inside a
/// UI Automation call — made by another program, or by an earlier run of this
/// one — answers no other request until the dialog is answered, and a request
/// then waits past every timeout UI Automation sets. The question goes out on
/// a thread of its own. When it is not answered in time, the process counts
/// as having an unfinished call until it is, so that the windows of the
/// process are read through their messages meanwhile.
pub(crate) fn answers_ui_automation(handle: isize, wait: Duration) -> bool {
    ask_within(handle, wait, move |automation| {
        let window = windows::Win32::Foundation::HWND(handle as *mut _);
        // A window that refuses the question answers it, too.
        let _ = unsafe { automation.ElementFromHandle(window) }
            .and_then(|element| unsafe { element.CurrentName() });
    })
    .is_some()
}

/// Runs `question` against the window `handle`'s application on a thread of
/// its own, and returns its answer when it comes within `wait`. When it does
/// not, the process counts as having an unfinished call until it does (see
/// [`answers_ui_automation`]), and this returns `None`.
pub(crate) fn ask_within<T: Send + 'static>(
    handle: isize,
    wait: Duration,
    question: impl FnOnce(&windows::Win32::UI::Accessibility::IUIAutomation) -> T + Send + 'static,
) -> Option<T> {
    ask_within_counting(handle, wait, true, question)
}

/// [`ask_within`], counting the process as having an unfinished call on a
/// timeout only when `count`: a question held up in this process, by a
/// provider that runs here, does not hold the application's other requests.
pub(crate) fn ask_within_counting<T: Send + 'static>(
    handle: isize,
    wait: Duration,
    count: bool,
    question: impl FnOnce(&windows::Win32::UI::Accessibility::IUIAutomation) -> T + Send + 'static,
) -> Option<T> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let pid = window::process_id(handle);
    // Both change only under the lock of `UNFINISHED_CALLS`, so that the
    // process is counted exactly while a question that timed out is pending.
    let done = Arc::new(AtomicBool::new(false));
    let counted = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = channel();
    let (thread_done, thread_counted) = (Arc::clone(&done), Arc::clone(&counted));
    std::thread::spawn(move || {
        let answer = ComApartment::enter().ok().and_then(|_com| {
            uia::create_automation()
                .ok()
                .map(|automation| question(&automation))
        });
        let mut unfinished = UNFINISHED_CALLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        thread_done.store(true, Ordering::Relaxed);
        if thread_counted.load(Ordering::Relaxed)
            && let Some(index) = unfinished.iter().position(|&each| each == pid)
        {
            unfinished.swap_remove(index);
        }
        drop(unfinished);
        let _ = sender.send(answer);
    });
    match receiver.recv_timeout(wait) {
        Ok(answer) => answer,
        Err(_) => {
            let mut unfinished = UNFINISHED_CALLS
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if count && !done.load(Ordering::Relaxed) {
                counted.store(true, Ordering::Relaxed);
                unfinished.push(pid);
            }
            None
        }
    }
}

/// [`send`] with the windows open before it already known.
fn send_watched(
    watch: &OpenedWindows,
    call: impl FnOnce() -> WinResult<()> + 'static,
) -> Result<Sent, String> {
    send_watched_with(watch, call, |error| {
        format!(
            "The application reported: {}. {MAYBE_SENT}",
            error.message()
        )
    })
}

fn send_watched_with(
    watch: &OpenedWindows,
    call: impl FnOnce() -> WinResult<()> + 'static,
    describe_error: fn(windows::core::Error) -> String,
) -> Result<Sent, String> {
    let call = WorkerCall(Box::new(call));
    let (sender, receiver) = channel();
    let pid = watch.pid;
    UNFINISHED_CALLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(pid);
    std::thread::spawn(move || {
        let call = call;
        let result = match ComApartment::enter() {
            Ok(_com) => (call.0)().map_err(describe_error),
            Err(error) => Err(format!(
                "The worker could not start UI Automation: {error}. {NOT_SENT}"
            )),
        };
        let mut unfinished = UNFINISHED_CALLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = unfinished.iter().position(|&each| each == pid) {
            unfinished.swap_remove(index);
        }
        drop(unfinished);
        let _ = sender.send(result);
    });
    let started = Instant::now();
    let deadline = started + CALL_TIMEOUT;
    loop {
        match receiver.recv_timeout(CALL_POLL) {
            Ok(Ok(())) => {
                return Ok(watch.settled());
            }
            Ok(Err(error)) => {
                let sent = watch.look();
                return if sent.menu_opened {
                    Ok(sent)
                } else {
                    Err(error)
                };
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!("The action ended without a result. {MAYBE_SENT}"));
            }
            Err(RecvTimeoutError::Timeout) => {
                if watch.look().moved_on() {
                    return Ok(watch.settled());
                }
                // An application that does the work in the call itself does
                // not return from it, nor answer anything else, until the
                // work ends: opening a document can take many seconds.
                if started.elapsed() >= BUSY_AFTER
                    && window::exists(watch.root)
                    && !window::is_responding(watch.root, BUSY_PROBE)
                {
                    return Ok(Sent {
                        busy: true,
                        ..watch.look()
                    });
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "The application has not finished the action after {}s. {MAYBE_SENT}",
                        CALL_TIMEOUT.as_secs()
                    ));
                }
            }
        }
    }
}

/// Gets the element's application ready to be acted on.
fn begin(identity: &ElementNode) {
    crate::delivery::attempt();
    let process = window::process_id(identity.owner_handle);
    crate::deadline::involve(process);
    wait_for_observers(Some(process));
    FrontGuard::watch_process(process);
}

/// Performs `action` on a Snapshot element.
pub fn perform(identity: &ElementNode, action: ElementAction) -> Result<Performed, String> {
    perform_measured(identity, action, false, &mut |_| {})
}

/// Performs `action` as [`perform`] does. A double-click calls `before_post`
/// with where its row is once it is selected, just before the double-click
/// is posted, so that what the double-click alone changes can be measured.
///
/// With `watches_on`, the press of a button returns once the application took
/// it, and the caller watches for the window it may still open (see
/// [`Performed::posted`]).
pub fn perform_measured(
    identity: &ElementNode,
    action: ElementAction,
    watches_on: bool,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<Performed, String> {
    begin(identity);
    if action == ElementAction::ContextMenu {
        return context_menu(identity);
    }
    if identity.ia2_target.is_some() {
        if !matches!(action, ElementAction::Auto | ElementAction::Invoke) {
            return Err(format!(
                "The IAccessible2 fallback only supports invoking this element. {NOT_SENT}"
            ));
        }
        let (accessible, _) = ready_ia2_element(identity)?;
        if !ia2::has_default_action(&accessible) {
            return Err(format!(
                "Element {} has no default action. {NOT_SENT}",
                identity.element_id
            ));
        }
        let sent = send(identity.owner_handle, move || ia2::invoke(&accessible))?;
        return Ok(sent.done("invoke", None));
    }
    if action == ElementAction::DoubleClick {
        return double_click(identity, before_post);
    }
    if let Some((list, row)) = list_row(identity) {
        return perform_list_row(identity, list, row, action);
    }
    if action == ElementAction::Select
        && let Some((list, row)) = row_by_messages(identity)
    {
        return perform_list_row(identity, list, row, action);
    }
    if let Some((tree, item)) = tree_item(identity) {
        return perform_tree_item(identity, tree, item, action);
    }
    if let Some((control, index)) = crate::win32_tree::listed_item(identity) {
        return perform_listed_item(identity, control, index, action);
    }
    if let Some(window) = identity.native_window
        && let Some(window) = crate::win32_tree::close_button_of(&identity.runtime_id, window)
    {
        return close_window(identity, window, action);
    }
    if let Some(window) = identity.native_window
        && let Some(document) = crate::win32_tree::document_of(&identity.runtime_id, window)
    {
        return switch_document(identity, document, action);
    }
    if let Some(window) = identity.native_window {
        return perform_native(
            identity,
            native_control(identity, window)?,
            action,
            watches_on,
        );
    }
    let automation = client().map_err(|error| format!("{error}. {NOT_SENT}"))?;
    let element = &ready_element(&automation, identity)?;
    // Invoking an item of a Win32 combo box's list leaves the box as it was in
    // some applications; selecting it the way the box itself does takes.
    if matches!(action, ElementAction::Auto | ElementAction::Invoke)
        && identity.control_type == "listitem"
        && identity
            .supported_actions
            .contains(&SupportedAction::SelectionItem)
        && Control::around_item(&automation, element)
            .is_some_and(|control| control.kind == Kind::ComboBox && control.offers_item_text())
    {
        return select(&automation, element, identity, false);
    }
    match action {
        ElementAction::Auto => {
            match SupportedAction::highest_priority(&identity.supported_actions) {
                Some(SupportedAction::Invoke) => invoke(element, identity, watches_on),
                Some(SupportedAction::SelectionItem) => {
                    select(&automation, element, identity, false)
                }
                Some(SupportedAction::Toggle) => toggle(element, identity, None),
                Some(SupportedAction::ExpandCollapse) => expand(element, identity, None),
                None => default_action(element, identity),
            }
        }
        ElementAction::Invoke => invoke(element, identity, watches_on),
        ElementAction::Select => select(&automation, element, identity, false),
        ElementAction::AddToSelection => select(&automation, element, identity, true),
        ElementAction::Toggle => toggle(element, identity, None),
        // A radio button is turned on by selecting it.
        ElementAction::Check
            if pattern::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId).is_none() =>
        {
            select(&automation, element, identity, false)
        }
        ElementAction::Check => toggle(element, identity, Some(true)),
        ElementAction::Uncheck => toggle(element, identity, Some(false)),
        ElementAction::Expand => expand(element, identity, Some(true)),
        ElementAction::Collapse => expand(element, identity, Some(false)),
        ElementAction::DoubleClick | ElementAction::ContextMenu => {
            unreachable!("these actions are handled above")
        }
    }
}

fn ready_ia2_element(identity: &ElementNode) -> Result<(IAccessible, u32), String> {
    let refuse = |reason: &str| {
        format!(
            "Element {} ({}): {reason}. {NOT_SENT}",
            identity.element_id,
            identity.called()
        )
    };
    if !identity.owner_is_same() || !window::exists(identity.owner_handle) {
        return Err(refuse("its owner window is gone"));
    }
    if !window::is_enabled(window::root_window(identity.owner_handle)) {
        return Err(refuse("a dialog is blocking its window"));
    }
    uia::ensure_com_initialized().map_err(|error| refuse(&error))?;
    let accessible = identity
        .ia2_target
        .as_ref()
        .and_then(|target| target.resolve().ok())
        .ok_or_else(|| refuse("the captured accessibility object is gone"))?;
    let state = ia2::live_state(&accessible)
        .map_err(|_| refuse("the captured accessibility object no longer responds"))?;
    if !ia2::matches_identity(&accessible, identity, state) {
        return Err(refuse("the captured element changed; call Snapshot again"));
    }
    if !ia2::can_act(state) {
        return Err(refuse("the element is disabled or offscreen"));
    }
    Ok((accessible, state))
}

fn context_menu_error(error: windows::core::Error) -> String {
    let code = error.code();
    if code == E_NOTIMPL || code.0 as u32 == UIA_E_NOTSUPPORTED {
        format!("The provider cannot open a context menu. {NO_UIA_ROUTE} {NOT_SENT}")
    } else {
        format!(
            "The application reported: {}. {MAYBE_SENT}",
            error.message()
        )
    }
}

/// Opens a context menu through UI Automation or by posting a single targeted
/// WM_CONTEXTMENU when there is no UIA route.
fn context_menu(identity: &ElementNode) -> Result<Performed, String> {
    const ACTION: &str = "context_menu";
    let refuse = |reason: &str| {
        format!(
            "Element {} ({}): {reason}. {NOT_SENT}",
            identity.element_id,
            identity.called()
        )
    };
    let root = window::root_window(identity.owner_handle);
    let (watch, host, exact_window, x, y) = if let Some(hwnd) = identity.native_window {
        if !identity.owner_is_same() {
            return Err(refuse("its owner window is gone"));
        }
        let (x, y, width, height) =
            window::get_window_rect(hwnd).ok_or_else(|| refuse("its window is gone"))?;
        // An item shares its window with the others, so its own place counts.
        let item = if let Some((tree, handle)) = tree_item(identity) {
            Some(
                crate::tree_view::item_rect(tree, handle)
                    .ok_or_else(|| refuse("the item is not shown"))?,
            )
        } else {
            crate::win32_tree::listed_item(identity)
                .map(|(control, index)| {
                    crate::item_list::item_rect(control, index)
                        .ok_or_else(|| refuse("the item is not shown"))
                })
                .transpose()?
        };
        let (x, y) = item.map_or((x + width / 2, y + height / 2), |rect| {
            ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
        });
        (
            OpenedWindows::since_now(root).with_context_menus(),
            hwnd,
            true,
            x,
            y,
        )
    } else {
        if identity.ia2_target.is_some() {
            return Err(refuse(
                "the captured accessibility object does not support this action",
            ));
        }
        let automation = client().map_err(|error| refuse(&error))?;
        let element = ready_element(&automation, identity)?;
        let watch = OpenedWindows::since_now(root).with_context_menus();
        // Standard HWND-backed controls have a Win32 context-menu route.
        // Their UIA proxies can acknowledge ShowContextMenu without opening one.
        if Control::of(&element).is_none() {
            match element.cast::<IUIAutomationElement3>() {
                Ok(element3) => match send_watched_with(
                    &watch,
                    move || unsafe { element3.ShowContextMenu() },
                    context_menu_error,
                ) {
                    Ok(mut sent) => {
                        if !sent.moved_on() {
                            poll_until(POSTED_CLICK_SETTLE, || {
                                sent = watch.look();
                                sent.moved_on()
                            });
                        }
                        let state = sent.menu_opened.then_some("showing a context menu");
                        return Ok(sent.done(ACTION, state));
                    }
                    Err(error) if has_no_uia_route(&error) => {}
                    Err(error) => return Err(error),
                },
                Err(error) if error.code() == E_NOINTERFACE => {}
                Err(error) => return Err(refuse(&error.message())),
            }
        }
        let element = ready_element(&automation, identity)?;
        let rect = unsafe { element.CurrentBoundingRectangle() }
            .map_err(|error| refuse(&error.message()))?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(refuse("the element is not shown"));
        }
        let exact = unsafe { element.CurrentNativeWindowHandle() }
            .ok()
            .filter(|hwnd| !hwnd.0.is_null());
        let host = exact
            .map(|hwnd| hwnd.0 as isize)
            .or_else(|| hosting_window(&automation, &element))
            .ok_or_else(|| refuse("the element is in no window"))?;
        (
            watch,
            host,
            exact.is_some(),
            rect.left.midpoint(rect.right),
            rect.top.midpoint(rect.bottom),
        )
    };
    if !identity.owner_is_same() {
        return Err(refuse("its owner window is gone"));
    }
    crate::native::post_context_menu(identity.owner_handle, host, exact_window, x, y)?;
    let mut sent = Sent::default();
    poll_until(VERIFY_TIMEOUT, || {
        sent = watch.look();
        sent.moved_on()
    });
    if !sent.moved_on()
        && crate::tree_view::is_tree_view(windows::Win32::Foundation::HWND(host as *mut _))
        && crate::native::post_click(host, x, y, crate::native::PostedButton::Right).is_ok()
    {
        poll_until(VERIFY_TIMEOUT, || {
            sent = watch.look();
            sent.moved_on()
        });
    }
    let state = sent.menu_opened.then_some("showing a context menu");
    Ok(sent.done(ACTION, state))
}

/// Selects the row or item a double-click is aimed at, as the first press of
/// a person's double-click does: the application then acts on the selected
/// one, and that press is not posted (see `post_double_click`). Done before
/// anything else so that what the selection alone changes on screen can be
/// told apart from what the double-click does. Selecting what is already
/// selected does nothing.
///
/// Gives whether the selection changed, or `None` for what has none.
fn select_before_double_click(identity: &ElementNode) -> Result<Option<bool>, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    match identity.native_window {
        Some(_) if let Some((tree, item)) = tree_item(identity) => {
            let change = crate::tree_view::selected_item(tree) != Some(item);
            if change {
                crate::tree_view::select_item(tree, item).map_err(refuse)?;
                wait_for_native_selection(|timeout_ms| {
                    crate::tree_view::selected_item_with_timeout(tree, timeout_ms) == Some(item)
                });
            }
            Ok(Some(change))
        }
        _ if let Some((list, row)) = row_by_messages(identity) => {
            let change = crate::list_view::is_row_selected(list, row) != Some(true);
            if change {
                crate::list_view::select_row(list, row).map_err(refuse)?;
                wait_for_native_selection(|timeout_ms| {
                    crate::list_view::is_row_selected_with_timeout(list, row, timeout_ms)
                        == Some(true)
                });
            }
            Ok(Some(change))
        }
        Some(_) if let Some((control, index)) = crate::win32_tree::listed_item(identity) => {
            let change = crate::item_list::is_selected(control, index) != Some(true);
            if change {
                perform_listed_item(identity, control, index, ElementAction::Select)?;
                // Some selection notifications are posted. The control's
                // state can change before the app handles the notification.
                std::thread::sleep(SELECTION_SETTLE);
            }
            Ok(Some(change))
        }
        Some(_) => Ok(None),
        None => {
            let automation = client().map_err(refuse)?;
            let element = ready_element(&automation, identity)?;
            select_item_before_double_click(&element, identity)
        }
    }
}

/// The standard tree and list view report selection changes synchronously.
/// A synchronous read confirms that the control answers and kept the selection.
/// Both the read and the pause between attempts fit within the wait budget.
fn wait_for_native_selection(mut selected: impl FnMut(u32) -> bool) {
    let deadline = Instant::now() + SELECTION_SETTLE;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.min(POLL_INTERVAL).as_millis() as u32;
        if timeout_ms == 0 || selected(timeout_ms) {
            return;
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Whether the row or item `identity` is selected now; `None` when it has no
/// selection or does not tell.
pub(crate) fn is_selected(identity: &ElementNode) -> Option<bool> {
    if !identity.owner_is_same() {
        return None;
    }
    if let Some((list, row)) = row_by_messages(identity) {
        return crate::list_view::is_row_selected(list, row);
    }
    if identity.native_window.is_some() {
        return if let Some((tree, item)) = tree_item(identity) {
            Some(crate::tree_view::selected_item(tree) == Some(item))
        } else {
            let (control, index) = crate::win32_tree::listed_item(identity)?;
            crate::item_list::is_selected(control, index)
        };
    }
    let automation = client().ok()?;
    let element = ready_element(&automation, identity).ok()?;
    let item = pattern::<IUIAutomationSelectionItemPattern>(&element, UIA_SelectionItemPatternId)?;
    Some(unsafe { item.CurrentIsSelected() }.ok()?.as_bool())
}

fn select_item_before_double_click(
    element: &IUIAutomationElement,
    identity: &ElementNode,
) -> Result<Option<bool>, String> {
    let Some(item) =
        pattern::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId)
    else {
        return Ok(None);
    };
    let change = !unsafe { item.CurrentIsSelected() }.is_ok_and(|value| value.as_bool());
    if change {
        unsafe { item.Select() }.map_err(|error| {
            format!(
                "Element {} ({}) could not be selected: {error}. {NOT_SENT}",
                identity.element_id,
                identity.called()
            )
        })?;
        // Some applications take in a new selection a moment later and,
        // doing so, drop a double-click that came in between.
        std::thread::sleep(SELECTION_SETTLE);
    }
    Ok(Some(change))
}

/// Double-clicks an element by posting mouse messages to the window under its
/// center. UI Automation has no pattern for it, and some applications act
/// only on a double-click, such as adding a part to a layout from a list.
fn double_click(
    identity: &ElementNode,
    before_post: &mut dyn FnMut(ScreenRect),
) -> Result<Performed, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let id = identity.element_id;
    let name = identity.called();
    let mut selected_first = None;
    // The row is selected first, which can scroll it: where it is is read
    // after that, not taken from the Snapshot.
    let (host, rect) = match identity.native_window {
        Some(window) if let Some((tree, item)) = tree_item(identity) => {
            if !identity.owner_is_same() || !window::exists(window) {
                return Err(refuse(format!("Element {id} ({name}) is gone")));
            }
            selected_first = select_before_double_click(identity)?;
            let rect = crate::tree_view::item_rect(tree, item).ok_or_else(|| {
                refuse(format!(
                    "Element {id} ({name}) is not in the tree any more{SELECTED_FIRST}"
                ))
            })?;
            (window, (rect.left, rect.top, rect.right, rect.bottom))
        }
        _ if let Some((list, row)) = row_by_messages(identity) => {
            let window = list.0 as isize;
            if !identity.owner_is_same() || !window::exists(window) {
                return Err(refuse(format!("Element {id} ({name}) is gone")));
            }
            selected_first = select_before_double_click(identity)?;
            let rect = crate::list_view::row_rect(list, row).ok_or_else(|| {
                refuse(format!(
                    "Element {id} ({name}) is not in the list any more{SELECTED_FIRST}"
                ))
            })?;
            // A row reaches as far as its columns do, past what its list
            // shows: its middle is taken in the part that shows.
            let shown = crate::win32_tree::rect_of(list);
            let (left, right) = (rect.left.max(shown.left), rect.right.min(shown.right));
            (
                window,
                if left < right {
                    (left, rect.top, right, rect.bottom)
                } else {
                    (rect.left, rect.top, rect.right, rect.bottom)
                },
            )
        }
        Some(window) if let Some((control, index)) = crate::win32_tree::listed_item(identity) => {
            selected_first = select_before_double_click(identity)?;
            let rect = crate::item_list::item_rect(control, index).ok_or_else(|| {
                refuse(format!(
                    "Element {id} ({name}) is not in the list any more{SELECTED_FIRST}"
                ))
            })?;
            (window, (rect.left, rect.top, rect.right, rect.bottom))
        }
        Some(window) => {
            if !identity.owner_is_same() || !window::exists(window) {
                return Err(refuse(format!("Element {id} ({name}) is gone")));
            }
            let (left, top, width, height) = window::get_window_rect(window)
                .ok_or_else(|| refuse(format!("Element {id} ({name}) is gone")))?;
            (window, (left, top, left + width, top + height))
        }
        None => {
            let automation = client().map_err(refuse)?;
            let element = ready_element(&automation, identity)?;
            let host = hosting_window(&automation, &element)
                .ok_or_else(|| refuse(format!("Element {id} ({name}) is in no window")))?;
            selected_first = select_item_before_double_click(&element, identity)?;
            let rect = unsafe { element.CurrentBoundingRectangle() }.map_err(|error| {
                refuse(format!(
                    "Element {id} ({name}) has no place: {error}{SELECTED_FIRST}"
                ))
            })?;
            if rect.right <= rect.left || rect.bottom <= rect.top {
                return Err(refuse(format!(
                    "Element {id} ({name}) is not shown, so there is nothing to double-click{SELECTED_FIRST}"
                )));
            }
            // A row reaches as far as its columns do, past what its window
            // shows: its middle is taken in the part that shows.
            let shown = window::get_window_rect(host)
                .map(|(left, top, width, height)| {
                    (
                        rect.left.max(left),
                        rect.top.max(top),
                        rect.right.min(left + width),
                        rect.bottom.min(top + height),
                    )
                })
                .unwrap_or((rect.left, rect.top, rect.right, rect.bottom));
            if shown.2 <= shown.0 || shown.3 <= shown.1 {
                return Err(refuse(format!(
                    "Element {id} ({name}) is scrolled out of view, so there is nothing to double-click{SELECTED_FIRST}"
                )));
            }
            (host, shown)
        }
    };
    let (x, y) = ((rect.0 + rect.2) / 2, (rect.1 + rect.3) / 2);
    let root = window::root_window(identity.owner_handle);
    if !window::is_enabled(root) {
        return Err(refuse(format!(
            "Element {id} ({name}) is in a window a dialog is blocking; answer the dialog first{SELECTED_FIRST}"
        )));
    }
    before_post(rect);
    let watch = OpenedWindows::since_now(root);
    crate::native::post_double_click(host, x, y)?;
    let posted = Instant::now();
    // Until the application has taken it. What it shows for it later is
    // looked for while the window is read for what changed.
    watch.answered();
    let sent = watch.settled();
    Ok(Performed {
        selected_first,
        posted: (!sent.moved_on() && !watch.closed()).then_some(posted),
        ..sent.done("double_click", None)
    })
}

/// Said when a double-click stops after its row was selected: the selection
/// stays, though the double-click was not sent.
const SELECTED_FIRST: &str = " (the row was selected for it first)";

/// A screen rectangle, `(left, top, right, bottom)`.
pub type ScreenRect = (i32, i32, i32, i32);

/// The window of the element itself, or of the nearest element above it that
/// has one. A list's rows have none of their own.
fn hosting_window(automation: &IUIAutomation, element: &IUIAutomationElement) -> Option<isize> {
    let walker = unsafe { automation.RawViewWalker() }.ok()?;
    let mut current = element.clone();
    for _ in 0..16 {
        if let Ok(handle) = unsafe { current.CurrentNativeWindowHandle() }
            && !handle.0.is_null()
        {
            return Some(handle.0 as isize);
        }
        current = unsafe { walker.GetParentElement(&current) }.ok()?;
    }
    None
}

fn unsupported(identity: &ElementNode, what: &str) -> String {
    let offers: Vec<&str> = identity
        .supported_actions
        .iter()
        .map(|action| action.name())
        .collect();
    format!(
        "Element {} ({}) does not support {what}. Its actions: {}. {NO_UIA_ROUTE} {NOT_SENT}",
        identity.element_id,
        identity.called(),
        if offers.is_empty() {
            "none".to_string()
        } else {
            offers.join(", ")
        }
    )
}

/// Presses a Win32 `Button` control by posting its click message.
///
/// `Invoke` on one runs the click handler while the application is still
/// answering that call. If the handler opens a dialog, UI Automation can reach
/// nothing in the process until the dialog is answered, which then only a
/// person can do. A posted click is handled like any other.
///
/// `None` when the element is something else. Check boxes and radio buttons
/// are `Button` controls too.
fn click_native_button(
    element: &IUIAutomationElement,
    owner: isize,
) -> Option<Result<Sent, String>> {
    Some(click_and_watch(native_button(element)?, owner))
}

fn native_button(element: &IUIAutomationElement) -> Option<Control> {
    Control::of(element).filter(|control| control.kind == Kind::Button)
}

/// Presses `button`. With `watches_on`, returns once the application is through
/// with the click rather than when the time for a window to open is up.
fn press_button(button: Control, owner: isize, watches_on: bool) -> Result<Performed, String> {
    if !watches_on {
        return Ok(click_and_watch(button, owner)?.done("invoke", None));
    }
    let watch = OpenedWindows::since_now(window::root_window(owner));
    button.click()?;
    let posted = Instant::now();
    watch.await_taken();
    let sent = watch.look();
    let unseen = !sent.moved_on() && !watch.closed();
    // A window disabled for a dialog shows the dialog a moment later.
    let sent = if unseen { sent } else { watch.settled() };
    Ok(Performed {
        posted: unseen.then_some(posted),
        ..sent.done("invoke", None)
    })
}

/// Presses the close button of `window`, read through window messages, with
/// the command its title bar sends.
fn close_window(
    identity: &ElementNode,
    window: windows::Win32::Foundation::HWND,
    action: ElementAction,
) -> Result<Performed, String> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_CLOSE, WM_SYSCOMMAND};
    let id = identity.element_id;
    let name = identity.called();
    if !matches!(action, ElementAction::Auto | ElementAction::Invoke) {
        return Err(format!(
            "Element {id} ({name}) can only be pressed. {NOT_SENT}"
        ));
    }
    if !window::exists(window.0 as isize) || !identity.owner_is_same() {
        return Err(format!("Element {id} ({name}) is gone. {NOT_SENT}"));
    }
    let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
    unsafe {
        PostMessageW(
            Some(window),
            WM_SYSCOMMAND,
            WPARAM(SC_CLOSE as usize),
            LPARAM(0),
        )
    }
    .map_err(|error| format!("Element {id} ({name}) could not be pressed: {error}. {NOT_SENT}"))?;
    let mut sent = Sent::default();
    poll_until(POSTED_CLICK_SETTLE, || {
        sent = watch.look();
        sent.moved_on() || watch.closed()
    });
    if sent.moved_on() {
        sent = watch.settled();
    }
    Ok(sent.done("invoke", None))
}

/// Brings `document` to the front of the document area it is in.
fn switch_document(
    identity: &ElementNode,
    document: windows::Win32::Foundation::HWND,
    action: ElementAction,
) -> Result<Performed, String> {
    use crate::win32_tree::{activate_document, active_document};
    use ElementAction as A;
    const ACTION: &str = "select";
    let id = identity.element_id;
    let name = identity.called();
    if !matches!(action, A::Auto | A::Select | A::Invoke | A::AddToSelection) {
        return Err(unsupported(identity, action_name(action)));
    }
    if !window::exists(document.0 as isize) || !identity.owner_is_same() {
        return Err(format!("Element {id} ({name}) is gone. {NOT_SENT}"));
    }
    let root = window::root_window(identity.owner_handle);
    if !window::is_enabled(root) {
        return Err(format!(
            "Element {id} ({name}): a dialog is blocking its window. {NOT_SENT}"
        ));
    }
    if active_document(document) == Some(document) {
        return Ok(already(ACTION, "selected"));
    }
    let watch = OpenedWindows::since_now(root);
    if activate_document(document).is_none() {
        return Err(format!(
            "Element {id} ({name}): the document area did not answer. {MAYBE_SENT}"
        ));
    }
    if poll_until(VERIFY_TIMEOUT, || {
        active_document(document) == Some(document)
    }) {
        Ok(watch.look().done(ACTION, Some("selected")))
    } else {
        Err(format!(
            "Element {id} ({name}) is still not the document in front. {WAS_SENT}"
        ))
    }
}

fn click_and_watch(button: Control, owner: isize) -> Result<Sent, String> {
    let watch = OpenedWindows::since_now(window::root_window(owner));
    button.click()?;
    let mut sent = Sent::default();
    poll_until(POSTED_CLICK_SETTLE, || {
        sent = watch.look();
        sent.moved_on() || watch.closed()
    });
    // A window disabled for a dialog shows the dialog a moment later.
    if sent.moved_on() {
        sent = watch.settled();
    }
    Ok(sent)
}

fn invoke(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    watches_on: bool,
) -> Result<Performed, String> {
    if let Some(button) = native_button(element) {
        return press_button(button, identity.owner_handle, watches_on);
    }
    let invoke = pattern::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId)
        .ok_or_else(|| unsupported(identity, "invoke"))?;
    let sent = send(identity.owner_handle, move || unsafe { invoke.Invoke() })?;
    Ok(sent.done("invoke", None))
}

/// Presses a control that exposes no pattern of its own but names a default
/// action through the older accessibility interface, as custom toolbars do.
fn default_action(
    element: &IUIAutomationElement,
    identity: &ElementNode,
) -> Result<Performed, String> {
    // The default action of a field only puts the caret in it.
    let is_field = matches!(identity.control_type.as_str(), "edit" | "document");
    let legacy =
        pattern::<IUIAutomationLegacyIAccessiblePattern>(element, UIA_LegacyIAccessiblePatternId)
            .filter(|legacy| {
                !is_field
                    && unsafe { legacy.CurrentDefaultAction() }.is_ok_and(|name| !name.is_empty())
            })
            .ok_or_else(|| {
                format!(
                    "Element {} has no supported semantic UIA action. {NO_UIA_ROUTE} {NOT_SENT}",
                    identity.element_id
                )
            })?;
    let sent = send(identity.owner_handle, move || unsafe {
        legacy.DoDefaultAction()
    })?;
    Ok(sent.done("press", None))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TabControlKey {
    owner: isize,
    pid: u32,
    control_class: String,
    automation_id: String,
    parent_runtime_id: Vec<i32>,
}

const MAX_REFUSED_TABS: usize = 64;

#[derive(Default)]
struct RefusedTabs {
    keys: Vec<TabControlKey>,
}

impl RefusedTabs {
    fn contains(&mut self, key: &TabControlKey, alive: impl Fn(&TabControlKey) -> bool) -> bool {
        self.keys.retain(|known| alive(known));
        self.keys.contains(key)
    }

    fn insert(&mut self, key: TabControlKey, alive: impl Fn(&TabControlKey) -> bool) {
        self.keys.retain(|known| alive(known));
        self.keys.retain(|known| known != &key);
        if self.keys.len() >= MAX_REFUSED_TABS {
            self.keys.remove(0);
        }
        self.keys.push(key);
    }

    fn remove(&mut self, key: &TabControlKey) {
        self.keys.retain(|known| known != key);
    }
}

fn refused_tabs() -> &'static Mutex<RefusedTabs> {
    static REFUSED_TABS: OnceLock<Mutex<RefusedTabs>> = OnceLock::new();
    REFUSED_TABS.get_or_init(|| Mutex::new(RefusedTabs::default()))
}

fn tab_key_alive(key: &TabControlKey) -> bool {
    window::exists(key.owner) && window::process_id(key.owner) == key.pid
}

fn tab_control_key(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    identity: &ElementNode,
) -> Option<TabControlKey> {
    let pid = window::process_id(identity.owner_handle);
    if pid == 0 {
        return None;
    }
    let walker = unsafe { automation.RawViewWalker() }.ok()?;
    let parent = unsafe { walker.GetParentElement(element) }.ok()?;
    let raw_id = unsafe { parent.GetRuntimeId() }.ok()?;
    let parent_runtime_id = unsafe { crate::uia::runtime_id_from_safe_array(raw_id) }.ok()?;
    if parent_runtime_id.is_empty() {
        return None;
    }
    let control_class = unsafe { parent.CurrentClassName() }
        .ok()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let automation_id = unsafe { parent.CurrentAutomationId() }
        .ok()
        .map(|s| s.to_string())
        .unwrap_or_default();
    Some(TabControlKey {
        owner: identity.owner_handle,
        pid,
        control_class,
        automation_id,
        parent_runtime_id,
    })
}

fn select(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    identity: &ElementNode,
    add: bool,
) -> Result<Performed, String> {
    let item = pattern::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId)
        .ok_or_else(|| unsupported(identity, "select"))?;
    let selected = || unsafe { item.CurrentIsSelected() }.map(|selected| selected.as_bool());
    let is_radio = identity.control_type == "radiobutton";
    if (add || is_radio) && selected() == Ok(true) {
        return Ok(already("select", "selected"));
    }
    let is_tab = identity.control_type == "tabitem";
    let tab_key = (is_tab && !add)
        .then(|| tab_control_key(automation, element, identity))
        .flatten();
    if let Some(key) = &tab_key
        && refused_tabs()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(key, tab_key_alive)
    {
        if selected() == Ok(true) {
            return Ok(already("select", "selected"));
        }
        let result = click_tab(element, identity, &selected);
        if result.is_err() {
            refused_tabs()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(key);
        }
        return result;
    }
    // UI Automation changes the selection of a Win32 list box, combo box or tab
    // control without the application hearing of it.
    let container = Control::around_item(automation, element);
    if let Some(combo) = container.filter(|control| control.offers_item_text())
        && let Some(changed) = combo.select_combo_item(&identity.name)?
    {
        return Ok(if changed {
            Sent::default().done("select", Some("selected"))
        } else {
            already("select", "selected")
        });
    }
    let tab_before = container.and_then(Control::current_tab);
    // Selecting a Win32 radio button through UI Automation does nothing.
    let clicked = is_radio
        .then(|| click_native_button(element, identity.owner_handle))
        .flatten();
    let sent = match clicked {
        Some(sent) => sent?,
        None => {
            let call = item.clone();
            let sent = send(identity.owner_handle, move || unsafe {
                if add {
                    call.AddToSelection()
                } else {
                    call.Select()
                }
            });
            match sent {
                Ok(sent) => sent,
                // An application can answer the call with an error and
                // still select the item, as some tab controls do for a tab
                // that was selected already.
                Err(_) if !add && selected() == Ok(true) => {
                    return Ok(Sent::default().done("select", Some("selected")));
                }
                Err(error) => {
                    // Some tab controls refuse UI Automation's selection and
                    // take only a click on the tab, and show a click at once.
                    let settle = if is_tab { TAB_SETTLE } else { VERIFY_TIMEOUT };
                    let refused = refused_if_unselected(error, &selected, identity, settle);
                    if is_tab && refused.contains(NO_UIA_ROUTE) {
                        let result = click_tab(element, identity, &selected);
                        if result.is_ok()
                            && let Some(key) = tab_key
                        {
                            refused_tabs()
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(key, tab_key_alive);
                        }
                        return result;
                    }
                    return Err(refused);
                }
            }
        }
    };
    if let Some(list) = container.filter(|control| control.kind == Kind::ListBox) {
        list.notify_list_selection()?;
    }
    if let Some((tabs, before)) = container.zip(tab_before) {
        tabs.switch_tab(before)?;
    }
    if sent.moved_on() {
        return Ok(sent.done("select", None));
    }
    // A tab or menu can replace its own items, so an item that cannot be read
    // any more says nothing either way.
    let mut now = Ok(false);
    poll_until(VERIFY_TIMEOUT, || {
        now = selected();
        now != Ok(false)
    });
    match now {
        Ok(true) => Ok(sent.done("select", Some("selected"))),
        Ok(false) => Err(format!(
            "Element {} ({}) is still not selected: the control did not accept it. {WAS_SENT}",
            identity.element_id,
            identity.called()
        )),
        Err(_) => Ok(sent.done("select", None)),
    }
}

/// Selects the tab `element` by posting its window a click on it, without the
/// mouse, and reads back whether it took.
fn click_tab(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    selected: &impl Fn() -> windows::core::Result<bool>,
) -> Result<Performed, String> {
    let rect = unsafe { element.CurrentBoundingRectangle() }.map_err(|error| {
        format!(
            "The tab could not be located: {}. {NOT_SENT}",
            error.message()
        )
    })?;
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return Err(format!(
            "Element {} ({}) is not shown, so it cannot be clicked. {NOT_SENT}",
            identity.element_id,
            identity.called()
        ));
    }
    let (x, y) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    crate::native::post_click(
        identity.owner_handle,
        x,
        y,
        crate::native::PostedButton::Left,
    )?;
    if poll_until(VERIFY_TIMEOUT, || selected() == Ok(true)) {
        return Ok(Sent::default().done("click", Some("selected")));
    }
    Err(format!(
        "Element {} ({}) refused UI Automation's selection, and a click posted on it did not select it either. {WAS_SENT}",
        identity.element_id,
        identity.called()
    ))
}

/// A selection the application answered with an error, as some tab controls
/// do, said nothing about whether it took. When the item is still not
/// selected once it settles, it did not: nothing changed, and the caller may
/// reach it another way.
fn refused_if_unselected(
    error: String,
    selected: &impl Fn() -> windows::core::Result<bool>,
    identity: &ElementNode,
    settle: Duration,
) -> String {
    // A call that timed out or ended without a result may still be carried
    // out later; only one the application answered with an error is over.
    if !error.starts_with("The application reported:") || !error.ends_with(MAYBE_SENT) {
        return error;
    }
    let mut now = Ok(false);
    poll_until(settle, || {
        now = selected();
        now != Ok(false)
    });
    if now != Ok(false) {
        return error;
    }
    format!(
        "{} Element {} ({}) is still not selected, so it took no effect. {NO_UIA_ROUTE} {NOT_SENT}",
        error.trim_end_matches(MAYBE_SENT).trim_end(),
        identity.element_id,
        identity.called()
    )
}

pub(crate) fn toggle_state_name(state: ToggleState) -> &'static str {
    match state {
        s if s == ToggleState_On => "checked",
        s if s == ToggleState_Off => "unchecked",
        _ => "partly checked",
    }
}

/// Toggles once, or with `want` until the box is on or off.
fn toggle(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    want: Option<bool>,
) -> Result<Performed, String> {
    let toggle = pattern::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId)
        .ok_or_else(|| unsupported(identity, "toggle"))?;
    let read = || unsafe { toggle.CurrentToggleState() };
    let target = want.map(|on| if on { ToggleState_On } else { ToggleState_Off });
    let mut state = read()
        .map_err(|error| format!("The toggle state could not be read: {error}. {NOT_SENT}"))?;
    if target == Some(state) {
        return Ok(already("toggle", toggle_state_name(state)));
    }
    // A box with a third state can need two steps.
    let steps = if want.is_some() { 2 } else { 1 };
    let mut sent = Sent::default();
    for step in 0..steps {
        sent = match click_native_button(element, identity.owner_handle) {
            Some(sent) if step == 0 => sent?,
            Some(sent) => sent.map_err(|error| error.replace(NOT_SENT, MAYBE_SENT))?,
            None => {
                let call = toggle.clone();
                send(identity.owner_handle, move || unsafe { call.Toggle() })?
            }
        };
        if sent.moved_on() {
            return Ok(sent.done("toggle", None));
        }
        let before = state;
        let changed = poll_until(VERIFY_TIMEOUT, || {
            state = read().unwrap_or(state);
            state != before
        });
        if !changed || target.is_none_or(|target| state == target) {
            break;
        }
    }
    if target.is_some_and(|target| state != target) {
        return Err(format!(
            "Element {} ({}) was toggled but is {}. {WAS_SENT}",
            identity.element_id,
            identity.called(),
            toggle_state_name(state)
        ));
    }
    Ok(sent.done("toggle", Some(toggle_state_name(state))))
}

pub(crate) fn expand_state_name(state: ExpandCollapseState) -> Option<&'static str> {
    match state {
        s if s == ExpandCollapseState_Expanded => Some("expanded"),
        s if s == ExpandCollapseState_Collapsed => Some("collapsed"),
        s if s == ExpandCollapseState_PartiallyExpanded => Some("partly expanded"),
        _ => None,
    }
}

/// How often an ignored expand or collapse is repeated, and how long each gets.
/// Repeating is safe: it is only done while the state shows nothing happened.
const DISCLOSURE_TRIES: usize = 3;
const DISCLOSURE_PATIENCE: Duration = Duration::from_millis(300);
/// How long a list has to stay open to count as open.
const LIST_STAYS: Duration = Duration::from_millis(80);

/// How often a list is opened to pick from it, how long its items get to show,
/// and the choice to take effect.
const PICK_TRIES: usize = 12;
const LIST_PATIENCE: Duration = Duration::from_millis(150);
const PICK_PATIENCE: Duration = Duration::from_millis(250);

/// Expands or collapses until the control says it is. Returns what the last
/// call did, whether the state was reached, and the state.
fn drive_disclosure(
    pattern: &IUIAutomationExpandCollapsePattern,
    owner: isize,
    open: bool,
) -> Result<(Sent, bool, ExpandCollapseState), String> {
    let target = if open {
        ExpandCollapseState_Expanded
    } else {
        ExpandCollapseState_Collapsed
    };
    let read = || unsafe { pattern.CurrentExpandCollapseState() };
    let before = read().unwrap_or(ExpandCollapseState_LeafNode);
    let mut now = before;
    let mut sent = Sent::default();
    for _ in 0..DISCLOSURE_TRIES {
        let call = pattern.clone();
        sent = send(owner, move || unsafe {
            if open { call.Expand() } else { call.Collapse() }
        })?;
        let reached = poll_until(DISCLOSURE_PATIENCE, || {
            now = read().unwrap_or(now);
            now == target
        });
        if reached || sent.moved_on() || now != before {
            return Ok((sent, reached, now));
        }
    }
    Ok((sent, false, now))
}

/// Expands or collapses; without `want`, whichever the control is not.
fn expand(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    want: Option<bool>,
) -> Result<Performed, String> {
    const ACTION: &str = "expand_collapse";
    let combo = Control::of(element).filter(|control| control.kind == Kind::ComboBox);
    if let Some(combo) = combo {
        let name = |open| if open { "expanded" } else { "collapsed" };
        let now = combo.is_dropped_down()?;
        let open = want.unwrap_or(!now);
        if open == now {
            return Ok(already(ACTION, name(open)));
        }
        combo.drop_down(open)?;
        return Ok(Sent::default().done(ACTION, Some(name(combo.is_dropped_down()?))));
    }
    let expand =
        pattern::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId)
            .ok_or_else(|| unsupported(identity, ACTION))?;
    let read = || unsafe { expand.CurrentExpandCollapseState() };
    let state = read()
        .map_err(|error| format!("The expanded state could not be read: {error}. {NOT_SENT}"))?;
    if state == ExpandCollapseState_LeafNode {
        return Err(format!(
            "Element {} ({}) has nothing inside to show. {NOT_SENT}",
            identity.element_id,
            identity.called()
        ));
    }
    let open = want.unwrap_or(state != ExpandCollapseState_Expanded);
    let target = if open {
        ExpandCollapseState_Expanded
    } else {
        ExpandCollapseState_Collapsed
    };
    if state == target {
        return Ok(already(ACTION, if open { "expanded" } else { "collapsed" }));
    }
    let (sent, reached, now) = drive_disclosure(&expand, identity.owner_handle, open)?;
    let stays = || !poll_until(LIST_STAYS, || read() != Ok(ExpandCollapseState_Expanded));
    if open && identity.control_type == "combobox" && !sent.moved_on() && !(reached && stays()) {
        return Err(format!(
            "The list of element {} ({}) did not stay open, as in a browser in the \
             background. Choose an item by its text with Type instead. {WAS_SENT}",
            identity.element_id,
            identity.called()
        ));
    }
    if !reached && want.is_some() && !sent.moved_on() {
        return Err(format!(
            "Element {} ({}) is still {}. {MAYBE_SENT}",
            identity.element_id,
            identity.called(),
            expand_state_name(now).unwrap_or("in its earlier state")
        ));
    }
    Ok(sent.done(ACTION, expand_state_name(now)))
}

/// The control behind an element read through window messages, ready to be
/// acted on.
fn native_control(identity: &ElementNode, window: isize) -> Result<Control, String> {
    let id = identity.element_id;
    let name = identity.called();
    if !identity.owner_is_same() {
        return Err(format!(
            "{}. {NOT_SENT}",
            uia::OWNER_REPLACED.trim_end_matches('.')
        ));
    }
    if identity.control_type == "slider" && window::exists(window) {
        return Err(format!(
            "Element {id} ({name}) is a slider its window could only be asked the position of; \
             it cannot be set while the application answers no UI Automation. {NOT_SENT}"
        ));
    }
    let control = Control::from_window(window)
        .filter(|control| window::exists(window) && control.kind != Kind::ListBox)
        .ok_or_else(|| format!("Element {id} ({name}) is gone. {NOT_SENT}"))?;
    if !window::is_enabled(window::root_window(identity.owner_handle)) {
        return Err(format!(
            "Element {id} ({name}) is in a window a dialog is blocking; answer the dialog \
             first. {NOT_SENT}"
        ));
    }
    if !poll_until(READY_TIMEOUT, || control.is_usable()) {
        return Err(format!("Element {id} ({name}) is disabled. {NOT_SENT}"));
    }
    Ok(control)
}

/// All a field or combo box holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FullValue {
    Text(String),
    /// It hides what it holds, or may: a password is never read.
    Protected,
    Unavailable,
}

/// Fetch a single field on demand. Never fall back to reading a secret as text.
pub(crate) fn full_value(identity: &ElementNode) -> FullValue {
    let read = || -> Option<FullValue> {
        if !matches!(identity.control_type.as_str(), "edit" | "combobox")
            || identity.ia2_target.is_some()
        {
            return None;
        }
        // A combo box's text is that of the field in it, when it has one.
        let whole = |control: Control| {
            let field = control.combo_field().unwrap_or(control);
            if field.is_password() {
                return Some(FullValue::Protected);
            }
            field.whole_text().map(FullValue::Text)
        };
        if let Some(handle) = identity.native_window {
            let control = native_control(identity, handle).ok()?;
            return matches!(control.kind, Kind::Edit | Kind::ComboBox)
                .then(|| whole(control))
                .flatten();
        }
        let element = ready_element(&client().ok()?, identity).ok()?;
        if unsafe { element.CurrentIsPassword() }.ok()?.as_bool() {
            return Some(FullValue::Protected);
        }
        if let Some(combo) = Control::of(&element).filter(|control| control.kind == Kind::ComboBox)
        {
            return whole(combo);
        }
        let value = pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId)?;
        unsafe { value.CurrentValue() }
            .ok()
            .map(|value| FullValue::Text(value.to_string()))
    };
    read().unwrap_or(FullValue::Unavailable)
}

/// The Win32 edit control a field is, if it is one.
pub(crate) fn edit_control(identity: &ElementNode) -> Option<Control> {
    /// How UI Automation's runtime id of an element that is a whole window
    /// begins, the window's handle after it.
    const A_WINDOW: i32 = 42;
    if identity.ia2_target.is_some() {
        return None;
    }
    // Spares finding the element again.
    if let [A_WINDOW, window] = identity.runtime_id[..]
        && window::root_window(window as isize) == window::root_window(identity.owner_handle)
        && let Some(control) = Control::from_window(window as isize)
        && control.kind == Kind::Edit
    {
        return Some(control);
    }
    match identity.native_window {
        Some(window) => Control::from_window(window),
        None => {
            let element = ready_element(&client().ok()?, identity).ok()?;
            field_of_spinner(identity, &element).or_else(|| Control::of(&element))
        }
    }
    .filter(|control| control.kind == Kind::Edit)
}

fn check_name(state: isize) -> &'static str {
    match state {
        1 => "checked",
        2 => "partly checked",
        _ => "unchecked",
    }
}

/// [`perform`] on a control read through window messages: its click message
/// for a button, check box or radio button, and the drop-down messages for a
/// combo box.
/// The list view and row of a list view row read through window messages.
fn list_row(identity: &ElementNode) -> Option<(windows::Win32::Foundation::HWND, usize)> {
    let list = identity.list_view?;
    if !crate::win32_tree::read_here(&identity.runtime_id) {
        return None;
    }
    let row = crate::list_view::row_of(&identity.automation_id)?;
    Some((windows::Win32::Foundation::HWND(list as *mut _), row))
}

/// The list view and row of `identity`, when the list view's messages reach
/// it: one read through them, or one UI Automation gave whose list view still
/// shows the same text in that row. UI Automation finds a row by going through
/// those before it, which takes as long as the list is.
fn row_by_messages(identity: &ElementNode) -> Option<(windows::Win32::Foundation::HWND, usize)> {
    if let Some(known) = list_row(identity) {
        return Some(known);
    }
    let list = identity
        .list_view
        .filter(|_| identity.native_window.is_none() && identity.control_type == "listitem")?;
    let row = crate::list_view::row_of(&identity.automation_id)?;
    let usable = identity.owner_is_same()
        && window::is_shown(list)
        && window::is_enabled(list)
        && window::is_enabled(window::root_window(identity.owner_handle));
    let name = usable.then(|| crate::list_view::row_name(list, row))??;
    (name == identity.name.trim())
        .then_some((windows::Win32::Foundation::HWND(list as *mut _), row))
}

/// The tree view and item of a tree view item read through window messages.
fn tree_item(identity: &ElementNode) -> Option<(windows::Win32::Foundation::HWND, isize)> {
    let tree = windows::Win32::Foundation::HWND(identity.native_window? as *mut _);
    if !crate::win32_tree::read_here(&identity.runtime_id) || identity.control_type != "treeitem" {
        return None;
    }
    Some((tree, crate::tree_view::item_of(&identity.runtime_id)?))
}

/// [`perform_native`] on a tree view item: it is selected, expanded or
/// collapsed with the tree view's own messages.
fn perform_tree_item(
    identity: &ElementNode,
    tree: windows::Win32::Foundation::HWND,
    item: isize,
    action: ElementAction,
) -> Result<Performed, String> {
    use ElementAction as A;
    let id = identity.element_id;
    let name = identity.called();
    if !window::exists(tree.0 as isize) || !identity.owner_is_same() {
        return Err(format!("Element {id} ({name}) is gone. {NOT_SENT}"));
    }
    let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
    match action {
        A::Auto | A::Select | A::AddToSelection | A::Invoke => {
            const ACTION: &str = "select";
            if crate::tree_view::selected_item(tree) == Some(item) {
                return Ok(already(ACTION, "selected"));
            }
            crate::tree_view::select_item(tree, item).map_err(|error| {
                format!("Element {id} ({name}) was not selected: {error}. {NOT_SENT}")
            })?;
            if poll_until(VERIFY_TIMEOUT, || {
                crate::tree_view::selected_item(tree) == Some(item)
            }) {
                Ok(watch.look().done(ACTION, Some("selected")))
            } else {
                Err(format!(
                    "Element {id} ({name}) is still not selected: the tree did not keep it. {WAS_SENT}"
                ))
            }
        }
        A::Expand | A::Collapse => {
            const ACTION: &str = "expand_collapse";
            let open = action == A::Expand;
            let state = |open| if open { "expanded" } else { "collapsed" };
            if crate::tree_view::is_expanded(tree, item) == Some(open) {
                return Ok(already(ACTION, state(open)));
            }
            crate::tree_view::expand_item(tree, item, open).map_err(|error| {
                format!("Element {id} ({name}) was not changed: {error}. {NOT_SENT}")
            })?;
            match crate::tree_view::is_expanded(tree, item) {
                Some(now) if now == open => Ok(watch.look().done(ACTION, Some(state(now)))),
                _ => Err(format!(
                    "Element {id} ({name}) is still not {}. {WAS_SENT}",
                    state(open)
                )),
            }
        }
        _ => Err(unsupported(identity, action_name(action))),
    }
}

/// [`perform_native`] on a list view row: it is selected the way a click on it
/// selects it.
fn perform_list_row(
    identity: &ElementNode,
    list: windows::Win32::Foundation::HWND,
    row: usize,
    action: ElementAction,
) -> Result<Performed, String> {
    use ElementAction as A;
    const ACTION: &str = "select";
    let id = identity.element_id;
    let name = identity.called();
    if !matches!(action, A::Auto | A::Select | A::AddToSelection) {
        return Err(unsupported(identity, action_name(action)));
    }
    if !window::exists(list.0 as isize) || !identity.owner_is_same() {
        return Err(format!("Element {id} ({name}) is gone. {NOT_SENT}"));
    }
    if crate::list_view::is_row_selected(list, row) == Some(true) {
        return Ok(already(ACTION, "selected"));
    }
    let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
    crate::list_view::select_row(list, row)
        .map_err(|error| format!("Element {id} ({name}) was not selected: {error}. {NOT_SENT}"))?;
    if poll_until(VERIFY_TIMEOUT, || {
        crate::list_view::is_row_selected(list, row) == Some(true)
    }) {
        Ok(watch.look().done(ACTION, Some("selected")))
    } else {
        Err(format!(
            "Element {id} ({name}) is still not selected: the list did not keep it. {WAS_SENT}"
        ))
    }
}

/// [`perform_native`] on an item of a list box or a tab.
fn perform_listed_item(
    identity: &ElementNode,
    control: windows::Win32::Foundation::HWND,
    index: usize,
    action: ElementAction,
) -> Result<Performed, String> {
    use ElementAction as A;
    const ACTION: &str = "select";
    let id = identity.element_id;
    let name = identity.called();
    if !matches!(action, A::Auto | A::Select | A::AddToSelection | A::Invoke) {
        return Err(unsupported(identity, action_name(action)));
    }
    if !window::exists(control.0 as isize) || !identity.owner_is_same() {
        return Err(format!("Element {id} ({name}) is gone. {NOT_SENT}"));
    }
    // An item is known by its place, which another may have taken since.
    if !crate::item_list::text(control, index).is_some_and(|now| now.starts_with(&identity.name)) {
        return Err(format!(
            "Element {id} ({name}): the items changed; call Snapshot again. {NOT_SENT}"
        ));
    }
    if crate::item_list::is_selected(control, index) == Some(true) {
        return Ok(already(ACTION, "selected"));
    }
    let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
    crate::item_list::select(control, index, action == A::AddToSelection)
        .map_err(|error| format!("Element {id} ({name}): {error}. {MAYBE_SENT}"))?;
    if poll_until(VERIFY_TIMEOUT, || {
        crate::item_list::is_selected(control, index) == Some(true)
    }) {
        Ok(watch.look().done(ACTION, Some("selected")))
    } else {
        Err(format!(
            "Element {id} ({name}) is still not selected: the control did not keep it. {WAS_SENT}"
        ))
    }
}

fn perform_native(
    identity: &ElementNode,
    control: Control,
    action: ElementAction,
    watches_on: bool,
) -> Result<Performed, String> {
    use ElementAction as A;
    let id = identity.element_id;
    let name = identity.called();
    let owner = identity.owner_handle;
    match (control.kind, identity.control_type.as_str(), action) {
        (Kind::Button, "button", A::Auto | A::Invoke) => press_button(control, owner, watches_on),
        (Kind::Button, "radiobutton", A::Auto | A::Select | A::Check) => {
            if control.check_state()? == 1 {
                return Ok(already("select", "selected"));
            }
            let sent = click_and_watch(control, owner)?;
            if sent.moved_on() {
                return Ok(sent.done("select", None));
            }
            if poll_until(VERIFY_TIMEOUT, || {
                control.check_state().is_ok_and(|s| s == 1)
            }) {
                Ok(sent.done("select", Some("selected")))
            } else {
                Err(format!(
                    "Element {id} ({name}) is still not selected: the control did not \
                     accept it. {WAS_SENT}"
                ))
            }
        }
        (Kind::Button, "checkbox", A::Auto | A::Toggle | A::Check | A::Uncheck) => {
            let target = match action {
                A::Check => Some(1),
                A::Uncheck => Some(0),
                _ => None,
            };
            let mut state = control.check_state()?;
            if target == Some(state) {
                return Ok(already("toggle", check_name(state)));
            }
            // A box with a third state can need two clicks.
            let steps = if target.is_some() { 2 } else { 1 };
            let mut sent = Sent::default();
            for step in 0..steps {
                sent = click_and_watch(control, owner).map_err(|error| {
                    if step == 0 {
                        error
                    } else {
                        error.replace(NOT_SENT, MAYBE_SENT)
                    }
                })?;
                if sent.moved_on() {
                    return Ok(sent.done("toggle", None));
                }
                let before = state;
                let changed = poll_until(VERIFY_TIMEOUT, || {
                    state = control.check_state().unwrap_or(state);
                    state != before
                });
                if !changed || target.is_none_or(|target| state == target) {
                    break;
                }
            }
            if target.is_some_and(|target| state != target) {
                return Err(format!(
                    "Element {id} ({name}) was clicked but is {}. {WAS_SENT}",
                    check_name(state)
                ));
            }
            Ok(sent.done("toggle", Some(check_name(state))))
        }
        (Kind::ComboBox, _, A::Auto | A::Expand | A::Collapse) => {
            const ACTION: &str = "expand_collapse";
            let state = |open| if open { "expanded" } else { "collapsed" };
            let now = control.is_dropped_down()?;
            let open = match action {
                A::Expand => true,
                A::Collapse => false,
                _ => !now,
            };
            if open == now {
                return Ok(already(ACTION, state(open)));
            }
            control.drop_down(open)?;
            let open = control.is_dropped_down()?;
            let mut performed = Sent::default().done(ACTION, Some(state(open)));
            if open && control.offers_item_text() {
                performed.items = control.item_texts(ITEMS_SHOWN + 1);
            }
            Ok(performed)
        }
        _ => Err(unsupported(identity, action_name(action))),
    }
}

fn action_name(action: ElementAction) -> &'static str {
    match action {
        ElementAction::Auto => "a default action",
        ElementAction::Invoke => "invoke",
        ElementAction::Select | ElementAction::AddToSelection => "select",
        ElementAction::Toggle | ElementAction::Check | ElementAction::Uncheck => "toggle",
        ElementAction::Expand | ElementAction::Collapse => "expand_collapse",
        ElementAction::DoubleClick => "double_click",
        ElementAction::ContextMenu => "context_menu",
    }
}

/// Says that a combo box has no item `text`, and names the items it has: first
/// those that contain the text, as a caller often passes part of an item.
fn no_such_item(combo: Control, id: u64, name: &str, text: &str) -> String {
    const SHOWN: usize = 8;
    let items = combo.item_texts(500);
    let wanted = text.to_lowercase();
    let (mut shown, rest): (Vec<&String>, Vec<&String>) = items
        .iter()
        .partition(|item| item.to_lowercase().contains(&wanted));
    let matching = !shown.is_empty();
    let total = if matching { shown.len() } else { rest.len() };
    if !matching {
        shown = rest;
    }
    shown.truncate(SHOWN);
    let mut message = format!("Combo box {id} ({name}) has no item {text:?}.");
    if !shown.is_empty() {
        let listed: Vec<String> = shown.iter().map(|item| format!("{item:?}")).collect();
        message += &format!(
            " {} {}{}. Pass one of them whole.",
            if matching {
                "Items with that text:"
            } else {
                "Its items include"
            },
            listed.join(", "),
            if total > shown.len() { ", ..." } else { "" }
        );
    }
    format!("{message} {NOT_SENT}")
}

/// Refuses a field that is known to take no text, or not `text`, without
/// changing anything: for a batch, which would otherwise find out only after
/// it wrote the fields before. One that is disabled now is let through, since
/// writing the others can enable it.
pub(crate) fn refuse_unwritable(identity: &ElementNode, text: &str) -> Result<(), String> {
    let refuse = |reason: &str| {
        Err(format!(
            "Element {} ({}) {reason}. {NOT_SENT}",
            identity.element_id,
            identity.called()
        ))
    };
    if identity.ia2_target.is_some() {
        let (_, state) = ready_ia2_element(identity)?;
        return if identity.control_type != "edit" || state & STATE_SYSTEM_READONLY != 0 {
            refuse("is not an editable text field")
        } else {
            Ok(())
        };
    }
    let no_item = |combo: Control| match combo.has_item(text) {
        Ok(false) => Err(no_such_item(
            combo,
            identity.element_id,
            &identity.called(),
            text,
        )),
        _ => Ok(()),
    };
    if let Some(window) = identity.native_window {
        let Some(control) = Control::from_window(window).filter(|_| identity.owner_is_same())
        else {
            return refuse("is gone");
        };
        return match control.kind {
            _ if !control.is_usable() => Ok(()),
            Kind::Edit if control.is_read_only() => refuse("is read-only"),
            Kind::ComboBox if control.is_fixed_list() && control.offers_item_text() => {
                no_item(control)
            }
            Kind::Edit | Kind::ComboBox => Ok(()),
            _ => refuse("holds no text to set"),
        };
    }
    let element = uia::find_matching_element(&client()?, identity)
        .map_err(|error| format!("{}. {NOT_SENT}", error.trim_end_matches('.')))?;
    if !unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| enabled.as_bool()) {
        return Ok(());
    }
    if let Some(combo) = Control::of(&element).filter(|control| control.offers_item_text())
        && combo.is_fixed_list()
    {
        return no_item(combo);
    }
    if identity.control_type == "combobox" {
        return Ok(());
    }
    let value = pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId);
    if let Some(range) =
        pattern::<IUIAutomationRangeValuePattern>(&element, UIA_RangeValuePatternId)
        && (identity.control_type == "slider" || value.is_none())
    {
        return range_target(&range, identity, text).map(|_| ());
    }
    if let Some(field) = field_of_spinner(identity, &element) {
        return if field.is_read_only() {
            refuse("is read-only")
        } else {
            Ok(())
        };
    }
    match value {
        None => refuse("has no ValuePattern, so its text cannot be set without keyboard input"),
        Some(value) if unsafe { value.CurrentIsReadOnly() }.map_or(true, |only| only.as_bool()) => {
            refuse("is read-only")
        }
        Some(_) => Ok(()),
    }
}

/// The middle of the element where it is now, whatever covers it.
pub(crate) fn live_center(identity: &ElementNode) -> Option<(i32, i32)> {
    let rect = if let Some(window) = identity.native_window {
        crate::win32_tree::rect_of(windows::Win32::Foundation::HWND(window as *mut _))
    } else if identity.ia2_target.is_some() {
        return None;
    } else {
        let element = uia::find_matching_element(&client().ok()?, identity).ok()?;
        unsafe { element.CurrentBoundingRectangle() }.ok()?
    };
    (rect.right > rect.left && rect.bottom > rect.top)
        .then(|| ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
}

/// [`set_value`] on a control read through window messages.
fn set_value_native(
    identity: &ElementNode,
    control: Control,
    text: &str,
    edit: ValueEdit,
) -> Result<WrittenValue, String> {
    let id = identity.element_id;
    let name = identity.called();
    if control.kind == Kind::ComboBox
        && control.offers_item_text()
        && (edit == ValueEdit::Replace || control.is_fixed_list())
    {
        if control.select_combo_item(text)?.is_some() {
            return Ok(WrittenValue::Confirmed(text.to_string()));
        }
        if control.is_fixed_list() {
            return Err(no_such_item(control, id, &name, text));
        }
    }
    let field = match control.kind {
        Kind::Edit => control,
        Kind::ComboBox => control.combo_field().ok_or_else(|| {
            format!("Combo box {id} ({name}) has no text field to write into. {NOT_SENT}")
        })?,
        _ => {
            return Err(format!(
                "Element {id} ({name}) holds no text to set. {NOT_SENT}"
            ));
        }
    };
    if field.is_read_only() {
        return Err(format!(
            "Element {id} ({name}) is read-only: it shows text but takes none. {NOT_SENT}"
        ));
    }
    if field.is_password() {
        if edit != ValueEdit::Replace {
            return Err(format!(
                "A password field can only be replaced; pass clear=true. {NOT_SENT}"
            ));
        }
        field.edit_text(text, edit)?;
        return Ok(WrittenValue::Hidden);
    }
    let _hint = field.withdraw_hint();
    let before = field.full_text().unwrap_or_default();
    let wanted = match edit {
        ValueEdit::Replace => text.to_string(),
        ValueEdit::Append => format!("{before}{text}"),
        ValueEdit::Prepend => format!("{text}{before}"),
    };
    field.edit_text(text, edit)?;
    let mut now = String::new();
    let confirmed = poll_until(VERIFY_TIMEOUT, || {
        now = field.full_text().unwrap_or_default();
        same_text(&now, &wanted)
    });
    Ok(if confirmed {
        WrittenValue::Confirmed(now)
    } else {
        WrittenValue::Different(now)
    })
}

/// The text field of a number field with up and down buttons that tells UI
/// Automation no value of its own.
fn field_of_spinner(identity: &ElementNode, element: &IUIAutomationElement) -> Option<Control> {
    if identity.control_type != "spinner"
        || pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId).is_some()
    {
        return None;
    }
    let rect = unsafe { element.CurrentBoundingRectangle() }.ok()?;
    let owner = windows::Win32::Foundation::HWND(identity.owner_handle as *mut _);
    let field = crate::win32_tree::number_field(owner, rect)?;
    Control::from_window(field.0 as isize)
}

/// How [`set_value`] combines new text with what a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueEdit {
    Replace,
    Append,
    Prepend,
}

/// What a field holds after [`set_value`].
#[derive(Debug, PartialEq, Eq)]
pub enum WrittenValue {
    /// The text that was asked for.
    Confirmed(String),
    /// Something else: the field rejected or reformatted the text.
    Different(String),
    /// A password field, whose value is never read.
    Hidden,
}

/// Writes text into a Snapshot element without focusing it or sending keys, and
/// reads the result back.
///
/// Appending and prepending to anything but a native edit control read the
/// current value and write the whole result, so they replace the field's
/// content in one step (and its undo history).
pub fn set_value(
    identity: &ElementNode,
    text: &str,
    edit: ValueEdit,
) -> Result<WrittenValue, String> {
    begin(identity);
    if identity.ia2_target.is_some() {
        return set_ia2_value(identity, text, edit);
    }
    if let Some(window) = identity.native_window {
        return set_value_native(identity, native_control(identity, window)?, text, edit);
    }
    let automation = client()?;
    let element = ready_element(&automation, identity)?;
    let native = Control::of(&element);
    if let Some(combo) = native.filter(|control| control.offers_item_text())
        && (edit == ValueEdit::Replace || combo.is_fixed_list())
    {
        if combo.select_combo_item(text)?.is_some() {
            return Ok(WrittenValue::Confirmed(text.to_string()));
        }
        if combo.is_fixed_list() {
            return Err(no_such_item(
                combo,
                identity.element_id,
                &identity.called(),
                text,
            ));
        }
    }
    let is_combo_box = identity.control_type == "combobox" && edit == ValueEdit::Replace;
    if is_combo_box
        && let Some(picked) = pick_from_combo_box(&automation, &element, identity, text, false)?
    {
        return Ok(picked);
    }
    if let Some(range) =
        pattern::<IUIAutomationRangeValuePattern>(&element, UIA_RangeValuePatternId)
        && (identity.control_type == "slider"
            || pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId).is_none())
    {
        return set_range_value(&range, identity, text);
    }
    if let Some(field) = field_of_spinner(identity, &element) {
        return set_value_native(identity, field, text, edit);
    }
    let value =
        pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId).ok_or_else(|| {
            format!(
                "Element {} ({}) has no ValuePattern, so its text cannot be set without \
                 keyboard input. {NOT_SENT}",
                identity.element_id,
                identity.called()
            )
        })?;
    if unsafe { value.CurrentIsReadOnly() }.map_or(true, |read_only| read_only.as_bool()) {
        return Err(format!(
            "Element {} ({}) is read-only. {NOT_SENT}",
            identity.element_id,
            identity.called()
        ));
    }
    // An unreadable flag counts as a password: that costs one confirmation,
    // where the opposite prints a secret.
    let secret = unsafe { element.CurrentIsPassword() }.map_or(true, |secret| secret.as_bool());
    let read = || unsafe { value.CurrentValue() }.map(|value| value.to_string());
    let native = native.and_then(|control| match control.kind {
        Kind::Edit => Some(control),
        Kind::ComboBox => control.combo_field(),
        _ => None,
    });
    let _hint = native
        .filter(|_| !secret)
        .and_then(|field| field.withdraw_hint());
    let wanted = if edit == ValueEdit::Replace {
        Some(text.to_string())
    } else if secret {
        None
    } else {
        let before = read().map_err(|error| {
            format!("The field's current text could not be read: {error}. {NOT_SENT}")
        })?;
        Some(if edit == ValueEdit::Append {
            format!("{before}{text}")
        } else {
            format!("{text}{before}")
        })
    };
    match (native, &wanted) {
        (Some(field), _) => field.edit_text(text, edit)?,
        (None, Some(wanted)) => {
            if let Err(error) = unsafe { value.SetValue(&BSTR::from(wanted.as_str())) } {
                // A XAML combo box with a text field refuses a value: the
                // field is for typing, and its items are what it takes.
                if is_combo_box
                    && let Some(picked) =
                        pick_from_combo_box(&automation, &element, identity, text, true)?
                {
                    return Ok(picked);
                }
                return Err(format!(
                    "SetValue failed: {}. {MAYBE_SENT}",
                    error_text(&error)
                ));
            }
        }
        (None, None) => {
            return Err(format!(
                "A password field can only be replaced; pass clear=true. {NOT_SENT}"
            ));
        }
    }
    let Some(wanted) = wanted.filter(|_| !secret) else {
        return Ok(WrittenValue::Hidden);
    };
    let mut now = String::new();
    let confirmed = poll_until(VERIFY_TIMEOUT, || {
        read().is_ok_and(|read| {
            now = read;
            same_text(&now, &wanted)
        })
    });
    Ok(if confirmed {
        WrittenValue::Confirmed(now)
    } else {
        WrittenValue::Different(now)
    })
}

fn set_ia2_value(
    identity: &ElementNode,
    text: &str,
    edit: ValueEdit,
) -> Result<WrittenValue, String> {
    let (accessible, state) = ready_ia2_element(identity)?;
    if identity.control_type != "edit" || state & STATE_SYSTEM_READONLY != 0 {
        return Err(format!(
            "Element {} is not an editable text field. {NOT_SENT}",
            identity.element_id
        ));
    }
    let secret = state & STATE_SYSTEM_PROTECTED != 0;
    let wanted = match edit {
        ValueEdit::Replace => text.to_owned(),
        _ if secret => {
            return Err(format!(
                "Writing to a protected field requires clear=true. {NOT_SENT}"
            ));
        }
        ValueEdit::Append | ValueEdit::Prepend => {
            let before = ia2::read_value(&accessible)
                .map_err(|_| format!("The field's current text could not be read. {NOT_SENT}"))?;
            if edit == ValueEdit::Append {
                format!("{before}{text}")
            } else {
                format!("{text}{before}")
            }
        }
    };
    let value = BSTR::from(wanted.as_str());
    let writer = accessible.clone();
    send(identity.owner_handle, move || {
        ia2::write_value(&writer, &value)
    })?;
    if secret {
        return Ok(WrittenValue::Hidden);
    }
    let mut after = String::new();
    if poll_until(VERIFY_TIMEOUT, || {
        ia2::read_value(&accessible).is_ok_and(|actual| {
            after = actual;
            after == wanted
        })
    }) {
        Ok(WrittenValue::Confirmed(wanted))
    } else {
        Ok(WrittenValue::Different(after))
    }
}

/// The number `text` gives for a slider, when the slider takes it, with the
/// ends of its range.
fn range_target(
    range: &IUIAutomationRangeValuePattern,
    identity: &ElementNode,
    text: &str,
) -> Result<(f64, Option<f64>, Option<f64>), String> {
    let label = || format!("Element {} ({})", identity.element_id, identity.called());
    let wanted: f64 = text
        .trim()
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
        .ok_or_else(|| format!("{} takes a number, not {text:?}. {NOT_SENT}", label()))?;
    if unsafe { range.CurrentIsReadOnly() }.map_or(true, |read_only| read_only.as_bool()) {
        return Err(format!("{} is read-only. {NOT_SENT}", label()));
    }
    let minimum = unsafe { range.CurrentMinimum() }.ok();
    let maximum = unsafe { range.CurrentMaximum() }.ok();
    if let (Some(minimum), Some(maximum)) = (minimum, maximum)
        && !(minimum..=maximum).contains(&wanted)
    {
        return Err(format!(
            "{} takes a value from {minimum} to {maximum}. {NOT_SENT}",
            label()
        ));
    }
    Ok((wanted, minimum, maximum))
}

/// Sets a slider's position through `RangeValuePattern`. A position is not
/// text, so there is nothing to append to: the number always replaces it.
fn set_range_value(
    range: &IUIAutomationRangeValuePattern,
    identity: &ElementNode,
    text: &str,
) -> Result<WrittenValue, String> {
    let (wanted, minimum, maximum) = range_target(range, identity, text)?;
    unsafe { range.SetValue(wanted) }
        .map_err(|error| format!("SetValue failed: {}. {MAYBE_SENT}", error_text(&error)))?;
    let mut now = None;
    let confirmed = poll_until(VERIFY_TIMEOUT, || {
        now = unsafe { range.CurrentValue() }.ok();
        now.is_some_and(|now| (now - wanted).abs() < 1e-9)
    });
    let shown = now.map_or_else(String::new, |now| uia::format_range(now, minimum, maximum));
    Ok(if confirmed {
        WrittenValue::Confirmed(shown)
    } else {
        WrittenValue::Different(shown)
    })
}

/// A COM error's message, or its code when it came without one.
fn error_text(error: &windows::core::Error) -> String {
    let message = error.message();
    let message = message.trim();
    if message.is_empty() {
        format!("HRESULT {:#010X}", error.code().0)
    } else {
        message.to_string()
    }
}

/// Picks the item named `text` from a combo box without a text field of its
/// own: a web page's `select` takes a value and ignores it. `None` when the
/// combo box is to be written into instead. With `with_field`, one with a text
/// field is picked from too, for when writing into it was refused.
fn pick_from_combo_box(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    identity: &ElementNode,
    text: &str,
    with_field: bool,
) -> Result<Option<WrittenValue>, String> {
    let Some(list) =
        pattern::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId)
    else {
        return Ok(None);
    };
    if !with_field && !uia::find_by_type(automation, element, UIA_EditControlTypeId).is_empty() {
        return Ok(None);
    }
    let value = || {
        pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId)
            .and_then(|value| unsafe { value.CurrentValue() }.ok())
            .map(|value| value.to_string().trim().to_string())
    };
    let wanted = text.trim().to_lowercase();
    if let Some(now) = value().filter(|now| !now.is_empty() && now.to_lowercase() == wanted) {
        return Ok(Some(WrittenValue::Confirmed(now)));
    }
    let is_open =
        || unsafe { list.CurrentExpandCollapseState() } == Ok(ExpandCollapseState_Expanded);
    let close = || {
        if is_open() {
            let call = list.clone();
            let _ = send(identity.owner_handle, move || unsafe { call.Collapse() });
            // An action that comes while it is closing is lost.
            poll_until(VERIFY_TIMEOUT, || !is_open());
        }
    };
    let items = ListItems::of(automation, element)
        .map_err(|error| format!("The list could not be read: {error}. {NOT_SENT}"))?;
    let mut unchanged = None;
    for _ in 0..PICK_TRIES {
        // Made ready before the list opens, so that nothing is left to do
        // between seeing the item and selecting it.
        let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
        if !is_open() {
            let call = list.clone();
            send(identity.owner_handle, move || unsafe { call.Expand() })?;
        }
        let deadline = Instant::now() + LIST_PATIENCE;
        let offered = loop {
            let offered = items.read();
            if !offered.is_empty() || Instant::now() >= deadline {
                break offered;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if offered.is_empty() {
            if is_open() {
                // Opened without items, it may still take a value.
                close();
                return Ok(None);
            }
            continue;
        }
        let matches: Vec<_> = offered
            .iter()
            .filter(|(name, _)| name.to_lowercase() == wanted)
            .collect();
        let [(chosen, choice)] = matches.as_slice() else {
            let found = if matches.is_empty() {
                "no"
            } else {
                "more than one"
            };
            close();
            let names: Vec<String> = offered
                .iter()
                .take(20)
                .map(|(name, _)| name.to_string())
                .collect();
            return Err(format!(
                "Combo box {} ({}) has {found} item {text:?}. It offers {}. The choice was \
                 not changed.",
                identity.element_id,
                identity.called(),
                names.join(", ")
            ));
        };
        let Some(call) = choice.clone() else {
            close();
            return Ok(None);
        };
        let sent = send_watched(&watch, move || unsafe { call.Select() });
        let mut now = None;
        let confirmed = poll_until(PICK_PATIENCE, || {
            now = value();
            now.as_ref().is_none_or(|now| now == chosen)
        });
        close();
        if confirmed {
            // Without a value to read, the call's own answer has to do.
            if now.is_none() {
                sent?;
            }
            return Ok(Some(WrittenValue::Confirmed(chosen.clone())));
        }
        unchanged = now;
    }
    if let Some(now) = unchanged {
        return Ok(Some(WrittenValue::Different(now)));
    }
    // One that can open and did not is a web page's `select`, which ignores
    // values.
    if unsafe { list.CurrentExpandCollapseState() } != Ok(ExpandCollapseState_Collapsed) {
        return Ok(None);
    }
    Err(format!(
        "Combo box {} ({}) did not open its list. The choice was not changed; try again.",
        identity.element_id,
        identity.called()
    ))
}

/// Reads a combo box's items in one call.
///
/// A browser in the background closes the list of a web page's `select` some
/// ten milliseconds after opening it, so the item has to be found and selected
/// within that time.
struct ListItems<'a> {
    element: &'a IUIAutomationElement,
    condition: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
}

impl<'a> ListItems<'a> {
    fn of(automation: &IUIAutomation, element: &'a IUIAutomationElement) -> WinResult<Self> {
        unsafe {
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_NamePropertyId)?;
            cache.AddPattern(UIA_SelectionItemPatternId)?;
            Ok(Self {
                element,
                condition: uia::control_type_condition(automation, UIA_ListItemControlTypeId)?,
                cache,
            })
        }
    }

    /// The items' names and how to select them; empty while the list is closed.
    fn read(&self) -> Vec<(String, Option<IUIAutomationSelectionItemPattern>)> {
        let read = || -> WinResult<Vec<_>> {
            unsafe {
                let found = self.element.FindAllBuildCache(
                    TreeScope_Descendants,
                    &self.condition,
                    &self.cache,
                )?;
                (0..found.Length()?)
                    .map(|index| {
                        let item = found.GetElement(index)?;
                        let name = item.CachedName()?.to_string().trim().to_string();
                        let choice = item.GetCachedPatternAs(UIA_SelectionItemPatternId).ok();
                        Ok((name, choice))
                    })
                    .collect()
            }
        };
        read().unwrap_or_default()
    }
}

/// Whether two texts differ at most in how they write line ends. Edit controls
/// store `\r\n`, RichEdit `\r`, and RichEdit adds one at the very end.
fn same_text(now: &str, wanted: &str) -> bool {
    let normal = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
    let (now, wanted) = (normal(now), normal(wanted));
    now == wanted || now.strip_suffix('\n') == Some(wanted.as_str())
}

/// What [`scroll`] did.
#[derive(Debug)]
pub struct Scrolled {
    /// Position afterwards, 0 to 100, when the container reports one.
    pub percent: Option<f64>,
    pub moved: bool,
}

/// Scrolls the nearest scrollable element at or above a Snapshot element
/// through `ScrollPattern`, without moving the cursor or sending wheel input.
/// Each step is one `SmallIncrement`/`SmallDecrement`; scrolling stops at the
/// end of the range.
pub fn scroll(
    identity: &ElementNode,
    horizontal: bool,
    forward: bool,
    steps: u32,
) -> Result<Scrolled, String> {
    begin(identity);
    let automation = client()?;
    let mut element = uia::find_matching_element(&automation, identity)
        .map_err(|error| format!("{error}. {NOT_SENT}"))?;
    let scroller = unsafe {
        let walker = automation
            .ControlViewWalker()
            .map_err(|error| format!("{error}. {NOT_SENT}"))?;
        loop {
            if let Some(scroller) =
                pattern::<IUIAutomationScrollPattern>(&element, UIA_ScrollPatternId)
            {
                let scrollable = if horizontal {
                    scroller.CurrentHorizontallyScrollable()
                } else {
                    scroller.CurrentVerticallyScrollable()
                };
                if scrollable.is_ok_and(|value| value.as_bool()) {
                    break scroller;
                }
            }
            element = walker.GetParentElement(&element).map_err(|_| {
                format!(
                    "Neither element {} ({}) nor any container around it can scroll {}. {NO_UIA_ROUTE} {NOT_SENT}",
                    identity.element_id,
                    identity.called(),
                    if horizontal {
                        "horizontally"
                    } else {
                        "vertically"
                    }
                )
            })?;
        }
    };
    let position = || {
        unsafe {
            if horizontal {
                scroller.CurrentHorizontalScrollPercent()
            } else {
                scroller.CurrentVerticalScrollPercent()
            }
        }
        .ok()
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
    };
    let amount = if forward {
        ScrollAmount_SmallIncrement
    } else {
        ScrollAmount_SmallDecrement
    };
    let (horizontal_amount, vertical_amount) = if horizontal {
        (amount, ScrollAmount_NoAmount)
    } else {
        (ScrollAmount_NoAmount, amount)
    };
    let end = Some(if forward { 100.0 } else { 0.0 });
    let start = position();
    for step in 0..steps {
        if position() == end {
            break;
        }
        match unsafe { scroller.Scroll(horizontal_amount, vertical_amount) } {
            Ok(()) => {}
            Err(error) if step == 0 => return Err(format!("Scroll failed: {error}")),
            // Providers refuse a step past the end.
            Err(_) => break,
        }
    }
    // Smooth scrolling still reports the old position at first.
    let moved = steps > 0 && start != end && poll_until(VERIFY_TIMEOUT, || position() != start);
    Ok(Scrolled {
        percent: position(),
        moved,
    })
}

/// What [`node_at_point`] looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointTarget {
    /// Something to press, select, toggle or expand.
    Action,
    /// A field to write into.
    Text,
    /// Whatever is there.
    Any,
}

/// How many ancestors of the element at a point are considered: enough for the
/// text and icons inside a button or a list row.
const POINT_ANCESTORS: usize = 6;

/// The element meant by screen point `(x, y)`, so coordinates read off a
/// Snapshot work without the mouse.
///
/// A background window is captured while others cover it, so what is on screen
/// at the point need not be what the caller saw there — it can be the user's
/// own window. Only a window the last Snapshot captured is acted on: directly
/// when it is the one at the point, otherwise through the element recorded
/// there.
pub fn node_at_point(x: i32, y: i32, target: PointTarget) -> Result<ElementNode, String> {
    let captured = state::current_state()
        .ok_or_else(|| format!("Coordinates need a Snapshot to refer to. {NOT_SENT}"))?;
    let root = window::root_window_at(x, y);
    let visible = root.filter(|root| {
        captured
            .nodes()
            .any(|node| window::root_window(node.owner_handle) == *root)
    });
    let Some(root) = visible else {
        return recorded_node_at(&captured, None, (x, y), target);
    };
    // Some providers answer a point with the container around the control. The
    // Snapshot's element there is as good, if it has not moved.
    live_node_at(x, y, root, target).or_else(|error| {
        recorded_node_at(&captured, None, (x, y), target)
            .ok()
            .filter(|node| window::root_window(node.owner_handle) == root && is_at(node, x, y))
            .ok_or(error)
    })
}

/// The element meant by the screen point `(x, y)` of the window `root`, also
/// where another window covers it: then it is the one the kept Snapshot of
/// `root` recorded there. An error that names no element there says that UI
/// Automation has no way, so that the caller can post to the window instead.
pub(crate) fn node_in_window_at(
    x: i32,
    y: i32,
    root: isize,
    target: PointTarget,
) -> Result<ElementNode, String> {
    let visible = window::root_window_at(x, y) == Some(root);
    let live = visible.then(|| live_node_at(x, y, root, target));
    if let Some(Ok(node)) = live {
        return Ok(node);
    }
    let recorded = state::kept_state_of(root)
        .map(|kept| recorded_node_at(&kept, Some(root), (x, y), target))
        .map(|found| {
            found.and_then(|node| {
                if is_at(&node, x, y) {
                    Ok(node)
                } else {
                    Err(nothing_at(x, y, target))
                }
            })
        });
    match (recorded, live) {
        (Some(Ok(node)), _) => Ok(node),
        (_, Some(Err(error))) => Err(error),
        // Its refusals (a text field) stand; nothing recorded is no answer.
        (Some(Err(error)), _) if !error.starts_with(NOTHING_RECORDED) => Err(error),
        _ => Err(nothing_at(x, y, target)),
    }
}

/// Begins the error for a point where a Snapshot has no control.
const NOTHING_RECORDED: &str = "The last Snapshot recorded no control";

pub(crate) fn is_nothing_recorded(error: &str) -> bool {
    error.starts_with(NOTHING_RECORDED)
}

/// Whether a recorded element still covers the point.
fn is_at(node: &ElementNode, x: i32, y: i32) -> bool {
    client()
        .and_then(|automation| uia::find_matching_element(&automation, node))
        .and_then(|element| {
            unsafe { element.CurrentBoundingRectangle() }.map_err(|error| error.to_string())
        })
        .is_ok_and(|rect| {
            (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
        })
}

/// A document is one too, but in a browser it is also around everything else.
fn is_field(node: &ElementNode) -> bool {
    node.control_type == "edit"
}

fn field_not_pressable(node: &ElementNode, x: i32, y: i32) -> String {
    format!(
        "({x},{y}) is the text field {:?}; write into it with Type. {NOT_SENT}",
        node.name
    )
}

/// The smallest element the Snapshot recorded at the point, when only one
/// window has any there. With `within`, only that window's count.
fn recorded_node_at(
    captured: &state::DesktopState,
    within: Option<isize>,
    (x, y): (i32, i32),
    target: PointTarget,
) -> Result<ElementNode, String> {
    let area = |node: &ElementNode| {
        let (left, top, right, bottom) = node.bounding_box;
        (right - left) as i64 * (bottom - top) as i64
    };
    let mut hits: Vec<&ElementNode> = captured
        .nodes()
        .filter(|node| within.is_none_or(|root| window::root_window(node.owner_handle) == root))
        .filter(|node| {
            let (left, top, right, bottom) = node.bounding_box;
            (left..right).contains(&x) && (top..bottom).contains(&y)
        })
        .collect();
    hits.sort_by_key(|node| area(node));
    let Some(first) = hits.first() else {
        return Err(format!(
            "{NOTHING_RECORDED} at ({x},{y}). Use a label from it, or pass window with the title \
             of the window the point is in. {NOT_SENT}"
        ));
    };
    if hits
        .iter()
        .any(|node| node.owner_handle != first.owner_handle)
    {
        return Err(format!(
            "Several captured windows have a control at ({x},{y}) and neither is in front. Use \
             a label. {NOT_SENT}"
        ));
    }
    let found = match target {
        PointTarget::Any => Some(first),
        PointTarget::Text => hits
            .iter()
            .find(|node| is_field(node) || node.control_type == "document"),
        PointTarget::Action if is_field(first) => return Err(field_not_pressable(first, x, y)),
        PointTarget::Action => hits.iter().find(|node| !node.supported_actions.is_empty()),
    };
    found
        .map(|node| (*node).clone())
        .ok_or_else(|| nothing_at(x, y, target))
}

fn nothing_at(x: i32, y: i32, target: PointTarget) -> String {
    format!(
        "The control at ({x},{y}) offers no {} through UI Automation. {NO_UIA_ROUTE} {NOT_SENT}",
        if target == PointTarget::Text {
            "writable text"
        } else {
            "action"
        }
    )
}

fn live_node_at(x: i32, y: i32, root: isize, target: PointTarget) -> Result<ElementNode, String> {
    if !window::is_responding(root, Duration::from_secs(2)) {
        return Err(format!(
            "The window at ({x},{y}) is not responding. {NOT_SENT}"
        ));
    }
    let automation = client()?;
    unsafe {
        let mut element = automation
            .ElementFromPoint(POINT { x, y })
            .map_err(|error| {
                if error.code().0 as u32 == UIA_E_TIMEOUT {
                    format!(
                        "The application at ({x},{y}) did not answer UI Automation in time, as \
                         one does while a dialog it shows waits. {NO_UIA_ROUTE} {NOT_SENT}"
                    )
                } else {
                    format!("Nothing could be read at ({x},{y}): {error}. {NOT_SENT}")
                }
            })?;
        let walker = automation
            .ControlViewWalker()
            .map_err(|error| error.to_string())?;
        for _ in 0..POINT_ANCESTORS {
            let node = describe(&element, root, (x, y));
            if node.control_type == "window" && target != PointTarget::Any {
                break;
            }
            let found = match target {
                PointTarget::Any => true,
                PointTarget::Action if is_field(&node) => {
                    return Err(field_not_pressable(&node, x, y));
                }
                PointTarget::Action => !node.supported_actions.is_empty(),
                PointTarget::Text => {
                    node.control_type == "slider"
                        || pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId)
                            .is_some_and(|value| {
                                value
                                    .CurrentIsReadOnly()
                                    .is_ok_and(|read_only| !read_only.as_bool())
                            })
                }
            };
            if found && !node.runtime_id.is_empty() {
                return Ok(node);
            }
            let Ok(parent) = walker.GetParentElement(&element) else {
                break;
            };
            element = parent;
        }
    }
    Err(nothing_at(x, y, target))
}

/// Reads a live element into the form Snapshot records. It is not marked
/// unique: it is acted on right away, through its runtime id.
unsafe fn describe(
    element: &IUIAutomationElement,
    owner: isize,
    center: (i32, i32),
) -> ElementNode {
    unsafe {
        let supported_actions = [
            (UIA_InvokePatternId, SupportedAction::Invoke),
            (UIA_SelectionItemPatternId, SupportedAction::SelectionItem),
            (UIA_TogglePatternId, SupportedAction::Toggle),
            (UIA_ExpandCollapsePatternId, SupportedAction::ExpandCollapse),
        ]
        .into_iter()
        .filter(|(id, _)| element.GetCurrentPattern(*id).is_ok())
        .map(|(_, action)| action)
        .collect();
        ElementNode {
            owner_handle: owner,
            runtime_id: element
                .GetRuntimeId()
                .and_then(|array| uia::runtime_id_from_safe_array(array))
                .unwrap_or_default(),
            automation_id: element
                .CurrentAutomationId()
                .unwrap_or_default()
                .to_string(),
            supported_actions,
            name: element.CurrentName().unwrap_or_default().to_string(),
            control_type: uia::control_type_name(
                element.CurrentControlType().unwrap_or_default().0,
            ),
            center,
            owner_process: Some(ProcessIdentity::of_window(owner)),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_opened_combo_box_list_names_its_items() {
        let performed = Performed {
            action: "expand_collapse",
            state: Some("expanded"),
            items: vec!["One".into(), "Two".into()],
            ..Default::default()
        };
        assert!(
            performed
                .describe_unhinted()
                .contains(r#"Its items: "One", "Two"."#)
        );
        let many: Vec<String> = (0..=ITEMS_SHOWN).map(|n| n.to_string()).collect();
        let text = describe_items(&many);
        assert!(text.contains(r#""19", ..."#));
        assert!(!text.contains(r#""20""#));
    }

    use super::*;

    /// Only errors saying UI Automation could not act let input be posted
    /// instead; refusals and errors that may have reached the application
    /// do not.
    #[test]
    fn only_a_missing_uia_route_lets_input_be_posted() {
        assert!(has_no_uia_route(&nothing_at(1, 2, PointTarget::Action)));
        assert!(has_no_uia_route(&nothing_at(1, 2, PointTarget::Text)));
        let field = ElementNode {
            name: "Name".to_string(),
            ..Default::default()
        };
        assert!(!has_no_uia_route(&field_not_pressable(&field, 1, 2)));
        assert!(!has_no_uia_route(&format!(
            "The application reported: x. {MAYBE_SENT}"
        )));
        assert!(!has_no_uia_route(&format!(
            "The window at (1,2) is not responding. {NOT_SENT}"
        )));
    }

    #[test]
    fn refused_tabs_match_only_the_same_live_control() {
        let key = |owner, pid, class: &str, id: &str, runtime_id: Vec<i32>| TabControlKey {
            owner,
            pid,
            control_class: class.to_string(),
            automation_id: id.to_string(),
            parent_runtime_id: runtime_id,
        };
        let mut cache = RefusedTabs::default();
        let tab = key(10, 100, "SysTabControl32", "tabs", vec![42, 10]);
        cache.insert(tab.clone(), |_| true);
        assert!(cache.contains(&tab, |_| true));
        assert!(!cache.contains(
            &key(10, 200, "SysTabControl32", "tabs", vec![42, 10]),
            |_| true
        ));
        assert!(!cache.contains(&key(10, 100, "OtherTab", "tabs", vec![42, 10]), |_| true));
        assert!(!cache.contains(
            &key(10, 100, "SysTabControl32", "tabs", vec![42, 11]),
            |_| true
        ));
        assert!(!cache.contains(&tab, |_| false));
        cache.insert(tab.clone(), |_| true);
        cache.remove(&tab);
        assert!(!cache.contains(&tab, |_| true));
        for index in 0..MAX_REFUSED_TABS + 2 {
            cache.insert(
                key(index as isize, 100, "Tab", "", vec![42, index as i32]),
                |_| true,
            );
        }
        assert!(!cache.contains(&key(0, 100, "Tab", "", vec![42, 0]), |_| true));
        assert!(cache.contains(
            &key(
                (MAX_REFUSED_TABS + 1) as isize,
                100,
                "Tab",
                "",
                vec![42, (MAX_REFUSED_TABS + 1) as i32],
            ),
            |_| true,
        ));
    }

    #[test]
    fn a_selection_that_timed_out_stays_maybe_sent() {
        let identity = ElementNode::default();
        let unselected = || Ok(false);
        let timed_out =
            format!("The application has not finished the action after 10s. {MAYBE_SENT}");
        assert_eq!(
            refused_if_unselected(timed_out.clone(), &unselected, &identity, VERIFY_TIMEOUT),
            timed_out
        );
        let refused = refused_if_unselected(
            format!("The application reported: bad parameter. {MAYBE_SENT}"),
            &unselected,
            &identity,
            VERIFY_TIMEOUT,
        );
        assert!(has_no_uia_route(&refused), "{refused}");
        let selected = || Ok(true);
        let error = format!("The application reported: bad parameter. {MAYBE_SENT}");
        assert_eq!(
            refused_if_unselected(error.clone(), &selected, &identity, VERIFY_TIMEOUT),
            error
        );
    }

    #[test]
    fn line_ends_do_not_make_a_written_value_different() {
        assert!(same_text("a\r\nb", "a\nb"));
        assert!(same_text("abc\r", "abc"));
        assert!(!same_text("abc", "abcd"));
        assert!(!same_text("", "a"));
    }

    #[test]
    fn an_outcome_names_the_state_and_the_window_that_opened() {
        let opened = Sent {
            opened: vec!["Save As".to_string()],
            blocked: true,
            ..Default::default()
        };
        assert!(
            opened
                .done("invoke", None)
                .describe()
                .contains("Opened window \"Save As\"")
        );
        assert_eq!(
            already("toggle", "checked").describe(),
            " It was already checked; nothing was sent."
        );
    }

    #[test]
    fn a_blocked_window_names_its_dialog_or_says_none_was_found() {
        let waiting = Sent {
            blocked: true,
            dialog: Some("Confirm".to_string()),
            ..Default::default()
        };
        assert!(
            waiting
                .done("invoke", None)
                .describe()
                .contains("waiting for an answer: \"Confirm\"")
        );
        let busy = Sent {
            blocked: true,
            ..Default::default()
        };
        let text = busy.done("invoke", None).describe();
        assert!(text.contains("no dialog of it was found"), "{text}");
        assert!(!text.contains("waiting for an answer"), "{text}");
    }

    fn recorded(owner: isize, kind: &str, bounds: (i32, i32, i32, i32)) -> ElementNode {
        ElementNode {
            owner_handle: owner,
            control_type: kind.to_string(),
            bounding_box: bounds,
            supported_actions: vec![SupportedAction::Invoke],
            ..Default::default()
        }
    }

    #[test]
    fn a_covered_point_means_the_smallest_recorded_control_there() {
        let mut captured = state::DesktopState {
            interactive_nodes: vec![
                recorded(1, "listitem", (0, 0, 200, 50)),
                recorded(1, "button", (150, 10, 180, 40)),
                recorded(1, "edit", (0, 60, 200, 90)),
            ],
            ..Default::default()
        };
        let at = |captured: &state::DesktopState, x, y, target| {
            recorded_node_at(captured, None, (x, y), target).map(|node| node.control_type)
        };
        assert_eq!(
            at(&captured, 160, 20, PointTarget::Action).unwrap(),
            "button"
        );
        assert_eq!(
            at(&captured, 20, 20, PointTarget::Action).unwrap(),
            "listitem"
        );
        assert!(
            at(&captured, 20, 70, PointTarget::Action)
                .unwrap_err()
                .contains("Type")
        );
        assert_eq!(at(&captured, 20, 70, PointTarget::Text).unwrap(), "edit");
        assert!(at(&captured, 500, 500, PointTarget::Any).is_err());

        captured
            .interactive_nodes
            .push(recorded(2, "button", (0, 0, 300, 300)));
        assert!(
            at(&captured, 160, 20, PointTarget::Action)
                .unwrap_err()
                .contains("Several captured windows")
        );
    }
}
