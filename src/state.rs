//! Global desktop state, populated by the Snapshot tool and consumed here so
//! Click/Type/Scroll/Move/MultiSelect/MultiEdit can resolve a UI element
//! `label` to screen coordinates without re-querying the accessibility tree.
//!
//! Several Snapshots are kept at once, each for the windows it read, so that
//! one caller's Snapshot of a window does not take away another's ids for a
//! different window. An element id names its Snapshot (its generation), and a
//! newer Snapshot of the same window replaces the older one.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::window::ProcessIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedAction {
    Invoke,
    SelectionItem,
    Toggle,
    ExpandCollapse,
}

impl SupportedAction {
    pub fn highest_priority(actions: &[Self]) -> Option<Self> {
        [
            Self::Invoke,
            Self::SelectionItem,
            Self::Toggle,
            Self::ExpandCollapse,
        ]
        .into_iter()
        .find(|candidate| actions.contains(candidate))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::SelectionItem => "select",
            Self::Toggle => "toggle",
            Self::ExpandCollapse => "expand_collapse",
        }
    }
}

/// The cached scroll position on each axis that reports a usable percentage.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollPosition {
    pub vertical: Option<f64>,
    pub horizontal: Option<f64>,
}

/// A single UI element discovered by Snapshot's accessibility-tree walk.
#[derive(Debug, Clone, Default)]
pub struct ElementNode {
    pub element_id: u64,
    pub parent_id: Option<u64>,
    pub owner_handle: isize,
    /// The process that owned the window at capture time, when recorded.
    pub owner_process: Option<ProcessIdentity>,
    pub runtime_id: Vec<i32>,
    pub automation_id: String,
    pub supported_actions: Vec<SupportedAction>,
    pub name: String,
    pub control_type: String,
    pub center: (i32, i32),
    /// Screen-coordinate bounding box `(left, top, right, bottom)`, used to
    /// draw the annotated-screenshot bounding box.
    pub bounding_box: (i32, i32, i32, i32),
    /// Whether this element held keyboard focus at capture time (used by
    /// WaitFor's `focused_element` condition).
    pub has_focus: bool,
    /// Whether no other element of its window, shown or not, had this type,
    /// automation id and name when it was captured.
    pub unique: bool,
    /// Captured for its text. Never addressed by label or id.
    pub informative: bool,
    /// A control kept for its text because it was disabled (greyed out) in a
    /// window that otherwise takes input.
    pub disabled: bool,
    /// What the control is set to, as shown to the caller: `checked`,
    /// `selected`, `expanded`, and their opposites.
    pub states: Vec<&'static str>,
    /// `ValuePattern.Value`, shortened; empty for a password field.
    pub value: String,
    /// Hint text shown when an input field is empty (cue banner or HelpText).
    pub placeholder: String,
    pub scroll_position: ScrollPosition,
    /// The control's own window, when it was read through window messages
    /// because UI Automation could not read it. Such a control is acted on
    /// through its messages too.
    pub native_window: Option<isize>,
    /// The list view whose row this is, when the row was named from the list
    /// view's own text because UI Automation gave it no name.
    pub list_view: Option<isize>,
    /// The original Firefox accessibility object, marshaled across COM apartments.
    pub(crate) ia2_target: Option<crate::ia2::Target>,
}

/// Flat lists of interactive/scrollable elements from one Snapshot.
/// Positional labels index into `interactive_nodes` first, then
/// `scrollable_nodes` for the remainder.
#[derive(Debug, Clone, Default)]
pub struct DesktopState {
    pub generation: u32,
    /// Top-level windows targeted by the Snapshot. A later Snapshot of any of them
    /// replaces this one.
    pub windows: Vec<isize>,
    /// Whether the Snapshot swept the whole desktop (`scope=all`), so its
    /// windows are a list of applications rather than one application.
    pub whole_desktop: bool,
    pub interactive_nodes: Vec<ElementNode>,
    pub scrollable_nodes: Vec<ElementNode>,
    /// Text the windows showed, so an action can report what changed. Never
    /// addressed by label or id.
    pub informative_nodes: Vec<ElementNode>,
    /// What holds other elements and is not listed for itself, such as a tree
    /// without a name. Known by the `parent` of those.
    pub containers: Vec<ElementNode>,
    /// `(owner window, value)` for fields holding a value, for the same report.
    pub value_text: Vec<(isize, String)>,
    /// Whether browser windows were read for their page only.
    pub use_dom: bool,
    /// Windows of `windows` that were not read to the end, so a control that
    /// can be acted on and is missing here may still have been there.
    pub partly_read: Vec<isize>,
    /// When the windows were read.
    pub taken_at: Option<std::time::Instant>,
}

impl ElementNode {
    /// What the element is called in a message: its name, or else its
    /// automation id written the way a Snapshot prints it.
    pub(crate) fn called(&self) -> String {
        let id = self.automation_id.trim();
        if self.name.trim().is_empty() && !id.is_empty() {
            format!("#{id}")
        } else {
            format!("{:?}", self.name)
        }
    }

    /// Whether the element's window is still the one captured, and not another
    /// process's that was given its handle.
    pub fn owner_is_same(&self) -> bool {
        self.owner_process
            .is_none_or(|process| process.owns(self.owner_handle))
    }
}

impl DesktopState {
    /// Every element addressable by id, in label order.
    pub fn nodes(&self) -> impl Iterator<Item = &ElementNode> {
        self.interactive_nodes.iter().chain(&self.scrollable_nodes)
    }
}

/// Snapshots kept at once, newest last. Each holds its own windows.
const KEPT_SNAPSHOTS: usize = 16;

#[derive(Clone, Copy)]
enum SnapshotOrigin {
    Explicit,
    Observation,
}

#[derive(Default)]
struct RetainedSnapshots {
    active: Vec<(DesktopState, SnapshotOrigin)>,
    // Superseded IDs are resolved against the latest active capture. Keep
    // automatic observations from consuming the caller's Snapshot budget.
    explicit: Vec<DesktopState>,
    observations: Vec<DesktopState>,
}

impl RetainedSnapshots {
    fn active(&self) -> impl DoubleEndedIterator<Item = &DesktopState> {
        self.active.iter().map(|(state, _)| state)
    }
}

static STATE: OnceLock<Mutex<RetainedSnapshots>> = OnceLock::new();
static GENERATION: AtomicU32 = AtomicU32::new(0);

pub fn next_generation() -> u32 {
    GENERATION.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

pub fn element_id(generation: u32, index: usize) -> u64 {
    ((generation as u64) << 32) | index as u64
}

fn state_lock() -> MutexGuard<'static, RetainedSnapshots> {
    STATE
        .get_or_init(|| Mutex::new(RetainedSnapshots::default()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Publishes a Snapshot (called by Snapshot after a capture). It replaces the
/// kept Snapshots that read any of its windows; the others stay usable.
pub fn set_state(state: DesktopState) {
    publish_state(state, SnapshotOrigin::Explicit, false);
}

pub(crate) fn set_observed_state(state: DesktopState) {
    publish_state(state, SnapshotOrigin::Observation, false);
}

/// Keeps a popup's read without replacing the window a bare follow-up targets.
pub(crate) fn set_popup_observation(state: DesktopState) {
    publish_state(state, SnapshotOrigin::Observation, true);
}

fn publish_state(state: DesktopState, origin: SnapshotOrigin, keep_latest: bool) {
    // A sweep of the whole desktop looks at no window in particular, and a
    // popup read on its own should not replace the window behind it.
    if !keep_latest {
        crate::window::note_viewed(if state.whole_desktop {
            0
        } else {
            state.windows.first().copied().unwrap_or(0)
        });
    }
    let mut retained = state_lock();
    let (replaced, still): (Vec<_>, Vec<_>) = std::mem::take(&mut retained.active)
        .into_iter()
        .partition(|(old, _)| {
            old.generation == state.generation
                || old
                    .windows
                    .iter()
                    .any(|window| state.windows.contains(window))
        });
    retained.active = still;
    if keep_latest && !retained.active.is_empty() {
        let index = retained.active.len() - 1;
        retained.active.insert(index, (state, origin));
    } else {
        retained.active.push((state, origin));
    }
    for (old, origin) in replaced {
        let history = match origin {
            SnapshotOrigin::Explicit => &mut retained.explicit,
            SnapshotOrigin::Observation => &mut retained.observations,
        };
        history.push(old);
        let excess = history.len().saturating_sub(KEPT_SNAPSHOTS);
        history.drain(..excess);
    }
    let excess = retained.active.len().saturating_sub(KEPT_SNAPSHOTS);
    retained.active.drain(..excess);
}

/// Forgets every Snapshot.
#[allow(dead_code)] // symmetry with set_state; no production caller yet
pub fn clear_state() {
    *state_lock() = RetainedSnapshots::default();
}

/// The desktop state published by the most recent Snapshot, if any.
///
/// The resolve functions answer questions about a single element; integration
/// tests need the whole published set to assert on what a Snapshot actually
/// discovered.
pub fn current_state() -> Option<DesktopState> {
    state_lock().active().next_back().cloned()
}

/// Every kept Snapshot as one, newest first: what the caller has seen of each
/// window. Their windows do not overlap, so neither do their elements.
pub(crate) fn combined_state() -> Option<DesktopState> {
    let kept = state_lock();
    let mut states = kept.active().rev();
    let mut combined = states.next()?.clone();
    for state in states {
        combined.windows.extend(&state.windows);
        combined
            .interactive_nodes
            .extend(state.interactive_nodes.iter().cloned());
        combined
            .scrollable_nodes
            .extend(state.scrollable_nodes.iter().cloned());
        combined
            .informative_nodes
            .extend(state.informative_nodes.iter().cloned());
        combined.value_text.extend(state.value_text.iter().cloned());
        combined.partly_read.extend(&state.partly_read);
    }
    // A window some kept Snapshot read to the end is known in full.
    let read_in_full: Vec<isize> = kept
        .active()
        .flat_map(|state| {
            state
                .windows
                .iter()
                .filter(|window| !state.partly_read.contains(window))
        })
        .copied()
        .collect();
    combined
        .partly_read
        .retain(|window| !read_in_full.contains(window));
    Some(combined)
}

/// The latest kept Snapshot that read `window` as part of its application,
/// not of the whole desktop.
pub(crate) fn kept_state_of(window: isize) -> Option<DesktopState> {
    state_lock()
        .active()
        .rev()
        .find(|state| state.windows.contains(&window))
        .filter(|state| !state.whole_desktop)
        .cloned()
}

/// The window the kept Snapshot that read `window` was taken of. A menu or
/// dialog is read as part of its application's window, and taking it on its
/// own would leave out the window behind it.
pub(crate) fn snapshot_target(window: isize) -> Option<isize> {
    state_lock()
        .active()
        .rev()
        .find(|state| state.windows.contains(&window))
        .filter(|state| !state.whole_desktop)
        .and_then(|state| state.windows.first().copied())
}

/// The window the latest kept Snapshot was taken of.
pub(crate) fn latest_target() -> Option<isize> {
    state_lock()
        .active()
        .next_back()
        .and_then(|state| state.windows.first().copied())
}

pub(crate) fn last_used_dom(handle: isize) -> bool {
    let root = crate::window::root_window(handle);
    state_lock()
        .active()
        .rev()
        .find(|state| state.windows.contains(&root))
        .is_some_and(|state| state.use_dom)
}

const EMPTY_STATE_ERROR: &str = "Desktop state is empty. Please call Snapshot first.";

/// Finds what the id of an element, or the `parent` of one, stood for in the
/// Snapshot that printed it.
pub(crate) fn resolve_container(id: u64) -> Result<ElementNode, String> {
    let kept = state_lock();
    kept.active()
        .chain(&kept.explicit)
        .chain(&kept.observations)
        .filter(|state| id >> 32 == state.generation as u64)
        .flat_map(|state| {
            state
                .nodes()
                .chain(&state.informative_nodes)
                .chain(&state.containers)
        })
        .find(|node| node.element_id == id)
        .cloned()
        .ok_or_else(|| {
            format!(
                "root_id {id} is not an id, or a parent, that a retained Snapshot listed. Call \
                 Snapshot for the window"
            )
        })
}

/// Finds an element by the id a Snapshot printed, in the Snapshot that
/// printed it.
pub fn resolve_element(id: u64) -> Result<ElementNode, String> {
    let kept = state_lock();
    if kept.active.is_empty() {
        return Err(EMPTY_STATE_ERROR.to_string());
    }
    let stale = || {
        format!(
            "Element id {id} is stale: its Snapshot is no longer retained. Call Snapshot again for that window and use a new id, or act on it with find."
        )
    };
    let Some(state) = kept
        .active()
        .find(|state| id >> 32 == state.generation as u64)
    else {
        let old = kept
            .explicit
            .iter()
            .chain(&kept.observations)
            .find(|state| id >> 32 == state.generation as u64)
            .and_then(|state| state.nodes().find(|node| node.element_id == id))
            .ok_or_else(stale)?;
        // Firefox actions can revalidate the captured COM object directly.
        // Remapping by name could target an identical control on a new page.
        if old.ia2_target.is_some()
            && kept
                .active()
                .any(|state| state.windows.contains(&old.owner_handle))
        {
            return Ok(old.clone());
        }
        // Found again, it keeps the id it was asked for by, so that the answer
        // names the elements the way the caller did.
        return kept
            .active()
            .rev()
            .find_map(|state| same_element(state, old))
            .map(|node| ElementNode {
                element_id: id,
                ..node.clone()
            })
            .ok_or_else(|| format!("Element id {id} is stale: its Snapshot is retained, but the control cannot be uniquely identified in the current view. Call Snapshot for that window."));
    };
    state
        .nodes()
        .find(|node| node.element_id == id)
        .cloned()
        .ok_or_else(|| format!("Element id {id} was not found"))
}

/// The element of `state` that `old`, from a Snapshot it replaced, was. It has
/// to be in the same window of the same process, and of the same type,
/// automation id and name: a virtualized list hands a row's runtime id to
/// another row when it scrolls, and a closed window's handle can go to another
/// application. Among those, the one with `old`'s runtime id, or else the only
/// one, when `old` was the only one too.
fn same_element<'a>(state: &'a DesktopState, old: &ElementNode) -> Option<&'a ElementNode> {
    let alike = || {
        state.nodes().filter(|node| {
            node.owner_handle == old.owner_handle
                && node.owner_process == old.owner_process
                && node.control_type == old.control_type
                && node.automation_id == old.automation_id
                && node.name == old.name
        })
    };
    if !old.runtime_id.is_empty()
        && let Some(node) = alike().find(|node| node.runtime_id == old.runtime_id)
    {
        return Some(node);
    }
    if !old.unique {
        return None;
    }
    let mut alike = alike();
    match (alike.next(), alike.next()) {
        (Some(node), None) if node.unique => Some(node),
        _ => None,
    }
}

/// Resolves a single UI element `label` to screen coordinates.
///
/// Labels index `interactive_nodes` first; values beyond that range index
/// into `scrollable_nodes` as an offset.
#[cfg(test)]
pub fn resolve_label(label: usize) -> Result<(i32, i32), String> {
    Ok(resolve_label_node(label)?.center)
}

/// Resolves a single UI element label to its complete Snapshot identity.
/// Callers that inject input use this to reject a label whose owner window
/// has moved or closed since the Snapshot was taken.
///
/// A bare label carries no generation, so a label from a superseded Snapshot
/// indexes into the current state and resolves to whatever now sits at that
/// position. Input tools therefore reach this through
/// `tools::support::resolve_label_value`, which sends a generation-scoped
/// `element_id` (what Snapshot prints) to [`resolve_element`] instead, and
/// keeps this positional path only for a bare index.
pub fn resolve_label_node(label: usize) -> Result<ElementNode, String> {
    let kept = state_lock();
    let state = kept
        .active()
        .next_back()
        .ok_or_else(|| EMPTY_STATE_ERROR.to_string())?;
    if label < state.interactive_nodes.len() {
        Ok(state.interactive_nodes[label].clone())
    } else {
        let idx = label - state.interactive_nodes.len();
        state
            .scrollable_nodes
            .get(idx)
            .cloned()
            .ok_or_else(|| format!("Label {label} out of range"))
    }
}

/// Resolves multiple UI element labels to screen coordinates in bulk.
#[cfg(test)]
pub fn resolve_labels(labels: &[usize]) -> Result<Vec<(i32, i32)>, String> {
    let kept = state_lock();
    let state = kept
        .active()
        .next_back()
        .ok_or_else(|| EMPTY_STATE_ERROR.to_string())?;
    let mut out = Vec::with_capacity(labels.len());
    for &label in labels {
        if label < state.interactive_nodes.len() {
            out.push(state.interactive_nodes[label].center);
        } else {
            let idx = label - state.interactive_nodes.len();
            match state.scrollable_nodes.get(idx) {
                Some(n) => out.push(n.center),
                None => return Err(format!("Label {label} out of range")),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    // Tests share process-global STATE; serialize them so they don't clobber
    // each other under `cargo test`'s default multi-threaded runner.
    static TEST_GUARD: StdMutex<()> = StdMutex::new(());

    fn node(x: i32, y: i32) -> ElementNode {
        ElementNode {
            element_id: 0,
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: Vec::new(),
            name: "n".into(),
            control_type: "Button".into(),
            center: (x, y),
            bounding_box: (x, y, x, y),
            ..Default::default()
        }
    }

    #[test]
    fn empty_state_errors() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        assert_eq!(resolve_label(0), Err(EMPTY_STATE_ERROR.to_string()));
        assert_eq!(resolve_labels(&[0]), Err(EMPTY_STATE_ERROR.to_string()));
    }

    #[test]
    fn resolves_interactive_then_scrollable_offset() {
        let _g = TEST_GUARD.lock().unwrap();
        set_state(DesktopState {
            generation: 0,
            interactive_nodes: vec![node(1, 1), node(2, 2)],
            scrollable_nodes: vec![node(3, 3)],
            ..Default::default()
        });
        assert_eq!(resolve_label(0), Ok((1, 1)));
        assert_eq!(resolve_label(1), Ok((2, 2)));
        assert_eq!(resolve_label(2), Ok((3, 3)));
        assert_eq!(resolve_label(3), Err("Label 3 out of range".to_string()));
        clear_state();
    }

    #[test]
    fn a_whole_desktop_sweep_names_no_window_to_read_again() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        set_state(DesktopState {
            windows: vec![10, 11],
            ..Default::default()
        });
        // A popup of an application is read with the window it was taken of.
        assert_eq!(snapshot_target(11), Some(10));
        set_state(DesktopState {
            windows: vec![20, 21],
            whole_desktop: true,
            ..Default::default()
        });
        // Another application of the sweep is read on its own.
        assert_eq!(snapshot_target(21), None);
        clear_state();
    }

    #[test]
    fn resolves_labels_in_bulk() {
        let _g = TEST_GUARD.lock().unwrap();
        set_state(DesktopState {
            generation: 0,
            interactive_nodes: vec![node(1, 1)],
            scrollable_nodes: vec![node(2, 2)],
            ..Default::default()
        });
        assert_eq!(resolve_labels(&[0, 1]), Ok(vec![(1, 1), (2, 2)]));
        assert_eq!(
            resolve_labels(&[0, 5]),
            Err("Label 5 out of range".to_string())
        );
        clear_state();
    }

    #[test]
    fn supported_actions_use_semantic_priority_order() {
        assert_eq!(
            SupportedAction::highest_priority(&[
                SupportedAction::Toggle,
                SupportedAction::Invoke,
                SupportedAction::SelectionItem,
            ]),
            Some(SupportedAction::Invoke)
        );
    }

    /// Publishes a Snapshot of `windows` holding `nodes`, numbered in order,
    /// and returns their ids.
    fn publish(windows: Vec<isize>, nodes: Vec<ElementNode>) -> Vec<u64> {
        publish_with(set_state, windows, nodes)
    }

    fn publish_with(
        set_state: fn(DesktopState),
        windows: Vec<isize>,
        nodes: Vec<ElementNode>,
    ) -> Vec<u64> {
        let generation = next_generation();
        let nodes: Vec<ElementNode> = nodes
            .into_iter()
            .enumerate()
            .map(|(index, mut node)| {
                node.element_id = element_id(generation, index);
                node
            })
            .collect();
        let ids = nodes.iter().map(|node| node.element_id).collect();
        set_state(DesktopState {
            generation,
            windows,
            interactive_nodes: nodes,
            ..Default::default()
        });
        ids
    }

    #[test]
    fn a_popup_is_read_again_from_the_window_its_snapshot_was_taken_of() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        publish(vec![7], Vec::new());
        publish(vec![1, 2], Vec::new());
        assert_eq!(snapshot_target(2), Some(1));
        assert_eq!(snapshot_target(7), Some(7));
        assert_eq!(snapshot_target(3), None);
        clear_state();
    }

    fn control(owner: isize, name: &str, runtime_id: Vec<i32>, x: i32) -> ElementNode {
        ElementNode {
            owner_handle: owner,
            name: name.to_string(),
            control_type: "button".to_string(),
            runtime_id,
            unique: true,
            ..node(x, x)
        }
    }

    #[test]
    fn a_new_snapshot_of_a_window_finds_the_elements_of_its_old_ids() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let old = publish(
            vec![1],
            vec![
                control(1, "Save", vec![42, 1], 10),
                control(1, "Open", Vec::new(), 30),
                control(1, "Gone", vec![42, 3], 50),
            ],
        );
        // Taken again, the window has moved and lost one control.
        let new = publish(
            vec![1],
            vec![
                control(1, "Open", Vec::new(), 31),
                control(1, "Save", vec![42, 1], 11),
            ],
        );
        let save = resolve_element(old[0]).unwrap();
        assert_eq!((save.element_id, save.center), (old[0], (11, 11)));
        let open = resolve_element(old[1]).unwrap();
        assert_eq!((open.element_id, open.center), (old[1], (31, 31)));
        assert_eq!(resolve_element(new[1]).unwrap().center, (11, 11));
        let error = resolve_element(old[2]).unwrap_err();
        assert!(error.contains("cannot be uniquely identified"));
        assert!(
            error.starts_with(&format!("Element id {} is stale", old[2])),
            "{error}"
        );
        // What a bare position and a coordinate refer to is the newest only.
        assert_eq!(combined_state().unwrap().interactive_nodes.len(), 2);
        clear_state();
    }

    #[test]
    fn observations_keep_explicit_ids_and_have_their_own_expiry() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let save = |x| control(1, "Save", vec![42, 1], x);
        let explicit = publish(vec![1], vec![save(10), control(1, "Gone", vec![42, 3], 50)]);
        let observed = (0..18)
            .map(|step| publish_with(set_observed_state, vec![1], vec![save(20 + step)])[0])
            .collect::<Vec<_>>();

        let resolved = resolve_element(explicit[0]).unwrap();
        assert_eq!(
            (resolved.element_id, resolved.center),
            (explicit[0], (37, 37))
        );
        assert!(
            resolve_element(explicit[1])
                .unwrap_err()
                .contains("is stale")
        );
        assert!(
            resolve_element(observed[0])
                .unwrap_err()
                .contains("no longer retained")
        );
        assert_eq!(resolve_element(observed[1]).unwrap().center, (37, 37));

        for _ in 0..16 {
            publish(vec![1], vec![save(100)]);
        }
        assert_eq!(resolve_element(explicit[0]).unwrap().center, (100, 100));
        publish(vec![1], vec![save(100)]);
        assert!(
            resolve_element(explicit[0])
                .unwrap_err()
                .contains("is stale")
        );
        assert_eq!(resolve_element(observed[17]).unwrap().center, (100, 100));
        clear_state();
    }

    #[test]
    fn an_old_id_is_not_moved_to_a_row_that_took_its_runtime_id() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let mut row_a = control(1, "Row A", vec![9, 1], 10);
        row_a.unique = false;
        let old = publish(vec![1], vec![row_a]);
        // Scrolled: the list gave row A's runtime id to row B.
        let mut row_b = control(1, "Row B", vec![9, 1], 10);
        row_b.unique = false;
        publish(vec![1], vec![row_b]);
        assert!(resolve_element(old[0]).unwrap_err().contains("is stale"));
        clear_state();
    }

    #[test]
    fn an_old_id_is_not_moved_to_another_process_given_the_handle() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let process = |start| {
            Some(ProcessIdentity {
                pid: 7,
                started: start,
            })
        };
        let mut ok = control(1, "OK", vec![5], 10);
        ok.owner_process = process(100);
        let old = publish(vec![1], vec![ok.clone()]);
        // The window closed, and another process got its handle.
        ok.owner_process = process(200);
        publish(vec![1], vec![ok]);
        assert!(resolve_element(old[0]).unwrap_err().contains("is stale"));
        clear_state();
    }

    #[test]
    fn an_old_id_of_a_control_that_is_not_unique_stays_stale() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let mut twin = control(1, "Item", Vec::new(), 10);
        twin.unique = false;
        let old = publish(vec![1], vec![twin.clone(), twin.clone()]);
        publish(vec![1], vec![twin.clone(), twin]);
        assert!(resolve_element(old[0]).unwrap_err().contains("is stale"));
        clear_state();
    }

    #[test]
    fn snapshots_of_other_windows_keep_each_others_ids() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let snapshot = |window: isize, x: i32, use_dom: bool| {
            let generation = next_generation();
            let mut node = node(x, x);
            node.element_id = element_id(generation, 0);
            set_state(DesktopState {
                generation,
                windows: vec![window],
                interactive_nodes: vec![node.clone()],
                use_dom,
                ..Default::default()
            });
            node.element_id
        };
        let (a, b) = (snapshot(1, 10, true), snapshot(2, 20, false));
        assert_eq!(resolve_element(a).unwrap().center, (10, 10));
        assert_eq!(resolve_element(b).unwrap().center, (20, 20));
        assert!(last_used_dom(1));
        assert!(!last_used_dom(2));
        // The newest is what a bare position and a coordinate refer to.
        assert_eq!(current_state().unwrap().windows, [2]);
        assert_eq!(resolve_label(0), Ok((20, 20)));
        let combined = combined_state().unwrap();
        assert_eq!(combined.windows, [2, 1]);
        assert_eq!(combined.interactive_nodes.len(), 2);

        // Only so many are kept; the oldest go first.
        for window in 3..3 + KEPT_SNAPSHOTS as isize {
            snapshot(window, 0, false);
        }
        assert!(resolve_element(a).unwrap_err().contains("is stale"));
        clear_state();
    }

    #[test]
    fn popup_observation_keeps_latest_target_and_resolves_both() {
        let _g = TEST_GUARD.lock().unwrap();
        clear_state();
        let parent_gen = next_generation();
        let mut parent = node(10, 10);
        parent.element_id = element_id(parent_gen, 0);
        set_state(DesktopState {
            generation: parent_gen,
            windows: vec![100],
            interactive_nodes: vec![parent.clone()],
            ..Default::default()
        });
        let popup_gen = next_generation();
        let mut popup_item = node(20, 20);
        popup_item.element_id = element_id(popup_gen, 0);
        set_popup_observation(DesktopState {
            generation: popup_gen,
            windows: vec![200],
            interactive_nodes: vec![popup_item.clone()],
            ..Default::default()
        });
        assert_eq!(latest_target(), Some(100));
        assert_eq!(resolve_element(parent.element_id).unwrap().center, (10, 10));
        assert_eq!(
            resolve_element(popup_item.element_id).unwrap().center,
            (20, 20)
        );
        clear_state();
    }
}
