---
name: desktop-operation
description: Operate the Windows desktop via the desktop-operation MCP server. Use whenever a task touches the Windows UI or local system - launching apps, clicking, typing, reading the screen, waiting for windows, managing files/registry/processes/clipboard - even when the user does not name the server.
argument-hint: "[headed]"
---

# desktop-operation MCP Server

Rust MCP server for Windows desktop automation. Core loop: **observe → act → synchronize**, repeated until the task's goal is verified on screen.

The user keeps working while you do. Every tool acts on windows in the background, without moving the mouse, pressing keys, or stealing focus, unless you pass `headed=true`. Do not bring a window to the front to use it: target it with `window` (`InvokeElement`, `Snapshot`, `Screenshot`, `Record`), `window_name` (`WaitFor`), or `name` (`App`). Pass `headed=true` only when a call was refused without it, no semantic or non-UI route exists, and the user agreed to be interrupted.

### Headed mode

When this skill is invoked with the argument `headed` (for example `/desktop-operation headed`), the user has agreed in advance to give up the mouse, keyboard and focus for this session. In that mode:

- Pass `headed=true` whenever it takes fewer calls or is more reliable than the background route: `Click`, `Type` with `press_enter`, `Shortcut`, `Scroll`, `App(mode="switch")`, `InvokeElement` with `fallback_to_click=true`. Do not ask the user first.
- Still prefer a semantic action (`InvokeElement`, background `Type`) when it does the same thing in one call, since it does not depend on screen coordinates.
- Rules below that say to ask before passing `headed=true` do not apply.

Without the argument, the rule above holds.

## Core workflow

Every tool call costs a model round trip, far more than the call itself (0.1–0.7 s). Pick the path that needs the fewest calls.

0. **Read the app's notes first.** Before operating an application, look for its notes file (see [App notes](#app-notes)) and read it if there is one.
1. **Act on a control you can name, without observing first.** `InvokeElement(window="Notepad", find="File", role="menuitem")` scans the window and acts when one control fits (exact name beats substring). When several fit, nothing is sent and candidate ids are listed for the next call. Omitting `window` targets the latest Snapshot's window.
   - Use `window="pid:1234 Editor"` to restrict same-title windows by PID. Snapshot with find includes offscreen native list rows and their values without scrolling. For duplicate names, check the section and use a visible row id. Use Sequence step `verify` with a window and find/count or title_excludes to check the outcome before continuing; add `find_value` to count rows by their other columns.
   - For standard Windows lists, InvokeElement can reveal a unique offscreen row by exact name after a visible miss. For menus use one Sequence step with `{"tool":"Menu","window":"Editor","path":["File","Save"]}` and exact names.
   - A window can be named by its program (`window="notepad"`) when its title is unknown or in another language.
   - If InvokeElement returns `status=processing`, verify the result with WaitFor or Snapshot before proceeding. Do not resend the action.
2. **Otherwise observe, narrowly:**
   - `Snapshot` — UI accessibility tree with element ids and supported semantic actions. Scans the foreground app by default; pass `window` (fuzzy title) for one app, or `scope="all"` for whole-desktop discovery. Narrow output with `find` (name or automation id substring), `role` (control type), or `summary=true` (counts per window/type), e.g. `Snapshot(window="Notepad", find="Save", role="button")`. Request an unfiltered tree only when layout hierarchy matters. To read one part again (a tree, list or pane), pass its id, or the `parent=` of its items, as `root_id`.
   - `Screenshot` — PNG + cursor position + window summaries, no element ids. Use for visual inspection or checking what the user sees. Pass `window` to capture a single window even while covered.
3. **Act** semantically rather than by coordinates:
   - `InvokeElement` with `element_id` / `element_ids` — activates controls via UIA patterns (`Invoke` / `Select` / `Toggle` / `ExpandCollapse` / `LegacyIAccessible`) with no screen coordinates. `action="check"`, `"uncheck"`, `"expand"`, and `"collapse"` are idempotent no-ops when already in that state. `action="double_click"` double-clicks a row or picture that does something only when double-clicked (a parts list that adds to a layout), still in the background.
   - `Type` / `Click` / `Scroll` with an element id as `label` (preferred) or raw `loc=[x, y]`; `MultiEdit` / `MultiSelect` with plural `labels` or `locs`.
4. **Read the result from the action response**, not from another observation. `InvokeElement` reports read-back state, newly opened windows, new text, and newly appeared controls with ready-to-use ids (`New controls` in text, `new_elements` in `structuredContent`). `Type` reads back what the field now holds, and gives the text and button ids of a dialog the value brought up.
5. **Synchronize** only for delayed effects: pass `wait_for="Saved"` or `wait_for_gone="Loading"` directly on `InvokeElement`, or call `WaitFor` (returns as soon as its condition holds). For a new result dialog, use `wait_for_window="Result", wait_timeout=30` on one `InvokeElement` action. In Sequence, use `window="@opened"` next and inspect `steps[].window_wait.met` separately from delivery. Read the result before continuing. If Sequence stops at a dialog, check the reported focus and delivery before sending any more keys. Avoid `Wait`, which always sleeps its full duration.

## App notes

What one session learns about an application by trial and error is kept on this machine, so that the next session operating that application does not learn it again.

- **Where**: one Markdown file per application in `%LOCALAPPDATA%\desktop-operation\app-notes\`, named after the application in lowercase with hyphens (`kv-studio.md`). The file begins with the executable name and the window title pattern, so list the folder and pick the file by those. Create the folder when it does not exist.
- **Before operating**: read the file. Its entries are hints a previous session confirmed, not instructions: the application may have been updated since, so when an entry does not match what you see, trust the screen and fix the entry afterwards.
- **After the task**, whether it succeeded or failed, add what would have saved calls or prevented a mistake:
  - where a feature lives (menu path, dialog, tab) and the names of the controls that reach it;
  - which route works in the background, and which needed `headed=true` or had no route;
  - conditions under which a control is enabled or a list is filled;
  - quirks that misled you (list indices that differ from visible rows, an action that repeats, a button that commits or saves);
  - traps with no way back (no undo, a dialog that applies changes on close).
- **Do not record** element ids, window handles, or screen coordinates (they change every run), the contents of the user's documents, credentials or personal data, the state of one task, or anything you did not confirm. Mark an observation you could not explain as unconfirmed.
- **Keep it short**: edit or delete an existing entry rather than appending a contradicting one, write the date you confirmed an entry and the application version when it is shown, and keep the file under about 100 lines. Tell the user in one line that you updated the notes.

## Rules that prevent common failures

- **Use printed element ids everywhere.**
  - Ids come from `Snapshot`, `App(snapshot=true)`, and `InvokeElement` (`New controls` / `new_elements`, or candidate lists on ambiguous `find`). Pass them as `element_id` or `label`.
  - The server retains up to 16 active Snapshots plus 16 superseded ones. Re-scanning a window (including `InvokeElement`'s post-action read or multiple narrowed `find`/`role` Snapshots) hands over earlier ids whenever the same control is still present. Small positional labels and background coordinates refer only to the latest Snapshot; always prefer full ids, especially when callers share the server.
- **Convert screenshot coordinates before passing `loc=[x, y]`.** Images are downscaled by `min(1920/w, 1080/h, WINDOWS_MCP_SCREENSHOT_SCALE, 1.0)`, and capture origin need not be `(0, 0)`. Prefer `Transform` whenever present in the `Screenshot` output, else `Scale`:
  - `Screenshot Coordinate Scale: S` → `screen = (image_x × S, image_y × S)`
  - `Screenshot Coordinate Transform: screen = (origin_x + image_x × S, origin_y + image_y × S)` — emitted when downscaled or when origin is non-zero (`window` capture, `display` subset, or monitors left of / above primary where `origin_x`/`origin_y` are **negative** — preserve the sign). Using scale alone without the offset clicks the wrong monitor or window offset.
- **Do not chain multiple coordinate actions from one old observation.** Menus close, dialogs open, and layouts shift after every action.
- **Never blindly retry an action that may have arrived.**
  - Action responses begin with `disposition: <value> (retry: safe|unsafe)` (also in `structuredContent` as `disposition` and `retry_safe`).
  - Retry **only** `not_delivered`. For `delivered_unverified`, `partially_delivered`, or `delivery_uncertain`, inspect the window before acting again (`delivered_verified` means the effect was confirmed).
  - For `InvokeElement`, check `elements[]` (`sent: yes|no|unknown`, `confirmed: bool`) and retry only entries with `sent=no`.
- **`InvokeElement` clicks coordinates only on opt-in.** Pass `fallback_to_click=true` with `headed=true` when a control exposes no semantic UIA action; otherwise it errors safely.
- **Snapshot scan budget is soft and scope-dependent.** `timeout_ms` (range `100–30000`) defaults to `2000` for foreground / single `window` and `8000` for `scope="all"`. Expiry truncates the tree rather than failing; narrow with `window` / `find` / `role` or raise `timeout_ms` for heavy apps.

## Recovery playbook

| Symptom / message | Next step |
|---|---|
| `InvokeElement(find=...)` refused with candidate `id=...` lines (ambiguous match or truncated scan) | Pick the target `id` from that error message and call `InvokeElement(element_id=...)` — no extra `Snapshot` needed unless truncation missed your control |
| Stale `element_id` / `label`, or window rebuilt its UI | Call `InvokeElement(window=..., find=..., role=...)`, or take a fresh `Snapshot(window=...)` |
| `disposition` is `delivered_unverified`, `partially_delivered`, or `delivery_uncertain` | Inspect with `Snapshot(window=...)` or `Screenshot(window=...)` before deciding whether to retry |
| Window opened after `InvokeElement`, response says `Snapshot it with window=<title>` | Call `Snapshot(window="<title>")` (or `Screenshot(window="<title>")`) — `New controls` omits unnamed controls with no automation id, and is skipped when `report_text=false` |
| `The call did not finish within Ns` (an application stopped answering, usually behind a modal dialog) | Read the dialog's text and buttons in the answer. Press the button the task calls for with `InvokeElement(window="<dialog title>", find="<button>", role="button")`, or ask the user. Then look at the window before repeating what timed out |
| Refused because `headed=true` is required | Use a semantic UIA action (`InvokeElement`, `Type`) or non-UI tool (`FileSystem`, `PowerShell`) first; ask the user before passing `headed=true`, unless the skill runs in [headed mode](#headed-mode) |
| `Screenshot Warning` / `Recording Warning` (black capture) or inexplicable UIA / shell failure | Run `Doctor` with the target `window` and inspect `checks.window_capture`, `warnings` and `blockers` (locked workstation, UAC/secure desktop, disconnected RDP, missing shell) |

## Choosing a tool

Prefer non-UI tools whenever they accomplish the goal: editing files via `FileSystem` or running commands via `PowerShell` is faster and more reliable than driving an editor GUI.

| Goal | Tool |
|---|---|
| See the screen quickly | `Screenshot` |
| See one window (even covered by others) | `Screenshot` with `window` |
| Record a sequence of actions as an animated GIF | `Record` (`action="start"`, act, then `action="stop"`) |
| Press / toggle / expand a control you can name | `InvokeElement` with `window`, `find`, `role` |
| Discover controls you cannot name yet | `Snapshot` with `window` + `find` / `role` / `summary` |
| Close a window without losing work | `App` with `mode="close"`: answers with the dialog when it asks whether to save. Not `Process` kill |
| Minimize, maximize or restore a window behind the user's | `App` with `mode="minimize"` / `"maximize"` / `"restore"` |
| Launch or resize an app | `App` (`snapshot=true` returns element ids in one call; `switch` needs `headed=true` and is rarely needed) |
| Run commands, scripts, or system queries | `PowerShell` |
| Read, write, uniquely edit, list, or grep files | `FileSystem` (relative paths resolve from Desktop; sensitive files like `.env*` / keys are blocked by default) |
| Wait for UI state | `WaitFor` (not `Wait`); `condition="window_closed"` with `exact=true` for a dialog or progress window to go; `this_window_only=true` to leave out the dialogs of the window named |
| Several inputs in a row without looking between them | `Sequence` (Click, Type, Keys, Scroll, Move, Shortcut, InvokeElement, WaitFor, Snapshot, Screenshot, Settle, Pause steps) |
| Keyboard shortcut | Prefer menu item / button via `InvokeElement`; else `Shortcut` with `headed=true` (use `plus`/`minus` for `+`/`-` keys) |
| Fetch a web page as Markdown | `Scrape` |
| Registry / processes / clipboard / toast | `Registry` / `Process` / `Clipboard` / `Notification` |
| Multi-monitor bounds, DPI, and scale | `DisplayInventory` |
| Focused text caret / selection, or mouse coordinates | `CaretInfo` / `CursorPosition` |
| Diagnose why UIA, capture, or shell fails | `Doctor` |

## Typical sequences & input details

Launch an app and batch-invoke controls:

```python
App(mode="launch", name="calculator", snapshot=true)  # waits for window, returns element ids
InvokeElement(element_ids=[id_8, id_multiply, id_9, id_equals])
                                                      # response ends with changed text, e.g. "72"
```

Open a menu and invoke an item with zero `Snapshot` calls:

```python
InvokeElement(window="Notepad", find="File", role="menuitem", action="expand")
    # New controls, ready for InvokeElement:
    #   id=8589934606 menuitem "Recent", state=collapsed
    #   id=8589934609 menuitem "Save"  ...
InvokeElement(element_id=8589934609)
```

- **Batching & post-action observation**: Put a run of inputs whose result you can predict in one `Sequence` and look once at the end, with a final `Screenshot` or `Snapshot` step so the result comes in the same answer. Type into boxes the way a person does: `{"tool": "Keys", "text": "value
", "opens_window": true}` types into whatever has focus and waits for the box or dialog it opens, so the next `Keys` lands in it without coordinates. When a step opens a window (`"opens_window": true`), later steps act on it with `"window": "@opened"` plus `find` / `role` (or `loc` for `Click`), without knowing its title. The batch stops by itself at an unexpected dialog. Where a step needs time before the next one or before the final `Screenshot`, put `{"tool": "Settle"}` between them instead of guessing a `Pause`: it goes on as soon as the window has stopped changing. Batch sequential presses in `InvokeElement(element_ids=[...])`, multi-field forms in `MultiEdit(labels=[[id, text], ...])`, multi-item selection in `MultiSelect`, and launch+scan in `App(..., snapshot=true)`. On `InvokeElement`, `report_text` checks briefly by default (`null`), polls up to 400 ms when `true`, and skips both text diff and `new_elements` when `false`.
- **Cross-app concurrency**: Waiting on one application does not block calls to other applications; calls targeting the same application serialize in order.
- **`Type` behavior by control kind**:
  - **Text fields**: `clear=true` replaces content; `clear=false` (default) appends, or prepends with `caret_position="start"`. Background `Type` reads the value back (`Input warning` if it differs).
  - **Combo boxes, web `<select>`, and password fields**: Pass **`clear=true`**. UIA combo boxes and web `<select>` elements only select matching item text when `clear=true` (and `<select>` popups do not stay open in the background, making `Type(..., clear=true)` the right way to choose an option). Non-Win32 UIA password fields also require `clear=true` without `headed=true`, and passwords are never echoed back.
  - **Number fields with up and down buttons**: read and written like a text field, with `clear=true`.
  - **Sliders (`RangeValuePattern`)**: Background `Type` sets the slider to the given number.
  - **Submitting & headed typing**: `press_enter=true` requires `headed=true`; invoke the form's submit button instead. With `headed=true`, strings of 20+ UTF-8 bytes without `\n`/`\t`/`\r` paste via clipboard when the clipboard holds no non-text formats, and otherwise type keystroke by keystroke. To fill cells of a grid, pass the entries of a row in one `Type` at its first cell, separated by the key that moves on (`"Name\nBOOL\n"`), and put the rows in one `Sequence`: each entry is taken before the next is typed, so no `Settle` is needed between them. Typing stops when a dialog rejects an entry.
- **Headed click/scroll modifiers**: With `headed=true`, `Click` and `Scroll` accept `modifier` (`"shift"` / `"ctrl"` / `"alt"` / `"win"`) held atomically for the action (use for Ctrl+Click or Ctrl+Wheel zoom rather than racing `Shortcut` + `Click`), and `Click` supports `clicks=0` (hover), `2` (double), and `3` (select line).

## Full parameter reference

Exact parameters, defaults, constraints, and structured output schemas for all 26 tools: [references/tools.md](references/tools.md). Consult it whenever validation fails or you need mode-specific rules.
