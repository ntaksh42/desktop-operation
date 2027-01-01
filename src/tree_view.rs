//! Items of Win32 tree views, read and acted on with the tree view's own
//! messages, for a window UI Automation cannot read.
//!
//! `TVM_GETITEMW` and `TVM_GETITEMRECT` pass a pointer, so the buffer they
//! point to is placed in the tree view's own process.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::MapWindowPoints;

use crate::remote_buffer::RemoteBuffer;
use crate::win32_tree::{MESSAGE_TIMEOUT_MS, class_name, send, send_with_timeout};

const TVM_EXPAND: u32 = 0x1102;
const TVM_GETITEMRECT: u32 = 0x1104;
const TVM_GETNEXTITEM: u32 = 0x110A;
const TVM_SELECTITEM: u32 = 0x110B;
const TVM_ENSUREVISIBLE: u32 = 0x1114;
const TVM_GETITEMW: u32 = 0x113E;

const TVGN_ROOT: usize = 0x0;
const TVGN_NEXT: usize = 0x1;
const TVGN_CHILD: usize = 0x4;
const TVGN_CARET: usize = 0x9;

const TVE_COLLAPSE: usize = 0x1;
const TVE_EXPAND: usize = 0x2;

const TVIF_TEXT: u32 = 0x1;
const TVIF_STATE: u32 = 0x8;
const TVIF_CHILDREN: u32 = 0x40;
const TVIS_SELECTED: u32 = 0x2;
const TVIS_EXPANDED: u32 = 0x20;

/// Longest item text read.
const TEXT_CHARS: usize = 260;
/// Bytes set aside for `TVITEMW` at the start of the buffer, the text after it.
const ITEM_BYTES: usize = 80;

pub(crate) fn is_tree_view(window: HWND) -> bool {
    class_name(window)
        .split('.')
        .any(|part| part.eq_ignore_ascii_case("SysTreeView32"))
}

/// One item of a tree view, as read.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub handle: isize,
    /// The index in the read list of the item it is under.
    pub parent: Option<usize>,
    pub text: String,
    pub selected: bool,
    pub expanded: bool,
    pub has_children: bool,
    /// Where its text is on the screen; `None` when it is scrolled out of view.
    pub rect: Option<RECT>,
}

/// The items of the tree view `tree` that show, those under collapsed items
/// left out, at most `limit` of them, each after the item it is under.
pub(crate) fn shown_items(tree: HWND, limit: usize) -> Vec<Item> {
    let Some(remote) = Remote::open(tree) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut next = send(tree, TVM_GETNEXTITEM, TVGN_ROOT, 0).unwrap_or(0) as isize;
    remote.collect(tree, &mut next, None, limit, &mut items);
    items
}

/// Selects `item` the way a click on it does, and scrolls it into view. The
/// tree view tells its window of the change itself.
pub(crate) fn select_item(tree: HWND, item: isize) -> Result<(), String> {
    if !is_tree_view(tree) {
        return Err("The tree is gone".to_string());
    }
    let _ = send(tree, TVM_ENSUREVISIBLE, 0, item);
    match send(tree, TVM_SELECTITEM, TVGN_CARET, item) {
        Some(0) => Err("The tree did not take the selection".to_string()),
        Some(_) => Ok(()),
        None => Err("The tree did not answer".to_string()),
    }
}

pub(crate) fn selected_item(tree: HWND) -> Option<isize> {
    selected_item_with_timeout(tree, MESSAGE_TIMEOUT_MS)
}

pub(crate) fn selected_item_with_timeout(tree: HWND, timeout_ms: u32) -> Option<isize> {
    send_with_timeout(tree, TVM_GETNEXTITEM, TVGN_CARET, 0, timeout_ms).map(|item| item as isize)
}

/// Expands or collapses `item`.
pub(crate) fn expand_item(tree: HWND, item: isize, open: bool) -> Result<(), String> {
    if !is_tree_view(tree) {
        return Err("The tree is gone".to_string());
    }
    let action = if open { TVE_EXPAND } else { TVE_COLLAPSE };
    match send(tree, TVM_EXPAND, action, item) {
        Some(_) => Ok(()),
        None => Err("The tree did not answer".to_string()),
    }
}

/// Whether `item` is expanded, `None` when the tree does not answer.
pub(crate) fn is_expanded(tree: HWND, item: isize) -> Option<bool> {
    let remote = Remote::open(tree)?;
    remote.read_item(tree, item).map(|read| read.expanded)
}

/// Where `item`'s text is on the screen.
pub(crate) fn item_rect(tree: HWND, item: isize) -> Option<RECT> {
    Remote::open(tree)?.item_rect(tree, item)
}

/// Whether an item rectangle in client coordinates overlaps the tree's visible client area.
fn item_rect_visible(item: &RECT, client: &RECT) -> bool {
    item.right > item.left
        && item.bottom > item.top
        && item.right > client.left
        && item.left < client.right
        && item.bottom > client.top
        && item.top < client.bottom
}

/// What `TVM_GETITEMW` tells of one item.
struct ReadItem {
    text: String,
    selected: bool,
    expanded: bool,
    has_children: bool,
}

/// A buffer in the tree view's process.
struct Remote(RemoteBuffer);

impl Remote {
    fn open(tree: HWND) -> Option<Self> {
        RemoteBuffer::open(tree, ITEM_BYTES + TEXT_CHARS * 2).map(Self)
    }

    fn read_item(&self, tree: HWND, item: isize) -> Option<ReadItem> {
        if self.0.is_unanswered() {
            return None;
        }
        let text = self.0.address() + ITEM_BYTES as u64;
        let mut request = vec![0u8; ITEM_BYTES];
        let mask = TVIF_TEXT | TVIF_STATE | TVIF_CHILDREN;
        request[0..4].copy_from_slice(&mask.to_le_bytes());
        // hItem, state, stateMask, pszText, cchTextMax, then iImage,
        // iSelectedImage and cChildren.
        let (state_at, children_at) = if self.0.narrow {
            request[4..8].copy_from_slice(&(item as u32).to_le_bytes());
            request[12..16].copy_from_slice(&(TVIS_SELECTED | TVIS_EXPANDED).to_le_bytes());
            request[16..20].copy_from_slice(&(text as u32).to_le_bytes());
            request[20..24].copy_from_slice(&(TEXT_CHARS as i32).to_le_bytes());
            (8, 32)
        } else {
            request[8..16].copy_from_slice(&(item as u64).to_le_bytes());
            request[20..24].copy_from_slice(&(TVIS_SELECTED | TVIS_EXPANDED).to_le_bytes());
            request[24..32].copy_from_slice(&text.to_le_bytes());
            request[32..36].copy_from_slice(&(TEXT_CHARS as i32).to_le_bytes());
            (16, 44)
        };
        self.0.write(&request)?;
        if self.0.ask(tree, TVM_GETITEMW, 0)? == 0 {
            return None;
        }
        let mut answer = vec![0u8; ITEM_BYTES];
        self.0.read(0, &mut answer)?;
        let word = |at: usize| u32::from_le_bytes(answer[at..at + 4].try_into().unwrap());
        let state = word(state_at);
        let mut chars = vec![0u8; TEXT_CHARS * 2];
        self.0.read(ITEM_BYTES, &mut chars)?;
        let wide: Vec<u16> = chars
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .take_while(|&unit| unit != 0)
            .collect();
        Some(ReadItem {
            text: String::from_utf16_lossy(&wide),
            selected: state & TVIS_SELECTED != 0,
            expanded: state & TVIS_EXPANDED != 0,
            has_children: word(children_at) as i32 != 0,
        })
    }

    fn item_rect(&self, tree: HWND, item: isize) -> Option<RECT> {
        if self.0.is_unanswered() {
            return None;
        }
        // The box's first member names the item on the way in.
        let mut request = [0u8; 16];
        if self.0.narrow {
            request[0..4].copy_from_slice(&(item as u32).to_le_bytes());
        } else {
            request[0..8].copy_from_slice(&(item as u64).to_le_bytes());
        }
        self.0.write(&request)?;
        // Only the text's box, the way a click on the item lands.
        if self.0.ask(tree, TVM_GETITEMRECT, 1)? == 0 {
            return None;
        }
        let mut bytes = [0u8; 16];
        self.0.read(0, &mut bytes)?;
        let value = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let local = RECT {
            left: value(0),
            top: value(4),
            right: value(8),
            bottom: value(12),
        };
        let mut client = RECT::default();
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetClientRect(tree, &mut client) }
            .is_err()
            || !item_rect_visible(&local, &client)
        {
            return None;
        }
        let mut corners = [
            POINT {
                x: local.left,
                y: local.top,
            },
            POINT {
                x: local.right,
                y: local.bottom,
            },
        ];
        unsafe {
            MapWindowPoints(Some(tree), None, &mut corners);
        }
        Some(RECT {
            left: corners[0].x,
            top: corners[0].y,
            right: corners[1].x,
            bottom: corners[1].y,
        })
    }

    /// Adds `*next` and the items after it under `parent`, with the items
    /// under each expanded one.
    fn collect(
        &self,
        tree: HWND,
        next: &mut isize,
        parent: Option<usize>,
        limit: usize,
        items: &mut Vec<Item>,
    ) {
        while *next != 0 && items.len() < limit {
            let handle = *next;
            let Some(read) = self.read_item(tree, handle) else {
                return;
            };
            let index = items.len();
            items.push(Item {
                handle,
                parent,
                text: read.text,
                selected: read.selected,
                expanded: read.expanded,
                has_children: read.has_children,
                rect: self.item_rect(tree, handle),
            });
            if read.expanded {
                let mut child =
                    send(tree, TVM_GETNEXTITEM, TVGN_CHILD, handle).unwrap_or(0) as isize;
                self.collect(tree, &mut child, Some(index), limit, items);
            }
            *next = send(tree, TVM_GETNEXTITEM, TVGN_NEXT, handle).unwrap_or(0) as isize;
        }
    }
}

/// The runtime id of `item` of `tree` read here: the mark, the tree's handle,
/// and the item's handle in two halves.
pub(crate) fn runtime_id(mark: i32, tree: HWND, item: isize) -> Vec<i32> {
    let item = item as u64;
    vec![
        mark,
        tree.0 as isize as i32,
        item as u32 as i32,
        (item >> 32) as u32 as i32,
    ]
}

/// The item a runtime id from [`runtime_id`] names.
pub(crate) fn item_of(runtime_id: &[i32]) -> Option<isize> {
    let [_, _, low, high] = runtime_id else {
        return None;
    };
    Some(((*high as u32 as u64) << 32 | *low as u32 as u64) as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_rect_visible_checks_client_overlap() {
        let client = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 90,
        };
        assert!(item_rect_visible(
            &RECT {
                left: 10,
                top: 10,
                right: 80,
                bottom: 28,
            },
            &client
        ));
        assert!(!item_rect_visible(
            &RECT {
                left: 10,
                top: -30,
                right: 80,
                bottom: 0,
            },
            &client
        ));
        assert!(!item_rect_visible(
            &RECT {
                left: 10,
                top: 90,
                right: 80,
                bottom: 108,
            },
            &client
        ));
    }

    #[test]
    fn an_items_handle_survives_its_runtime_id() {
        let tree = HWND(0x1234 as *mut _);
        for item in [0x1_0000_0010_isize, 0x7ff0_1234_5678, 42] {
            assert_eq!(item_of(&runtime_id(7, tree, item)), Some(item));
        }
        assert_eq!(item_of(&[7, 0x1234]), None);
    }

    /// A tree view on its own thread: "Root" with "Child A" and "Child B"
    /// under it, then "Other". Returns the tree and the top-level window.
    fn show_tree() -> (isize, isize) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::Controls::{
            HTREEITEM, ICC_TREEVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TVI_LAST,
            TVIF_TEXT as TEXT_FLAG, TVINSERTSTRUCTW, TVITEMW, TVS_HASBUTTONS, TVS_HASLINES,
            TVS_LINESATROOT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, GetMessageW, MSG, SendMessageW, TranslateMessage,
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};
        const TVM_INSERTITEMW: u32 = 0x1132;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_TREEVIEW_CLASSES,
            });
            let top = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Static"),
                w!("tree_view item test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                300,
                300,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let style = TVS_HASBUTTONS | TVS_HASLINES | TVS_LINESATROOT;
            let tree = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("SysTreeView32"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                280,
                260,
                Some(top),
                None,
                None,
                None,
            )
            .unwrap();
            let mut texts: Vec<Vec<u16>> = Vec::new();
            let mut insert = |parent: HTREEITEM, text: &str| {
                texts.push(text.encode_utf16().chain([0]).collect());
                let mut entry = TVINSERTSTRUCTW {
                    hParent: parent,
                    hInsertAfter: TVI_LAST,
                    ..Default::default()
                };
                entry.Anonymous.item = TVITEMW {
                    mask: TEXT_FLAG,
                    pszText: windows::core::PWSTR(texts.last_mut().unwrap().as_mut_ptr()),
                    ..Default::default()
                };
                let item = SendMessageW(
                    tree,
                    TVM_INSERTITEMW,
                    None,
                    Some(LPARAM(&entry as *const _ as isize)),
                );
                HTREEITEM(item.0)
            };
            let root = insert(HTREEITEM(0), "Root");
            insert(root, "Child A");
            insert(root, "Child B");
            insert(HTREEITEM(0), "Other");
            SendMessageW(
                tree,
                TVM_EXPAND,
                Some(WPARAM(TVE_EXPAND)),
                Some(LPARAM(root.0)),
            );
            sender.send((tree.0 as isize, top.0 as isize)).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        });
        receiver.recv().unwrap()
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn offscreen_items_return_no_rect_and_can_be_selected() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::Controls::{
            HTREEITEM, ICC_TREEVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TVI_LAST,
            TVIF_TEXT as TEXT_FLAG, TVINSERTSTRUCTW, TVITEMW, TVS_HASBUTTONS, TVS_HASLINES,
            TVS_LINESATROOT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, GetMessageW, MSG, PostMessageW, SendMessageW,
            TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WS_CHILD,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};
        const TVM_INSERTITEMW: u32 = 0x1132;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_TREEVIEW_CLASSES,
            });
            let top = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Static"),
                w!("tree_view scroll test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                260,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let style = TVS_HASBUTTONS | TVS_HASLINES | TVS_LINESATROOT;
            let tree = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("SysTreeView32"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                220,
                90,
                Some(top),
                None,
                None,
                None,
            )
            .unwrap();
            let mut texts: Vec<Vec<u16>> = Vec::new();
            for i in 0..25 {
                let text = format!("Row {i}");
                texts.push(text.encode_utf16().chain([0]).collect());
                let mut entry = TVINSERTSTRUCTW {
                    hParent: HTREEITEM(0),
                    hInsertAfter: TVI_LAST,
                    ..Default::default()
                };
                entry.Anonymous.item = TVITEMW {
                    mask: TEXT_FLAG,
                    pszText: windows::core::PWSTR(texts.last_mut().unwrap().as_mut_ptr()),
                    ..Default::default()
                };
                SendMessageW(
                    tree,
                    TVM_INSERTITEMW,
                    None,
                    Some(LPARAM(&entry as *const _ as isize)),
                );
            }
            sender.send((tree.0 as isize, top.0 as isize)).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        });
        let (tree, top) = receiver.recv().unwrap();
        let tree = HWND(tree as *mut _);
        let items = shown_items(tree, 50);
        assert_eq!(items.len(), 25);
        assert!(items[0].rect.is_some(), "first row should be visible");
        assert!(
            items[24].rect.is_none(),
            "last scrolled row must not report a screen rect: {:?}",
            items[24].rect
        );
        select_item(tree, items[24].handle).unwrap();
        assert_eq!(selected_item(tree), Some(items[24].handle));
        assert!(
            item_rect(tree, items[24].handle).is_some(),
            "selected row should scroll into view"
        );
        unsafe {
            let _ = PostMessageW(Some(HWND(top as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop session; run with --ignored"]
    fn items_are_read_selected_and_folded_through_messages() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        let (tree, top) = show_tree();
        let tree = HWND(tree as *mut _);
        let items = shown_items(tree, 50);
        let shape: Vec<(&str, Option<usize>, bool)> = items
            .iter()
            .map(|item| (item.text.as_str(), item.parent, item.has_children))
            .collect();
        assert_eq!(
            shape,
            [
                ("Root", None, true),
                ("Child A", Some(0), false),
                ("Child B", Some(0), false),
                ("Other", None, false),
            ]
        );
        assert!(items[0].expanded);
        let (a, b) = (items[1].rect.unwrap(), items[2].rect.unwrap());
        assert!(b.top > a.top);
        select_item(tree, items[2].handle).unwrap();
        assert_eq!(selected_item(tree), Some(items[2].handle));
        assert!(shown_items(tree, 50)[2].selected);
        expand_item(tree, items[0].handle, false).unwrap();
        assert_eq!(is_expanded(tree, items[0].handle), Some(false));
        let folded: Vec<String> = shown_items(tree, 50)
            .into_iter()
            .map(|item| item.text)
            .collect();
        assert_eq!(folded, ["Root", "Other"]);
        assert!(item_rect(tree, items[3].handle).is_some());
        unsafe {
            let _ = PostMessageW(Some(HWND(top as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}
