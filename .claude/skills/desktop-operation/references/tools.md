# Tool parameter reference

Distilled from `src/server.rs` and `docs/SPEC.md`. Parameters marked `?` are optional.

`headed: bool` (default false) is a parameter of InvokeElement, Click, Type, Scroll, Move, Shortcut, MultiSelect, MultiEdit, Sequence and App. It lets that one call use the mouse and keyboard and bring windows to the front. `WINDOWS_MCP_BACKGROUND=1` (`true`/`on`) and a locked session refuse it; `WINDOWS_MCP_BACKGROUND=0` (`false`/`off`) disables background enforcement unless the session is locked.

`label` takes an element id printed by a retained Snapshot.

Those same tools say whether their input reached the application. The text starts with `disposition: <value> (retry: safe|unsafe)`, and `structuredContent` holds `disposition` and `retry_safe` (`launch_executable`, whose text is JSON, gets the two fields in that object instead):

| disposition | meaning |
|---|---|
| `not_delivered` | nothing was sent; the only value that is safe to retry |
| `delivered_verified` | sent, and the result was read back as asked |
| `delivered_unverified` | sent, but not read back (mouse and keyboard input always), or read back as something else |
| `partially_delivered` | earlier actions of the call were sent before a later one was refused |
| `delivery_uncertain` | it may or may not have arrived |

## Contents

- [Observation: Screenshot, Record, Snapshot, DisplayInventory, CursorPosition, CaretInfo](#observation)
- [Element actions: InvokeElement, Click, Type, Scroll, Move, MultiSelect, MultiEdit, Sequence](#element-actions)
- [Keyboard: Shortcut](#keyboard)
- [Synchronization: Wait, WaitFor](#synchronization)
- [Apps and windows: App](#apps-and-windows)
- [System: PowerShell, FileSystem, Registry, Process, Clipboard, Notification, Doctor](#system)
- [Web: Scrape](#web)

## Observation

### Screenshot

Fast capture: text summary + PNG. No UI tree.

| param | type | default | notes |
|---|---|---|---|
| use_annotation | bool | false | currently a no-op — accepted but ignored (unlike Snapshot's) |
| width_reference_line / height_reference_line | int? | null | grid lines; both required to take effect |
| format | png \| jpeg \| webp | png | jpeg is the smallest for photos and drawings; webp is lossless and smaller than png |
| display | [int]? | null | restrict capture to display indices (see DisplayInventory) |
| window | string? | null | fuzzy title match; capture only that window, even when covered. Incompatible with `display` |

Output text includes cursor position, screenshot size, virtual-desktop and window tables (omitted when `window` is set), plus the coordinate conversion to apply before passing image pixels to any `loc=` argument:

- `Screenshot Coordinate Scale: S` (image downscaled) — `screen = (image_x × S, image_y × S)`.
- `Screenshot Coordinate Transform: screen = (origin_x + image_x × S, origin_y + image_y × S)` — emitted whenever the image is downscaled (`S < 1.0`) or the capture origin is non-zero (a monitor left of/above the primary, a `display`-restricted capture, or a `window` capture). `origin_x`/`origin_y` may be negative; preserve the sign. Scale alone is wrong when origin is non-zero.

Use whichever formula (`Transform` when present, else `Scale`) the output reports.

Screen vs. window capture:

| | screen (default / `display`) | `window` |
|---|---|---|
| Method | GDI `BitBlt` of the composed desktop (DXGI only as fallback) | `PrintWindow(PW_RENDERFULLCONTENT)`: the window renders itself |
| Shows | exactly what is visible, including windows in front | the window alone, even when covered or partly off-screen |
| Use for | deciding where to click; verifying what the user sees | reading a background window without activating it |
| Coordinates | transform emitted when downscaled or origin is non-zero | always a `Screenshot Coordinate Transform` with origin = window's top-left |
| Fails when | — | window minimized (error: restore it first) |

With `window`, the output has `Screenshot Window: <title>` and `Screenshot Backend: printwindow`. If the window cannot render itself (some GPU-rendered apps), it falls back to the window's screen region and says so in the backend line; windows in front of it then appear in the image. A coordinate taken from a window capture is only clickable if nothing covers that point — bring the window forward (`App`) before clicking.

A `Screenshot Warning:` line means the image came back almost entirely black: Windows gave no desktop content (locked workstation, secure desktop, minimized or disconnected RDP, or a server outside the interactive session). Do not read or click from that image; run `Doctor`.

### Record

Records the screen, displays, or one window to an animated GIF. Two calls: `start` returns at once and records in the background, so act with other tools, then `stop`.

| param | type | default | notes |
|---|---|---|---|
| action | "start" \| "stop" | required | |
| fps | int | 5 | 1-10; start only |
| max_duration | int | 30 | 1-60 seconds; the recording ends by itself here; start only |
| display | [int]? | null | same as Screenshot; start only |
| window | string? | null | same as Screenshot, even when covered; incompatible with `display`; start only |
| path | string? | `%TEMP%\desktop-operation\record-<timestamp>.gif` | absolute; an existing file is refused; start only |

`stop` returns the saved path, GIF size, frame count, duration and file size. The GIF is downscaled by `min(1280/w, 720/h, WINDOWS_MCP_SCREENSHOT_SCALE, 1.0)`, has no mouse cursor, and merges unchanged frames, so an idle stretch costs no space. One recording at a time. A `Recording Warning:` line means every frame was black — see the `Screenshot Warning` note above.

### Process targeting

A name that fits no title is looked up among the names of open menu popups, then among executable and package names (`window="notepad"` works whatever language the title is in). When several windows fit equally well, nothing is done and the answer lists each as `"pid:N title"`, ready to pass. When one was chosen among several, the answer names the others. A name that fits only a hidden window, or one on another virtual desktop, says so.

Use `window="pid:1234 Editor"` to restrict a title search to one process. Use `pid:1234` alone only for a process with one titled window. Title matching in this mode is a case-insensitive substring with exact names preferred. Ambiguous targets fail. Snapshot window tables include PID. The same selector works in InvokeElement, Screenshot, Menu, and WaitFor's window_name. Window existence waits accept any matching title in the specified PID.

### Snapshot

A nonempty `find` also searches exposed Windows list views without scrolling (up to 500 rows total within a 400 ms search budget). Matching hidden rows appear as `[offscreen]` without ids. Use InvokeElement with the exact name to reveal and act. Counts include those rows. An incomplete offscreen scan is marked.

UI accessibility tree with element ids and semantic actions.

| param | type | default | notes |
|---|---|---|---|
| scope | "foreground" \| "all" | foreground | `all` = whole-desktop discovery |
| window | string? | null | fuzzy title match for one app; incompatible with scope=all |
| root_id | uint64? | null | read only the element with this id, or the one other elements name as their `parent=` (a tree, list, table or pane), and what is inside it. Faster and shorter than the whole window; ids given before stay usable. Takes the place of `window`, `scope` and `display` |
| max_elements | int? | null | most element lines listed, after `find` and `role`; says how many were left out |
| timeout_ms | int | 2000 (8000 for `scope=all`) | 100-30000; soft scan budget; slow provider calls may overrun it; partial trees are marked truncated |
| use_vision | bool | false | adds an annotated screenshot of the named window if `window` is set and `display` is omitted |
| use_dom | bool | false | page contents of a Chromium- or Gecko-based window; its ordinary controls when no page can be read; requires use_ui_tree=true |
| use_ui_tree | bool | true | |
| use_annotation | bool | true | number badges on the vision image |
| display | [int]? | null | |
| width_reference_line / height_reference_line | int? | null | |
| summary | bool | false | only element counts per window and control type; requires use_ui_tree=true |
| find | string? | null | only elements with this text in their name or automation id; requires use_ui_tree=true |
| find_value | bool | false | let `find` also match what a control holds: a field's text, a choice, a list row's other columns, including offscreen ListView rows. When nothing matches, labels whose field could not be read are named |
| full_value | bool | false | read one matched edit or combo box in full, JSON-escaped. A combo box and the text field in it count as one. Use find or role without summary. Passwords are excluded. Native fields over 65,536 UTF-16 units report unavailable |
| role | string? | null | only elements of this control type, such as `button`; combines with `find`; requires use_ui_tree=true |

UI Tree lines look like `(x,y) controltype "name" [action: click]` with element ids. The server retains up to 16 active Snapshots plus up to 16 superseded ones. When a new scan overlaps an earlier Snapshot's windows, the older Snapshot moves to superseded retention and its ids hand over to the matching control in the newer scan (matched by owner window/process, control type, automation id, and name, plus runtime id or uniqueness). Only controls not found again, evicted past the 16-entry retention cap, or belonging to a closed window (even if another process later received the same HWND) become stale and are rejected.

With `window` or `root_id`, the answer starts at the controls: the cursor, displays and the list of open windows come only with the other scopes. Text is shown with ␍, ␊ and ␉ for line breaks and tabs and is otherwise as it is, backslashes included; only `full_value` is JSON-escaped.

States tell a list row's check box (`checked` / `unchecked`) apart from its selection (`selected`). A slider's value reads `position (minimum-maximum)`; what a position stands for is the application's. A list read through window messages says which of its items are in view, and that check boxes are unknown when its application draws the items and tells nothing of them. A grid row with `row position unknown` or `not in view` prints the grid's bounds in place of a point to click. While a drop-down list is open, its items are listed and can be waited for.

Owner-drawn rows with no accessible label can show `name-unavailable`. A blank label alone cannot establish a heading. On the window-message path, XTPGrid tables show cells in column order, with numbered columns where labels are missing. Inspect the reported screen bounds in Screenshot if rows are unavailable.

### DisplayInventory

No parameters. Returns per-display JSON: index, device, primary, bounds, work_area, resolution, orientation, effective_dpi, scale. The index matches Snapshot/Screenshot's `display` parameter.

### CursorPosition

No parameters. Returns `Cursor position: (x, y)` in screen coordinates — already real screen coordinates, so no scale/transform conversion applies.

### CaretInfo

No parameters. Returns the caret position, or up to 200 characters of selected text, from the focused UI Automation text element. Useful for verifying focus and content after `Type` without a full screenshot.

Errors (not empty results) when the focused element does not support TextPattern, or returns no selection range — treat a failure as "focus is not in a text field", not as a tool fault.

## Element actions

### InvokeElement

On a visible lookup miss, specify an exact row name in `find` with `role="listitem"` or no role. For standard Windows list views with visible rows, it checks up to 500 rows total within a 400 ms search budget, reveals a unique match and rechecks it before acting. A visible list row matched by name also gets checked for offscreen duplicates. Exact names take priority over substrings. For repeated settings, read the row values with Snapshot and choose a visible element id from the correct section. Offscreen rows show values but have no actionable element id. Incomplete reads report an unknown count or a lower bound. After window_open, wait for element_enabled when a new editor takes time to initialize.

For a single delivered action, `status="processing"` means a new progress dialog appeared and completion is unknown. Do not repeat the action. Check the result with WaitFor or Snapshot.

| param | type | default | notes |
|---|---|---|---|
| element_id | uint64? | null | from a retained Snapshot or an earlier InvokeElement's new controls; give ids or find/role, not both |
| element_ids | [uint64]? | null | several ids invoked in order, after element_id; stops at the first failure and reports what ran |
| action | string | auto | auto / invoke / select / add_to_selection / toggle / check / uncheck / expand / collapse / context_menu / double_click; check, uncheck, expand and collapse do nothing when the element is already so. `double_click` is for a row or picture that acts only when double-clicked, such as a parts list that adds the part to a layout: it selects the row when it can, then posts the double-click message and the release to the window under the element's center. It does not move the cursor, and sends no press first, because a list that gets a posted press starts a drag. A window whose class does not take double-clicks is refused |
| wait_for | string? | null | then wait until the application shows this text |
| wait_for_gone | string? | null | then wait until it no longer does, in the title of an open window either |
| wait_for_window | string? | null | wait for a new window in the target process by case-insensitive title substring (one action only). Existing windows do not count. Check the dialog text for success or failure. |
| wait_timeout | float | 10.0 | `0 < wait_timeout ≤ 120`; shared by `wait_for_window`, `wait_for` and `wait_for_gone`, in that order. For double_click the tool deadline includes this allowance. Setting it explicitly without other waits extends text observation when enabled |
| find | string? | null | instead of an id: the control whose name or automation id contains this text; an exact match wins. Refused with the candidates' ids when several fit |
| role | string? | null | control type for find, or alone |
| window | string? | null | fuzzy title for find and role; defaults to the latest Snapshot's window |
| fallback_to_click | bool | false | allow validated coordinate click when no semantic action exists; needs `headed` |
| report_text | bool? | null | briefly check for new text by default. `true` allows up to 400 ms of polling without another confirmation. `false` skips the text report and the list of new controls |

Finds each element again by RuntimeId within its window. When the application rebuilt its tree, the element is recognized by type, AutomationId and name, provided that combination is unique both at Snapshot time and now. `auto` executes the first available of Invoke → SelectionItem.Select → Toggle → ExpandCollapse (plus `LegacyIAccessible.DoDefaultAction`, except on `edit`/`document`, when `fallback_to_click=false`). Stale ids, closed windows, disabled controls, windows blocked by a dialog, and ambiguous matches return errors. The text report compares against the target window's retained Snapshot and shows up to 15 new entries. After acting, the window is read again and kept as its Snapshot. The controls that were not there before are listed with their ids, up to 25, leaving out those with neither a name nor an automation id: in the text under `New controls, ready for InvokeElement:`, and in the data as `new_elements`. An earlier id keeps working when that read finds its control again, as with any new Snapshot. When a window opened and no control was listed (with `report_text=false`, or when every new control is unnamed), the text ends with `Snapshot it with window=<title> for its controls.` Use `wait_for` or `wait_for_gone` when the action must produce a delayed result.

With `find` or `role` in place of ids, the window is read first and kept as its Snapshot; `window` alone is an error, and an empty `find` or `role` is refused. One fitting control is acted on. Several are refused (`not_delivered`) with up to 10 of them listed as `id=... type "name"` lines, so the next call can pass one; none is refused too. When the read ran out of time (`timeout_ms` of the window), even a single fitting control is refused with its id listed, since another may have been missed. The changes reported after acting are then measured from that read, not from the caller's earlier Snapshot.

The result also comes as structured content:

| field | meaning |
|---|---|
| outcome | `completed`; `dialog_opened` when a dialog that asks something came up and ended the wait early (`message` has its text and buttons); `stopped` at an element that failed; `wait_timed_out`; `refused` before anything was done, with only `message` and an empty `elements` besides |
| elements[] | one per requested element, in order: `element_id`, `sent` (`yes` / `no` / `unknown`), `confirmed`, and when known `action` and `state` |
| waits[] | `text`, `gone`, `met` |
| opened_windows[] | titles |
| new_elements[] | controls that appeared, up to 25: `element_id`, `control_type`, `name`, and when set `automation_id` and `state`; tree items of one name also have `under`, the names of the items above them |
| new_elements_not_listed | how many more appeared, when over 25 |
| message | the text of the response, without the disposition line and without the list of new controls, which is in `new_elements` |
| disposition, retry_safe | as above, from the elements' `sent` and `confirmed` |

Candidates in more than one window are listed with the window each is in, and `[covered]` where another window is over them. An item of an open drop-down list that the window behind lists as well is taken from the list. Choosing one answers `The drop-down list closed`, names the window still open and gives what the combo box now holds.

For `double_click`, the response says whether the row was selected before, and apart from that whether anything opened or changed. It also says when the row that was selected for the double-click no longer is. `delivered_unverified` with only the selection or the picture changed does not show that the double-click did anything: look at its target before sending it again.

The response also names the other controls whose state the action changed (`Other controls changed: checkbox "Manual" checked -> unchecked`), and where the window's picture changed, when nothing else did. A picture that changed does not confirm the action: a window also repaints when the focus or a selection moves.

`confirmed` is true when the state was read back, a window opened, a wait was met by text that had not been there before, a modal dialog blocked the window, or pressing a window's Close button (`automation_id="close"`) hid/closed the window. An error's text ends with the same `sent` and `confirmed` values, for clients that pass on only the text.

If a window wait times out and there is one visible, titled candidate in the target process, inspect its controls in the result. The wait is still unmet and the candidate does not become `@opened`. Double-click timing separates lookup/reveal, delivery and observation. Verify the resulting row count before considering any repeat.

### Click

| param | type | default | notes |
|---|---|---|---|
| loc | [x,y]? | null | one of loc/label required |
| label | int? | null | element id from a retained Snapshot |
| window | string? | null | the window `loc` is in, by title, `pid:<id> <title>`, or `@opened` in a Sequence; with `loc` only. It needs no Snapshot first; a point outside the window is refused |
| button | left \| right \| middle | left | middle needs `headed`; right single click posts messages in background mode |
| clicks | int | 1 | 0=hover, 1=single, 2=double, 3=triple; in background mode, single left/right and double left clicks are posted without the mouse |
| modifier | string? | null | shift / ctrl / alt / win — held down for the whole click, released even on failure; needs `headed` |

Without `headed`, the control at the point in the last Snapshot's windows is pressed through UI Automation, also when another window covers it. With `window`, the point is taken in that window instead, so one that has just opened can be clicked without a Snapshot of it. Text fields are refused: write into them with Type.

### Type

| param | type | default | notes |
|---|---|---|---|
| text | string | required | |
| loc / label | | one required without `headed` | with `headed`, leave both out to type into what has the keyboard focus (refused when another application than the last Snapshot's is in front) |
| clear | bool | false | replace the content |
| caret_position | start \| idle \| end | idle | without `headed`, start prepends and the others append |
| press_enter | bool | false | needs `headed` |
| report_text | bool | false | with background combo box selection and no Enter, report newly visible text in the same window |

Number fields with up and down buttons take and show their value like a text field. A field that is read-only or disabled is refused before anything is sent. Reading a one-line field back shows its text only: many applications check or apply it when the field is left or Enter is pressed, and the answer says so. Where the up and down buttons tell their range, it gives that too, and whether the number is outside it.

Without `headed`, the value is set and read back: `Field now holds "..."` (a long text is cut and says so), or `Input warning` when the field holds something else. Non-Win32 UIA password fields require `clear=true`, and passwords are never read back. Sliders (`RangeValuePattern`) move to the numeric value in `text`. UIA combo boxes (including XAML combo boxes and web `<select>`) pick the item matching `text` when **`clear=true`** (native Win32 fixed-list combo boxes also pick with `clear=false`), or error listing available items.

When the value makes the application open a window, such as a question before a setting applies, the answer gives its title, text and buttons with their ids. MultiEdit does the same.

Where UI Automation cannot write the field at `loc`, a click and the characters are posted instead. The first character goes alone to see where the application opens its editor. At the point, the editor gets the rest and Enter. Elsewhere, as in a grid that ignores posted clicks, the editor is closed with Escape and the call fails without overwriting that cell. After Enter, an answer that what is in the field's place cannot be read means the text may have been taken: take a Screenshot before typing it again.

With `headed`, the field is clicked and typed into, and `clear=true` tries UIA `ValuePattern::SetValue("")` first, falling back to Ctrl+A then Backspace when no writable `ValuePattern` exists. If the click does not bring the keyboard to the clicked window, as when another program's floating button lies over the field, nothing is typed and the call fails; with an id, a part of the field that is not covered is clicked instead. Text of 20+ UTF-8 bytes containing none of `\n`, `\t`, `\r` uses clipboard paste only when the clipboard has no non-text formats; otherwise it is sent per keystroke. The prior text is restored unless another application changed the clipboard. Partial paste delivery returns an error without resending; unverifiable delivery returns a warning. `\n` becomes Enter, `\t` becomes Tab.

### Scroll

| param | type | default | notes |
|---|---|---|---|
| loc / label | | one required | with `headed`, omitted = current cursor position |
| type | vertical \| horizontal | vertical | |
| direction | up \| down \| left \| right | down | must match type (mismatch returns `not_delivered`) |
| wheel_times | int | 1 | 0–100; 1 wheel ≈ 3-5 lines |
| modifier | string? | null | shift / ctrl / alt / win — e.g. ctrl+wheel to zoom; needs `headed` |

Without `headed`, the nearest container that scrolls moves through UI Automation. A drawing area without one gets the wheel as a message, and the answer says whether its picture changed and, when it did not, that `headed` is needed.

`type` is the wire name for the axis parameter; send `type`, not `scroll_type`.

### Move

| param | type | default | notes |
|---|---|---|---|
| loc / label | | one required | destination; the tool needs `headed` |
| drag | bool | false | mouse-down → move → mouse-up |
| from_loc | [x,y]? | null | drag start; drag=true only (omitted = current position) |
| duration | float? | null | 0-10 s; drag=true only |

Passing from_loc/duration with drag=false is an error.

### MultiSelect

| param | type | default | notes |
|---|---|---|---|
| locs | [[x,y],...]? | | at least one of locs/labels; may combine |
| labels | [int,...]? | | element ids |
| press_ctrl | bool | true | true = add to the selection; false = replace it |

### MultiEdit

| param | type | default | notes |
|---|---|---|---|
| locs | [[x,y,text],...]? | | at least one of locs/labels; may combine (`locs` run first, then `labels`) |
| labels | [[id,text],...]? | | |
| window | string? | | window title containing `locs` (for background input on custom-drawn surfaces without a Snapshot) |

Applies Type with clear=true to each field in order. Fields known to take no text are found before the first is written, and then nothing is written. When a later field fails, the answer says which ones were written.

Without `headed`, each field is written and read back as by Type.

With `headed`, `labels` entries validate their Snapshot target (window, process, occlusion, and UIA hit test) before clicking; every entry verifies keyboard focus on the clicked window and tries UIA `ValuePattern` clear before falling back to Ctrl+A + Backspace. Raw `locs` skip element-identity validation, so drifted coordinates can write into another control inside the window — prefer `labels` over raw `locs`.

### Sequence

Use `verify` after a step to check a fresh observation without repeating the action. Give a window and either a Snapshot-style find with exact count (optional role; `find_value: true` counts rows by what their other columns hold), a title_excludes substring, or both. Timeout defaults to 10 seconds (max 120). Runs after until. A failed check stops the batch. Read structuredContent.verifications for the result of each check and the last complete count. Delivery describes the action separately. Use a stable window selector that still matches after saving. The count is that of the named window, its dialogs and open lists: another window of the application that does not answer is named as not counted and does not fail the check.

- `{"tool":"InvokeElement","window":"pid:1234 Editor","find":"OK","verify":{"window":"pid:1234 Main","role":"treeitem","find":"Model-X","count":1}}`
- `{"tool":"Menu","window":"pid:1234 Main","path":["File","Save"],"verify":{"window":"pid:1234 Main","title_excludes":"*"}}`

Use a Menu step to follow 2–10 exact menu item names in one call, e.g. `{"tool":"Menu","window":"Editor","path":["File","Save"]}`. Each level is read after opening the previous one. A missing or ambiguous item stops the batch. A path that ends at a submenu opens it and lists its items with their ids.

| param | type | default | notes |
|---|---|---|---|
| steps | [{tool, ...params, until?, opens_window?}] | | 1–100 steps run in order |
| pause_ms | int? | 0 | wait after each step but the last, at most 10000; prefer `opens_window` / `until` |

Each step names a tool in `tool` and puts that tool's parameters beside it: `Click`, `Type`, `Scroll`, `Move`, `Shortcut`, `InvokeElement`, `Menu`, `WaitFor`, `Snapshot`, `Screenshot`, `Keys` (`{"tool": "Keys", "text": "abc
"}`: types into whatever has the keyboard focus; needs `headed`; a line break is Enter, a tab is Tab), `Settle` (`{"tool": "Settle"}`: waits until the window in front, or `window`, takes input and has not changed for 300 ms, and goes on after `ms` in any case, default 3000, at most 60000; it waits out a dialog that only shows progress, so give a larger `ms` after a button that starts long work, and it says which of the two happened), or `Pause` (`{"tool": "Pause", "ms": 200}`). Prefer `Settle` to a guessed `Pause`. `headed` is given once for the whole call. Steps run under one input lock, so no other call's input lands between them.

What a step can wait for before the next one runs:

- `opens_window: true` waits up to 3 s for a window that was not shown before the step, titled or not (an input box, drop-down or dialog it opens), visible for 120 ms in the target process. To match by title instead (including another process), supply an `until` window_open or active_window condition.
- `wait_for_cell: true` on a headed Type step with loc and press_enter waits up to 4 s for a temporary child editor, checks standard Edit text, then sends Enter once and waits up to 4 s for focus to return to the grid. Use only for grids where a click selects a cell and typing opens an editor. End each row with Screenshot and compare the rendered values before continuing. A custom editor may expose no text. On timeout inspect the row before retrying. Not needed to fill several cells with one headed Type or Keys text: its line breaks and tabs already wait for each cell.
- `until: {...WaitFor parameters}` waits for a window or text, as WaitFor does.

An InvokeElement step with `wait_for_window` binds the exact matching window to `@opened`. It takes precedence if you also pass `opens_window: true`. If that window closes, inspect the result instead of repeating the action.

The batch disposition describes delivery: it is `delivered_verified` when every step that acts was confirmed, also by what was seen after the action returned (the window that `opens_window` waited for, or a `title_excludes` text that was in the title before the step and is gone after it). Read `structuredContent.steps` for the actions that ran. Each entry has a one-based `step`, `tool` and `action_ok` (the tool returned successfully before any additional step checks). Every step that acts has its own `disposition`; InvokeElement adds `outcome` and, when requested, `window_wait.met` and `waits[].met`. Check `opened`, `until_met` and `verified` for additional conditions that ran. A matched title does not establish that the operation succeeded. Read the result dialog.

After an `opens_window` step, later steps of the same call name that window with `window: "@opened"` instead of a title (also in Menu and `verify`, and as `window_name` in WaitFor and `until`), so a window whose title is unknown or empty can be used without a Snapshot in between. It is the window opened last.

```json
{"steps": [
  {"tool": "InvokeElement", "window": "Notepad", "find": "Open", "opens_window": true},
  {"tool": "Type", "window": "@opened", "role": "edit", "text": "a.txt"},
  {"tool": "InvokeElement", "window": "@opened", "find": "OK"}
]}
```

- `find` / `role` look only in that window and popups shown since, and wait up to 3 s for a control that is not there yet. Several that fit are listed and nothing is done, as usual.
- A window that holds nothing to operate (a helper an editor puts up beside its input) is answered with the selector of the window it belongs to, the keyboard focus and a picture.
- Nothing runs when no earlier step has `opens_window`. The batch stops when the window has closed.
- `Click` takes it together with `loc`.
- A `Snapshot` of `@opened` waits up to 1.5 s for the window to answer, so no `Settle` is needed before it; when it does not, the answer says that more may be read later.
- Move and Keys take no `window`; WaitFor's `window_open` and `active_window` do not take `@opened`.

The batch stops at the first step that fails or whose wait does not hold, before a mouse or keyboard step whose window waits on a dialog (nothing is sent), and after a step that brings up a dialog nobody waited for. A window the batch waited for, or one with the same title, does not count as such a dialog.

The text lists `n. <tool> (<ms> ms): <that step's report>` per step; at a stop it says which steps were not run and ends with the reason. `Screenshot` steps attach their pictures to the answer, with their coordinate lines in the text. Coordinates are not re-read between steps: end the batch after a step that moves the layout, or end it with `Screenshot` or `Snapshot` to see the result in the same answer.

## Keyboard

### Shortcut

Needs `headed`. `shortcut: string` — keys joined by `+`, e.g. `"ctrl+c"`, `"alt+tab"`, `"win+r"`, `"ctrl+shift+esc"`, `"win"`, `"ctrl+plus"`. Aliases: windows/command→win, option→alt, plus→add, minus→subtract (use `"ctrl+plus"`, not `"ctrl++"`, since `+` separates keys), backspace, capslock, scrolllock.

## Synchronization

### Wait

`duration: int` seconds, 1-60. Always sleeps the full duration — prefer WaitFor.

### WaitFor

Control names match Snapshot whitespace. Field values and window titles keep their original spacing.

| param | type | default | notes |
|---|---|---|---|
| condition | string | required | text_exists / text_gone / active_window (in front) / window_open (in front or not) / window_closed / element_exists (a disabled one counts) / element_enabled / focused_element (aliases: text / gone / window / open / closed / element / enabled / focused) |
| text | string? | | casefold substring for text/element conditions; optional for `focused_element` (any focused element); fallback title for `active_window`/`window_open` if `window_name` is omitted |
| automation_id | string? | | for the element conditions: the whole automation id, instead of or along with `text` |
| exact | bool | false | for the window conditions: match the whole title, so that `Export` does not mean `Export - Options` |
| window_name | string? | | the title for active_window, window_open and window_closed; for the others, the window to look in, which need not be in front (default: the foreground window) |
| this_window_only | bool | false | look only in the window named by `window_name`, leaving out its dialogs and the application's other windows, e.g. to wait until the window behind a dialog takes input again |
| timeout | float | 10.0 | 0 < timeout ≤ 120 |
| interval | float | 0.1 | 0 < interval ≤ 5 (`element_exists`/`element_enabled` with `use_dom=false` use UIA notifications and back off up to 0.4 s at default) |
| use_dom | bool | false | |

Polls without screenshots; returns as soon as the condition holds. The element conditions name the window the element is in. Timeout returns an error result, which tells what was not found from what could not be read: a window that did not answer, why, in how many of the looks, and the application's other windows, such as one showing progress. A text wait in an application that puts up a dialog asking something ends early with the dialog's text and buttons.

## Apps and windows

### App

| param | type | default | notes |
|---|---|---|---|
| mode | launch \| launch_executable \| resize \| switch \| close \| minimize \| maximize \| restore | launch | |
| name | string? | | launch/switch/close (required) and resize/minimize/maximize/restore (optional, defaults to foreground window): fuzzy match on Start Menu name or window title. For absolute paths use mode=launch_executable and executable instead |
| executable | string? | | launch_executable: path to exe (expands `~` and resolves relative paths), or a program name found on the PATH |
| args | [string]? | | launch_executable only; separated argv, no shell |
| cwd | string? | | launch_executable only; expands `~` and relative paths, must be an existing dir |
| window_loc | [x,y]? | | resize |
| window_size | [w,h]? | | resize |
| snapshot | bool | false | append the window's Snapshot (with element ids) to the response |

Mixing parameters across modes is an error. `launch` resolves the name via Start Menu apps and waits up to 10 s for the window, which opens behind the user's unless `headed`. `switch` needs `headed`. `launch_executable` returns JSON `{pid, executable, args, cwd, window}`; `window` is the selector of the window that came up within 10 s, null for a command-line program.

`close` asks the window to close as its close button does and answers with one of: closed, hidden (the application keeps running), the dialog it put up (`Save the changes?` with its buttons), or still open after 1.5 s. Prefer it to `Process` kill, which loses unsaved work. `minimize`, `maximize` and `restore` leave the user's window in front, and are read back.
 A call that did nothing, such as an unknown name or a resize of a maximized window, is a tool error (`isError`).

## System

### PowerShell

| param | type | default |
|---|---|---|
| command | string | required |
| timeout | int seconds | 30 (clamped to 0–3600) |
| cwd | string? | user home |

Response is always `Response: {output}\nStatus Code: {code}`. Runs with -NoProfile and UTF-8 output. A `cwd` that is not a folder is refused before the command runs. On timeout the process tree is killed and status code 1 returned. Each output stream retains at most 1 MiB; omitted output is marked. Failed commands include both stdout and stderr.

### FileSystem

`read`, `write`, `edit`, `copy`, `move`, and `delete` reject sensitive filenames (`.env*`, `id_rsa*`, `id_dsa*`, `id_ecdsa*`, `id_ed25519*`, `credentials*`, `.git-credentials*`, `.htpasswd*`, `.npmrc`, `.netrc`, `_netrc`, `.pypirc`, `.pgpass`, `*.pem`, `*.key`, `*.pfx`, `*.p12`, `*.ppk`, including canonicalized targets) unless `WINDOWS_MCP_ALLOW_SENSITIVE_FILES=1`. Copy/move reject identical paths, hard-link aliases, and overlapping directory trees. Copies are staged before replacing an existing destination. Edit preserves BOMs and refuses invalid decoding or unmappable output characters. Recursive scans stop at 100,000 entries and report unreadable/truncated scans; content search skips sensitive, unreadable, and >10 MiB files. Matching lines are limited to 1,000 characters.

| param | type | default | notes |
|---|---|---|---|
| mode | read \| write \| edit \| copy \| move \| delete \| list \| search \| info | required | |
| path | string | required | relative paths resolve from the user's Desktop |
| destination | string? | | copy/move |
| content | string? | | write |
| old_text / new_text | string? | | edit; both required together |
| pattern | string? | | search (glob, required) / list (optional filter) |
| content_pattern | string? | | search: regex applied inside the glob-matching files |
| recursive | bool | false | delete: required for non-empty dirs; list/search: recurse into subdirectories |
| append | bool | false | write |
| overwrite | bool | false | copy/move onto existing target |
| dry_run | bool | false | delete: list what would be removed, remove nothing |
| offset / limit | int? | null | read line range; positive `offset` is 1-based, negative `offset` reads from the end (tail) |
| encoding | string | utf-8 | WHATWG label — utf-8, utf-16le, shift_jis, windows-1252 |
| show_hidden | bool | false | `list` only (`search` always traverses hidden/dot directories) |

`read` and `edit` cap at 10 MiB. `list` and `search` cap at 500 entries. A failure is a tool error (`isError`) whose text starts with `Error` ("Error: File not found: ...").

**`edit` mode** replaces one exact occurrence, which is what makes it safe to apply blind: `old_text` must match **exactly once**, or nothing is written. Zero matches report the closest line ("Error: old_text was not found in ... Closest line: 4: bravo-two"), several report the count ("matched 2 occurrences ... expected exactly one"). Prefer it over read-modify-`write` for a small change — `write` replaces the whole file, so a stale read silently discards concurrent edits.

**`content_pattern`** turns `search` into grep: `pattern` narrows by filename, `content_pattern` then matches a regex inside those files, and hits come back as `path:line: matched text`. An invalid regex is reported rather than ignored.

**`dry_run`** on delete prints the targets it would remove and removes nothing — worth a first pass whenever `recursive` is involved.

### Registry

| param | type | default | notes |
|---|---|---|---|
| mode | get \| set \| delete \| list | required | |
| path | string | required | PowerShell drive format (colon required): `HKCU:\Software\...`, `HKLM:\...`, `HKCR:\...`, `HKU:\...`, `HKCC:\...`, `HKEY_*:\...` |
| name | string? | | value name; required for `get` and `set`; `delete` without `name` removes the whole key |
| value | string? | | set |
| type | string | String | String / ExpandString / Binary / DWord / MultiString / QWord |

set creates missing keys automatically.

### Process

| param | type | default | notes |
|---|---|---|---|
| mode | list \| kill | required | |
| name | string? | | list: fuzzy filter; kill: case-insensitive exact match (may match several) |
| pid | int? | | kill: takes precedence over name |
| sort_by | memory \| cpu \| name | memory | list |
| limit | int | 20 | list |
| force | bool | false | accepted for compatibility and ignored — Windows has no graceful terminate here; `kill` always force-kills and reports `"Force killed: ..."` |

### Clipboard

`mode: get | set`, `text` required for set. Text only (CF_UNICODETEXT).

### Notification

| param | type | default | notes |
|---|---|---|---|
| mode | send \| list | send | |
| title / message | string? | | send (both required) |
| app_id | string? | Windows PowerShell's | send: Application User Model ID the toast is shown under |

`list` reads up to 50 toasts now in the notification center, newest first: time, application, text. It needs the user's permission in Windows settings, and says so when that is missing.

### Doctor

Optional `window` (title or PID selector) probes one window without returning an image. Returns environment diagnostics as JSON:

```json
{
  "checks": {
    "uia_com": true,            // UI Automation COM init succeeded
    "monitor_count": 2,
    "dxgi": true,
    "gdi": true,
    "desktop_backend": "auto",
    "desktop_capture": true,
    "window_capture": null,     // or {"ok":true,"method":"PrintWindow"}
    "powershell": "pwsh.exe",   // resolved shell, or null if neither found
    "administrator": false,     // elevated process
    "virtual_desktop_api": true
  },
  "warnings": [],
  "blockers": []
}
```

A failed backend produces a warning. Desktop capture is blocked only if the configured backend cannot capture a nonblank frame (in auto mode, both must fail). Window capture is checked separately. A `screen_region:...` result may include covering windows. A failed window probe includes an error and does not imply that other windows fail.

## Web

### Scrape

| param | type | default | notes |
|---|---|---|---|
| url | string | required | http/https only; rejects embedded credentials and private/loopback/link-local/multicast/reserved IPs |
| query | string? | null | focus for sampling summarization |
| use_dom | bool | false | read from an already-open browser tab's DOM instead of HTTP |
| use_sampling | bool | true | summarize via MCP sampling when the client supports it |

HTTP mode enforces a 5 MiB body limit, converts the page to Markdown, follows up to 5 redirects, 10 s timeout. DOM mode reads the **foreground** browser window's DOM without verifying that its open tab matches `url`, and returns informational text (not `isError`) when no browser DOM is found.
