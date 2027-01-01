//! `ServerHandler` implementation and tool router for the MCP server.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars,
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};

use serde::Deserialize;

use std::time::Duration;

use crate::background;
use crate::deadline::{self, BASE_LIMIT, Outcome, Stall};

/// How long a call runs before a dialog of the application it involves ends
/// the wait for it (see `deadline::run_watched`).
const DIALOG_GRACE: Duration = Duration::from_secs(1);

/// How long past its budget a Snapshot may run before it is treated as stuck.
const SCAN_MARGIN: Duration = Duration::from_secs(1);
use crate::delivery::{self, Disposition};
use crate::params::{BoolOrString, opt_bool};
use crate::tool_policy::{ToolCall, wait_for_observers, with_input_lock};
use crate::tools::app::{self, AppParams};
use crate::tools::caret_info::{self, CaretInfoParams};
use crate::tools::click::{self, ClickParams};
use crate::tools::clipboard::{self, ClipboardParams};
use crate::tools::cursor_position::{self, CursorPositionParams};
use crate::tools::display_inventory::{self, DisplayInventoryParams};
use crate::tools::doctor::{self, DoctorParams};
use crate::tools::filesystem::{self, FileSystemParams};
use crate::tools::invoke_element::{self, InvokeElementParams};
use crate::tools::move_mouse::{self, MoveParams};
use crate::tools::multi_edit::{self, MultiEditParams};
use crate::tools::multi_select::{self, MultiSelectParams};
use crate::tools::notification::{self, NotificationParams};
use crate::tools::process::{self, ProcessParams};
use crate::tools::record::{self, RecordParams};
use crate::tools::registry::{self, RegistryParams};
use crate::tools::scrape::{self, ScrapeParams};
use crate::tools::screenshot::{self, ScreenshotParams};
use crate::tools::scroll::{self, ScrollParams};
use crate::tools::sequence::{self, SequenceParams};
use crate::tools::shell::{self, PowerShellParams};
use crate::tools::shortcut::{self, ShortcutParams};
use crate::tools::snapshot::{self, SnapshotParams};
use crate::tools::typing::{self, TypeParams};
use crate::tools::wait::{self, WaitParams};
use crate::tools::wait_for::{self, WaitForParams};
use crate::window_search;

macro_rules! begin_tool {
    ($name:literal) => {
        match ToolCall::begin($name) {
            Ok(call) => call,
            Err(message) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(message)]));
            }
        }
    };
}

/// A tool's parameters, plus the switch that lets it use the mouse, keyboard
/// and focus.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct Headed<T> {
    #[serde(flatten)]
    params: T,
    /// Let this call move the mouse, press keys and bring windows to the front,
    /// which interrupts whoever is using the computer. Only when the user
    /// agreed to that. Defaults to false.
    headed: Option<BoolOrString>,
}

impl<T> Headed<T> {
    /// Runs `tool` with input allowed or not, one such call at a time.
    fn run<R>(self, tool: impl FnOnce(T) -> R) -> Result<R, String> {
        let headed = opt_bool(&self.headed, false)?;
        Ok(with_input_lock(|| {
            background::with_headed(headed, || {
                // Mouse and keyboard input can reach any application.
                if background::reason().is_none() {
                    wait_for_observers(None);
                }
                tool(self.params)
            })
        }))
    }
}

/// Wraps a tool's `Result<String, String>` into an MCP `CallToolResult`:
/// `Ok` becomes success content, `Err` becomes an `isError` result (an
/// expected, caller-facing failure — not a protocol-level error).
fn as_call_result(
    result: Result<String, String>,
    audit: ToolCall,
) -> Result<CallToolResult, McpError> {
    audit.finish(result.is_ok());
    match result {
        Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
        Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
    }
}

/// Answers a call abandoned past its limit with what the desktop showed: the
/// dialogs waiting for an answer, and a picture of the first.
fn timed_out(
    stall: Stall,
    disposition: Option<Disposition>,
    audit: ToolCall,
) -> Result<CallToolResult, McpError> {
    audit.finish(false);
    let text = match disposition {
        Some(disposition) => with_disposition(stall.text.clone(), disposition),
        None => stall.text.clone(),
    };
    let mut content = vec![ContentBlock::text(text)];
    if let Some(png) = stall.png {
        content.push(ContentBlock::image(BASE64.encode(png), "image/png"));
    }
    for (bytes, mime_type) in stall.pictures {
        content.push(ContentBlock::image(BASE64.encode(bytes), mime_type));
    }
    let mut result = CallToolResult::error(content);
    if let Some(disposition) = disposition {
        result.structured_content = Some(structured(&Err(stall.text), disposition));
    }
    Ok(result)
}

/// How long a call may take: [`BASE_LIMIT`] past the seconds it was asked to
/// wait.
fn limit_after(seconds: f64) -> Duration {
    BASE_LIMIT + Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::ZERO)
}

/// Runs an action tool with input allowed or not, and judges whether what it
/// sent reached the application.
fn act_tracked<T>(
    params: Headed<T>,
    tool: impl FnOnce(T) -> Result<String, String>,
) -> (Result<String, String>, Disposition) {
    params
        .run(|params| delivery::track(|| window_search::noting(|| tool(params))))
        .unwrap_or_else(|error| (Err(error), Disposition::NotDelivered))
}

/// Runs an action tool on a blocking thread and answers with its disposition.
async fn run_action<T: Send + 'static>(
    name: &'static str,
    audit: ToolCall,
    params: Headed<T>,
    limit: Duration,
    tool: fn(T) -> Result<String, String>,
) -> Result<CallToolResult, McpError> {
    let (result, disposition) =
        match deadline::run_watched(limit, Some(DIALOG_GRACE), move || act_tracked(params, tool))
            .await
        {
            Outcome::Done(done) => done,
            Outcome::Panicked(error) => (
                Err(format!("{name} tool panicked: {error}")),
                Disposition::DeliveryUncertain,
            ),
            Outcome::TimedOut(stall) => {
                return timed_out(stall, Some(Disposition::DeliveryUncertain), audit);
            }
        };
    let data = structured(&result, disposition);
    let result = match result {
        Ok(message) => Ok(with_disposition(message, disposition)),
        Err(message) => Err(with_disposition(message, disposition)),
    };
    let mut answer = as_call_result(result, audit)?;
    answer.structured_content = Some(data);
    Ok(answer)
}

/// The data an action answers with: its disposition and what it reported.
/// Clients that show `structuredContent` in place of the text would otherwise
/// see only the disposition. A report that is a JSON object gives its fields;
/// any other gives `message`.
fn structured(result: &Result<String, String>, disposition: Disposition) -> serde_json::Value {
    let message = match result {
        Ok(message) | Err(message) => message,
    };
    let mut data = match serde_json::from_str::<serde_json::Value>(message) {
        Ok(serde_json::Value::Object(object)) => object,
        _ => {
            let mut object = serde_json::Map::new();
            object.insert(
                "message".to_string(),
                serde_json::Value::from(message.as_str()),
            );
            object
        }
    };
    if let serde_json::Value::Object(fields) = disposition.data() {
        data.extend(fields);
    }
    serde_json::Value::Object(data)
}

/// Starts a tool's text with its disposition. A text that is a JSON object
/// gets it as fields instead, so that it stays JSON.
fn with_disposition(message: String, disposition: Disposition) -> String {
    if let Ok(serde_json::Value::Object(mut object)) =
        serde_json::from_str::<serde_json::Value>(&message)
    {
        if let serde_json::Value::Object(fields) = disposition.data() {
            object.extend(fields);
        }
        return serde_json::to_string_pretty(&object).unwrap_or(message);
    }
    format!("{}\n{message}", disposition.line())
}

fn text_succeeded(message: &str) -> bool {
    !message.trim_start().starts_with("Error")
}

/// MCP server exposing Windows desktop automation tools.
#[derive(Debug, Clone)]
pub struct DesktopOperationServer;

#[tool_router]
impl DesktopOperationServer {
    #[tool(
        name = "InvokeElement",
        description = "Acts on UI element ids from a retained Snapshot through UI Automation: no mouse, no keyboard, no focus, and it works on windows behind others or minimized. Prefer it over Click. action defaults to auto (press, select, toggle or expand, whichever the element offers); check, uncheck, expand and collapse do nothing when the element is already so; double_click selects a row and posts a double-click to the window under it, for lists and canvases that act only on one. Pass element_ids to act on several in order in one call (e.g. calculator buttons 8, multiply, 9, equals). Without a Snapshot, pass find (name or automation id) and/or role, with window (pid:<id> plus optional title for process targeting), to act on the one control they name; when several fit, nothing is done and their ids are listed. On a miss, a unique exact name in a standard Windows list can be scrolled into view. A delivered action still showing progress may return status=processing; check its result before continuing. The response gives the state read back, any window that opened, the text that appeared since the window was last captured, and the controls that appeared with their ids (new_elements), which can be acted on at once, so a follow-up Snapshot is rarely needed; set report_text=false to skip that read and the new_elements list. A window the action opened has its controls listed too, each with the window it belongs to. wait_for / wait_for_gone wait for a result in the same call. wait_for_window waits for a newly opened window of the same process by title substring, with wait_timeout in seconds. When it fails, elements[].sent (yes/no/unknown) says which actions reached the application: repeat only those with no. Other applications can be acted on while one call waits."
    )]
    async fn invoke_element(
        &self,
        Parameters(params): Parameters<Headed<InvokeElementParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("InvokeElement");
        // Other applications can be acted on while this one's answer is awaited.
        let waits = params.params.has_wait();
        let limit = limit_after(if waits {
            params.params.wait_timeout.unwrap_or(10.0)
        } else {
            0.0
        });
        // Only a single delivered action can be reported as pending:
        // a batch may still have unsent steps, and explicit waits can fail.
        let single = !waits && params.params.element_ids.is_none();
        // A wait the caller asked for can be for a dialog.
        let early = (!waits).then_some(DIALOG_GRACE);
        let outcome = match deadline::run_watched(limit, early, move || {
            window_search::with_notes(
                || {
                    params.run(invoke_element::act).map(|acted| {
                        acted.map_or_else(|refused| refused, invoke_element::Acted::observe)
                    })
                },
                |outcome, notes| {
                    if let Ok(outcome) = outcome {
                        outcome.message.push('\n');
                        outcome.message.push_str(notes);
                    }
                },
            )
        })
        .await
        {
            Outcome::Done(outcome) => outcome.map_err(|error| (error, Disposition::NotDelivered)),
            Outcome::Panicked(error) => Err((
                format!("InvokeElement tool panicked: {error}"),
                Disposition::DeliveryUncertain,
            )),
            Outcome::TimedOut(stall) => {
                let disposition = match stall.sent {
                    Some(deadline::Sent::Nothing) => Disposition::NotDelivered,
                    Some(deadline::Sent::Delivered) => Disposition::DeliveredUnverified,
                    Some(deadline::Sent::Unknown) | None => Disposition::DeliveryUncertain,
                };
                if single && stall.processing {
                    let message = with_disposition(stall.text, disposition);
                    let mut data = disposition.data();
                    data["status"] = serde_json::json!("processing");
                    data["message"] = serde_json::json!(message);
                    let mut result = as_call_result(Ok(message), audit)?;
                    result.structured_content = Some(data);
                    return Ok(result);
                }
                return timed_out(stall, Some(disposition), audit);
            }
        };
        match outcome {
            Ok(outcome) => {
                let disposition = outcome.disposition;
                let mut data = outcome.data;
                if let (Some(data), serde_json::Value::Object(fields)) =
                    (data.as_object_mut(), disposition.data())
                {
                    data.extend(fields);
                }
                let message = with_disposition(outcome.message, disposition);
                let mut result = as_call_result(
                    if outcome.ok {
                        Ok(message)
                    } else {
                        Err(message)
                    },
                    audit,
                )?;
                result.structured_content = Some(data);
                Ok(result)
            }
            Err((error, disposition)) => {
                let error = Err(error);
                let data = structured(&error, disposition);
                let mut result = as_call_result(
                    error.map_err(|error| with_disposition(error, disposition)),
                    audit,
                )?;
                result.structured_content = Some(data);
                Ok(result)
            }
        }
    }

    #[tool(
        name = "Wait",
        description = "Wait for a number of seconds (1-60) before returning.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn wait(
        &self,
        Parameters(WaitParams { duration }): Parameters<WaitParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Wait");
        let result = wait::wait(duration).await;
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "WaitFor",
        description = "Checks the desktop (no screenshot) until a condition is met or timeout elapses. condition: text_exists/text_gone/active_window/window_open/window_closed/element_exists/element_enabled/focused_element (aliases: text/gone/window/open/closed/element/enabled/focused). active_window waits for a window in front; window_open for one that is open, in front or not, such as a dialog opened behind the user's window; window_closed until it is gone, when a click on its OK does not prove that. text is the target to match: a part of the name, case ignored. exact=true asks for a window's whole title, so that \"Export\" is not met by \"Export - Options\". automation_id names a control by its automation id, in whole; text matches a name or value only, never an id. window_name names the window to look in (pid:<id> plus optional title is supported), which need not be in front; without it the foreground window is used. Element waits use UI Automation notifications when available and recheck periodically. timeout defaults to 10s (max 120s). interval defaults to 0.1s (max 5s). Returns an error on timeout.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn wait_for_tool(
        &self,
        Parameters(params): Parameters<WaitForParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("WaitFor");
        let limit = limit_after(params.timeout.unwrap_or(10.0));
        // Window conditions only list windows. The others read the window,
        // which an application showing a modal dialog may never answer, so a
        // dialog it brings up ends the wait with the dialog described.
        let reads_window = !matches!(
            params.condition.trim().to_lowercase().as_str(),
            "active_window" | "window" | "window_open" | "open" | "window_closed" | "closed"
        );
        let early = reads_window.then_some(DIALOG_GRACE);
        let result = match deadline::run_watched(limit, early, move || {
            window_search::noting(|| wait_for::wait_for(params))
        })
        .await
        {
            Outcome::Done(result) => result,
            Outcome::Panicked(error) => Err(format!("WaitFor tool panicked: {error}")),
            Outcome::TimedOut(stall) => return timed_out(stall, None, audit),
        };
        as_call_result(result, audit)
    }

    #[tool(
        name = "Click",
        description = "Presses the control at coordinates [x, y] or with a Snapshot id (label). Without headed=true a plain single left click goes through UI Automation, like InvokeElement: the mouse does not move and no window comes forward. Coordinates then refer to the windows in the last Snapshot, or to the one window names (in a Sequence also @opened), which needs no Snapshot and can be behind others. Where UI Automation has nothing to press and loc is given, and for a right click, the click is posted to the window at that point instead, still without the mouse; controls that read the real mouse ignore it. With headed=true it is a real mouse click, which is also what middle buttons, clicks other than 1 (0=hover only, 2=double, 3=triple) and modifier (shift/ctrl/alt/win held during the click) need. Provide either loc or label."
    )]
    async fn click(
        &self,
        Parameters(params): Parameters<Headed<ClickParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Click");
        run_action("Click", audit, params, BASE_LIMIT, click::click).await
    }

    #[tool(
        name = "CursorPosition",
        description = "Returns the current mouse cursor position in screen coordinates.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn cursor_position(
        &self,
        Parameters(CursorPositionParams {}): Parameters<CursorPositionParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("CursorPosition");
        audit.finish(true);
        Ok(CallToolResult::success(vec![ContentBlock::text(
            cursor_position::cursor_position(),
        )]))
    }

    #[tool(
        name = "CaretInfo",
        description = "Returns the caret position or up to 200 characters of selected text. Specify a window title or a Snapshot element_id, or omit both to use the focused UI Automation text element. Long caret positions are reported as lower bounds.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn caret_info(
        &self,
        Parameters(params): Parameters<CaretInfoParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("CaretInfo");
        let result = match deadline::run_watched(BASE_LIMIT, Some(DIALOG_GRACE), move || {
            caret_info::caret_info(params)
        })
        .await
        {
            Outcome::Done(result) => result,
            Outcome::Panicked(error) => Err(format!("CaretInfo tool panicked: {error}")),
            Outcome::TimedOut(stall) => return timed_out(stall, None, audit),
        };
        as_call_result(result, audit)
    }

    #[tool(
        name = "Type",
        description = "Enters text into a field by loc ([x, y]), Snapshot id (label), or find/role with an optional window. Set clear=True to replace existing text, False to append. caret_position 'start' prepends. Without headed=true the text is set through UI Automation, with no keyboard input or focus, and read back, a combo box picks the item with that text, and a slider moves to that number; a dialog the value brings up is told with its text and button ids; press_enter then posts a click and Enter to that point. Where UI Automation cannot write the field and loc is given, a click and the characters are posted to the window at that point instead (no clear). When that opens an editor somewhere else than at the point, as a grid that ignores posted clicks does, the editor is closed again and the call fails. With headed=true the field is clicked and typed into, and caret_position 'idle' (where the click lands) and 'end' then tell apart; into a grid, one text fills several cells: start at the first and put the key that moves on between entries (\"Name\\nBOOL\\n\"), each is in its cell and taken before the next is typed, so no waits are needed between them, and without a target it types into what has the keyboard focus, such as an input box an action just opened. Otherwise provide one target."
    )]
    async fn type_tool(
        &self,
        Parameters(params): Parameters<Headed<TypeParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Type");
        // Typed with the keyboard, a long text takes a while.
        let limit = limit_after(params.params.text.chars().count() as f64 * 0.1);
        run_action("Type", audit, params, limit, typing::type_text).await
    }

    #[tool(
        name = "Scroll",
        description = "Scrolls a target by loc ([x, y]), Snapshot id (label), or find/role with an optional window. Type: vertical (default) or horizontal. Direction: up/down for vertical, left/right for horizontal. wheel_times controls amount (1 is about 3 lines). Without headed=true it goes through UI Automation and reports the position reached, or where that cannot scroll (a canvas the application draws) posts the wheel to the window and tells whether its picture changed; some applications take only a real wheel, which needs headed=true. With it, the mouse wheel is turned, at the current mouse position when no target is given, optionally with modifier (shift/ctrl/alt/win) held."
    )]
    async fn scroll(
        &self,
        Parameters(params): Parameters<Headed<ScrollParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Scroll");
        run_action("Scroll", audit, params, BASE_LIMIT, scroll::scroll).await
    }

    #[tool(
        name = "Move",
        description = "Needs headed=true. Moves mouse cursor to coordinates [x, y] or passing a UI element's id (label). Set drag=True to perform a drag-and-drop operation from the current mouse position to the target coordinates, or provide from_loc=[x, y] to make the drag explicit-start and atomic in one tool call. Optional duration controls bounded intermediate movement. Default (drag=False) is a simple cursor move (hover). Provide either loc or label."
    )]
    async fn move_tool(
        &self,
        Parameters(params): Parameters<Headed<MoveParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Move");
        run_action("Move", audit, params, BASE_LIMIT, move_mouse::move_mouse).await
    }

    #[tool(
        name = "Shortcut",
        description = "Needs headed=true, except \"escape\" alone, which goes to the window of the latest Snapshot without it (closing its open menu or drop-down); look for a menu item or button to use with InvokeElement first. Executes keyboard shortcuts using key combinations separated by +. Examples: \"ctrl+c\" (copy), \"ctrl+v\" (paste), \"alt+tab\" (switch apps), \"win+r\" (Run dialog), \"win\" (Start menu), \"ctrl+shift+esc\" (Task Manager). Since + separates keys, the plus and minus keys have names: \"ctrl+plus\" zooms in."
    )]
    async fn shortcut(
        &self,
        Parameters(params): Parameters<Headed<ShortcutParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Shortcut");
        run_action("Shortcut", audit, params, BASE_LIMIT, shortcut::shortcut).await
    }

    #[tool(
        name = "Sequence",
        description = "Runs several steps in order in one call, so a run of inputs whose outcome you can predict costs one round trip instead of one per input. Each step is {\"tool\": \"<name>\", ...that tool's parameters}; tools are Click, Type, Scroll, Move, Shortcut, InvokeElement, Menu, WaitFor, Snapshot, Screenshot (its picture comes with the answer), Keys ({\"tool\": \"Keys\", \"text\": \"42\\n\"}: types into whatever has the keyboard focus, as a person keeps typing into the box that just opened; needs headed; a line break is Enter, and in a grid each entry is taken before the next is typed), Settle ({\"tool\": \"Settle\"}: waits until the window in front, or window if given, has stopped changing, at most ms, default 3000, up to 60000 to wait out a progress dialog; use it instead of guessing a Pause) and Pause ({\"tool\": \"Pause\", \"ms\": 200}). A step can wait for what the next one needs: opens_window=true waits for the window, input box or drop-down it opens in the target process, titled or not (to match by title instead, including another process, use until with window_open or active_window), and later steps name that window with window=\"@opened\", where find and role wait up to 3 s for the control, Snapshot waits until it answers, and Click takes loc; until={...WaitFor parameters} waits for a window or text. verify on a step checks window with find and count (optional role) and/or title_excludes, with timeout in seconds. Window selectors accept pid:<id> plus optional title. On headed Type steps with loc and press_enter, wait_for_cell=true waits for the grid editor to open and close. Check the row with Screenshot. headed applies to every step. It stops at the first step that fails or whose wait does not hold, and at a dialog that comes up unasked for, and reports each step's result and time; steps after it are not run. InvokeElement wait_for_window also sets @opened to the exact match. structuredContent.steps reports InvokeElement disposition separately from window_wait.met and waits[].met. Coordinates are not re-read between steps: end the batch after a step that moves the layout, or end it with Screenshot or Snapshot to see the result in the same answer."
    )]
    async fn sequence(
        &self,
        Parameters(params): Parameters<Headed<SequenceParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Sequence");
        let limit = limit_after(params.params.extra_seconds());
        // A progress dialog may be part of the change the caller waits for.
        let early = (!params.params.waits_for_ui()).then_some(DIALOG_GRACE);
        let (result, disposition, pictures, checks, steps) =
            match deadline::run_watched(limit, early, move || {
                let mut pictures = Vec::new();
                let mut checks = Vec::new();
                let mut steps = Vec::new();
                let (result, disposition) = act_tracked(params, |params| {
                    sequence::run_steps(params, &mut pictures, &mut checks, &mut steps)
                });
                (result, disposition, pictures, checks, steps)
            })
            .await
            {
                Outcome::Done(done) => done,
                Outcome::Panicked(error) => (
                    Err(format!("Sequence tool panicked: {error}")),
                    Disposition::DeliveryUncertain,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
                Outcome::TimedOut(stall) => {
                    return timed_out(stall, Some(Disposition::DeliveryUncertain), audit);
                }
            };
        let mut data = structured(&result, disposition);
        data["steps"] = serde_json::Value::Array(steps);
        if !checks.is_empty() {
            data["verifications"] = serde_json::Value::Array(checks);
        }
        let result = match result {
            Ok(message) => Ok(with_disposition(message, disposition)),
            Err(message) => Err(with_disposition(message, disposition)),
        };
        let mut answer = as_call_result(result, audit)?;
        for (bytes, mime_type) in pictures {
            answer
                .content
                .push(ContentBlock::image(BASE64.encode(bytes), mime_type));
        }
        answer.structured_content = Some(data);
        Ok(answer)
    }

    #[tool(
        name = "MultiSelect",
        description = "Selects multiple items such as files, folders, or checkboxes, adding to the selection if press_ctrl=True (default) and replacing it if False. Pass locs (list of coordinates) or labels (list of UI element ids). Goes through UI Automation unless headed=true, which clicks with the mouse."
    )]
    async fn multi_select(
        &self,
        Parameters(params): Parameters<Headed<MultiSelectParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("MultiSelect");
        run_action(
            "MultiSelect",
            audit,
            params,
            BASE_LIMIT,
            multi_select::multi_select,
        )
        .await
    }

    #[tool(
        name = "MultiEdit",
        description = "Replaces the text of multiple input fields at specified coordinates locs=[[x,y,text], ...] or using labels=[[label,text], ...]. Goes through UI Automation and reads each field back unless headed=true, which clicks and types."
    )]
    async fn multi_edit(
        &self,
        Parameters(params): Parameters<Headed<MultiEditParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("MultiEdit");
        run_action(
            "MultiEdit",
            audit,
            params,
            BASE_LIMIT,
            multi_edit::multi_edit,
        )
        .await
    }

    #[tool(
        name = "DisplayInventory",
        description = "Read active display layout and DPI metadata. Reports display index, device name, monitor/work-area bounds, resolution, orientation, primary flag, effective DPI, and scale.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn display_inventory(
        &self,
        Parameters(DisplayInventoryParams {}): Parameters<DisplayInventoryParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("DisplayInventory");
        audit.finish(true);
        Ok(CallToolResult::success(vec![ContentBlock::text(
            display_inventory::display_inventory(),
        )]))
    }

    #[tool(
        name = "Doctor",
        description = "Runs environment diagnostics for UI Automation, displays, GDI and DXGI capture, PowerShell, administrator status, and virtual desktop support. Optional window probes capture of that specific window without returning pixels. Returns checks, warnings and blockers.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn doctor(
        &self,
        Parameters(params): Parameters<DoctorParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Doctor");
        let result = tokio::task::spawn_blocking(move || doctor::diagnose(params)).await;
        audit.finish(result.is_ok());
        let message = result
            .unwrap_or_else(|error| format!(r#"{{"blockers":["Doctor tool panicked: {error}"]}}"#));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Screenshot",
        description = "Captures a fast screenshot-first desktop snapshot with cursor position, desktop/window summaries, and an image. Set format to png (default), jpeg, or webp (lossless). This path skips UI tree extraction for speed. Pass window (fuzzy title) to capture just that window, even while other windows cover it. Use Snapshot when you need interactive element ids, scrollable regions, or browser DOM extraction. Note: the returned image may be downscaled for efficiency; when it is, multiply image coordinates by the ratio of original size to displayed size to get the actual screen coordinates for mouse actions (Click, Move, etc.).",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Screenshot");
        if let Err(error) = screenshot::validate_params(&params) {
            return as_call_result(Err(error), audit);
        }
        let result = match deadline::run(BASE_LIMIT, move || {
            window_search::with_notes(
                || screenshot::screenshot(&params),
                |result, notes| {
                    if let Ok(output) = result {
                        output.text.push('\n');
                        output.text.push_str(notes);
                    }
                },
            )
        })
        .await
        {
            Outcome::Done(result) => result,
            Outcome::Panicked(error) => Err(format!("Screenshot tool panicked: {error}")),
            Outcome::TimedOut(stall) => return timed_out(stall, None, audit),
        };
        audit.finish(result.is_ok());
        match result {
            Ok(output) => Ok(CallToolResult::success(vec![
                ContentBlock::text(output.text),
                ContentBlock::image(BASE64.encode(output.image_bytes), output.mime_type),
            ])),
            Err(e) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Error capturing screenshot: {}. Please try again.",
                e.trim_end_matches('.')
            ))])),
        }
    }

    #[tool(
        name = "Record",
        description = "Records the screen, some displays (display), or one window (window, even while covered) to an animated GIF file. action=\"start\" begins recording in the background and returns at once, so run other tools (Click, Type, ...) and then call action=\"stop\" to finish and get the file path. The recording also ends by itself after max_duration seconds (default 30, max 60). fps is 1-10 (default 5). The GIF is downscaled to fit 1280x720 and does not include the mouse cursor. Only one recording runs at a time.",
        annotations(destructive_hint = false)
    )]
    async fn record(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Record");
        let result = tokio::task::spawn_blocking(move || record::record(params))
            .await
            .unwrap_or_else(|e| Err(format!("Record tool panicked: {e}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Snapshot",
        description = "Captures desktop state and a structured UI accessibility map. UI tree scanning defaults to the foreground window; use window for one fuzzy title match or pid:<id> followed by an optional title to restrict the process or scope=all for whole-desktop discovery. Element lines include generation-scoped ids for InvokeElement. The server retains up to 16 Snapshots; a newer Snapshot of the same windows takes over the older one's ids, which keep naming their controls when it found them again. use_vision=true adds an annotated screenshot of the named window when window is set and display is omitted. To keep the response small, use summary=true for counts or narrow with find (text in name or automation id) and/or role (control type). timeout_ms (range 100-30000) is a soft UIA scan budget; slow provider calls may overrun it (reported in the response); it defaults to 2000 for one window and 8000 for scope=all.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn snapshot(
        &self,
        Parameters(params): Parameters<SnapshotParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Snapshot");
        if let Err(error) = snapshot::validate_params(&params) {
            return as_call_result(Err(error), audit);
        }
        let pid_scoped = params
            .window
            .as_deref()
            .is_some_and(|name| !matches!(crate::window::pid_query(name), Ok(None)));
        let budget = Duration::from_millis(snapshot::scan_budget_ms(&params));
        // The scan budget is the caller's to spend. The scan itself stops a
        // little past it, so this limit only cuts off a scan that hangs.
        let limit = budget + SCAN_MARGIN;
        // A dialog that comes up during the scan can hold the application's
        // answers until it is answered; report it after the grace instead of
        // waiting out the scan budget.
        let early = Some(DIALOG_GRACE);
        let result = match deadline::run_watched(limit, early, move || {
            window_search::with_notes(
                || snapshot::snapshot(&params),
                |result, notes| {
                    if let Ok(output) = result {
                        output.text.push('\n');
                        output.text.push_str(notes);
                    }
                },
            )
        })
        .await
        {
            Outcome::Done(result) => result,
            Outcome::Panicked(error) => Err(format!("Snapshot tool panicked: {error}")),
            Outcome::TimedOut(stall) => return timed_out(stall, None, audit),
        };
        audit.finish(result.is_ok());
        match result {
            Ok(output) => {
                let mut content = vec![ContentBlock::text(output.text)];
                if let Some(png_bytes) = output.png_bytes {
                    content.push(ContentBlock::image(BASE64.encode(png_bytes), "image/png"));
                }
                Ok(CallToolResult::success(content))
            }
            Err(message) if pid_scoped => {
                Ok(CallToolResult::error(vec![ContentBlock::text(message)]))
            }
            Err(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "FileSystem",
        description = "Manages file system operations: 'read' (supports negative tail offsets), 'write', 'edit' (unique exact replacement), 'copy', 'move', 'delete' (supports recursive and dry_run), 'list', 'search' (glob plus optional content_pattern regex), and 'info'. Relative paths are resolved from the user's Desktop folder. Use absolute paths to access other locations."
    )]
    async fn file_system(
        &self,
        Parameters(params): Parameters<FileSystemParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("FileSystem");
        let message = match tokio::task::spawn_blocking(move || filesystem::file_system(params))
            .await
        {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("FileSystem tool panicked: {error}")), audit);
            }
        };
        let result = if text_succeeded(&message) {
            Ok(message)
        } else {
            Err(message)
        };
        as_call_result(result, audit)
    }

    #[tool(
        name = "Registry",
        description = "Read and write the Windows Registry. Keywords: regedit, registry key, HKEY, HKCU, HKLM, Windows settings, registry value. Use mode=\"get\" to read a value, mode=\"set\" to create/update a value, mode=\"delete\" to remove a value or key, mode=\"list\" to list values and sub-keys under a path. Paths use PowerShell format (e.g. \"HKCU:\\Software\\MyApp\", \"HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\")."
    )]
    async fn registry(
        &self,
        Parameters(params): Parameters<RegistryParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Registry");
        let message = match tokio::task::spawn_blocking(move || registry::registry(params)).await {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("Registry tool panicked: {error}")), audit);
            }
        };
        audit.finish(text_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Scrape",
        description = "Fetch/scrape web page content from a URL. Keywords: scrape, fetch, browse, web, URL, extract, download, read webpage. Performs a lightweight HTTP request to the URL and returns the page content converted to Markdown.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn scrape(
        &self,
        Parameters(params): Parameters<ScrapeParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Scrape");
        let result = scrape::scrape(params, Some(&context.peer)).await;
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "PowerShell",
        description = "Shell/command execution. A comprehensive system tool for executing any PowerShell commands: navigate the file system, manage files and processes, and execute system-level operations."
    )]
    async fn power_shell(
        &self,
        Parameters(PowerShellParams {
            command,
            timeout,
            cwd,
        }): Parameters<PowerShellParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("PowerShell");
        let message = tokio::task::spawn_blocking(move || {
            shell::powershell(&command, timeout, cwd.as_deref())
        })
        .await
        .unwrap_or_else(|e| format!("Response: Command execution failed: {e}\nStatus Code: 1"));
        audit.finish(shell::response_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "App",
        description = "Open/start/launch applications and manage windows. Modes: 'launch' (opens an application by Start Menu name and waits for its window), 'launch_executable' (launches one executable, by path or by a name on the PATH, with separated argv and optional cwd, and waits for its window), 'resize' (adjusts a named or active window; a minimized one is restored first without coming to the front, which is how to read it, since a minimized window exposes almost nothing), 'close' (asks the named window to close as its close button does, and answers with the dialog when it asks whether to save; use it rather than Process kill, which loses unsaved work), 'minimize', 'maximize' and 'restore' (a named or active window, without bringing it to the front), and 'switch' (brings a specific window into focus; needs headed=true, and is not needed for the other tools, which work on windows in the background). A launched window opens behind the user's unless headed=true. Set snapshot=true to get the window's Snapshot, element ids included, in the same response instead of calling Snapshot next."
    )]
    async fn app(
        &self,
        Parameters(params): Parameters<Headed<AppParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("App");
        let limit = if matches!(
            params.params.mode,
            app::AppMode::Launch | app::AppMode::LaunchExecutable
        ) {
            BASE_LIMIT + app::LAUNCH_WAIT
        } else {
            BASE_LIMIT
        };
        run_action("App", audit, params, limit, app::app).await
    }

    #[tool(
        name = "Clipboard",
        description = "Copy/paste clipboard operations. Keywords: copy, paste, cut, clipboard, text transfer. Use mode=\"get\" to read current clipboard content, mode=\"set\" to set clipboard text."
    )]
    async fn clipboard(
        &self,
        Parameters(ClipboardParams { mode, text }): Parameters<ClipboardParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Clipboard");
        let message = match tokio::task::spawn_blocking(move || {
            with_input_lock(|| clipboard::clipboard(mode, text))
        })
        .await
        {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("Clipboard tool panicked: {error}")), audit);
            }
        };
        audit.finish(text_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Notification",
        description = "Windows toast notifications. mode=\"send\" (default) shows one with title and message; mode=\"list\" reads the ones now in the notification center: time, application, text."
    )]
    async fn notification(
        &self,
        Parameters(params): Parameters<NotificationParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Notification");
        let result =
            match tokio::task::spawn_blocking(move || notification::notification(params)).await {
                Ok(result) => result,
                Err(error) => Err(format!("Notification tool panicked: {error}")),
            };
        as_call_result(result, audit)
    }

    #[tool(
        name = "Process",
        description = "List and kill running processes. Use mode=\"list\" to list running processes with filtering and sorting options. Use mode=\"kill\" to terminate processes by PID or name."
    )]
    async fn process(
        &self,
        Parameters(params): Parameters<ProcessParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Process");
        let result = tokio::task::spawn_blocking(move || process::process(params))
            .await
            .unwrap_or_else(|e| Err(format!("Process tool panicked: {e}")));
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }
}

#[tool_handler]
impl ServerHandler for DesktopOperationServer {
    fn get_info(&self) -> rmcp::model::ServerInfo {
        rmcp::model::ServerInfo::new(rmcp::model::ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new("desktop-operation", env!("DESKTOP_OPERATION_VERSION")))
            .with_instructions("Windows desktop automation MCP server. It works in the background: tools act through \
                    UI Automation, without moving the mouse, pressing keys or taking focus from the \
                    person at the computer. Work like this: Snapshot with window=<title> (summary, \
                    find or role keep it short), then InvokeElement or Type with the ids it lists, \
                    with wait_for when a result takes time. Windows need not be in front. Pass \
                    headed=true only for what has no such route, and only when the user agreed to \
                    it. When an error says the action may have taken effect, look before repeating.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_identifies_the_running_build() {
        let info = DesktopOperationServer.get_info();
        assert_eq!(info.server_info.name, "desktop-operation");
        assert_eq!(info.server_info.version, env!("DESKTOP_OPERATION_VERSION"));
        assert!(info.server_info.version.contains('+'));
        assert!(info.capabilities.tools.is_some());
        assert!(info.instructions.unwrap().contains("Snapshot"));
    }

    #[test]
    fn an_action_answers_with_its_report_as_data() {
        let text = structured(
            &Ok("Typed \"x\".".to_string()),
            Disposition::DeliveredVerified,
        );
        assert_eq!(
            text,
            json!({"message": "Typed \"x\".", "disposition": "delivered_verified", "retry_safe": false})
        );
        let error = structured(
            &Err("No such window".to_string()),
            Disposition::NotDelivered,
        );
        assert_eq!(error["message"], json!("No such window"));
        assert_eq!(error["retry_safe"], json!(true));
    }

    #[test]
    fn a_json_report_gives_its_fields() {
        let data = structured(
            &Ok(r#"{"outcome": "completed"}"#.to_string()),
            Disposition::DeliveredUnverified,
        );
        assert_eq!(
            data,
            json!({"outcome": "completed", "disposition": "delivered_unverified", "retry_safe": false})
        );
    }
}
