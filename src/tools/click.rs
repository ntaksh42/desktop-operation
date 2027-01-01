//! `Click` tool: mouse clicks at coordinates or a UI element label.

use rmcp::schemars;
use serde::Deserialize;

use crate::input_sim::{self, MouseButton};
use crate::params::ListOrString;
use crate::semantic::{self, ElementAction, PointTarget};
use crate::tools::support::{
    bring_forward, brought_note, describe_node, resolve_node_required, resolve_point_required,
};

#[derive(Debug, Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClickButton {
    Left,
    Right,
    Middle,
}

impl ClickButton {
    fn as_mouse_button(self) -> MouseButton {
        match self {
            ClickButton::Left => MouseButton::Left,
            ClickButton::Right => MouseButton::Right,
            ClickButton::Middle => MouseButton::Middle,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ClickButton::Left => "left",
            ClickButton::Right => "right",
            ClickButton::Middle => "middle",
        }
    }
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ClickParams {
    /// Target coordinates `[x, y]`. Provide either `loc` or `label`.
    pub loc: Option<ListOrString<i32>>,
    /// UI element id from a retained Snapshot. Provide either
    /// `loc` or `label`.
    pub label: Option<i64>,
    /// The window `loc` is in: its title, `pid:<id> <title>`, or in a Sequence
    /// `@opened` for the one an earlier step opened. It needs no Snapshot
    /// first and can be behind others; a point outside it is refused. Without
    /// it, `loc` is taken in the window of the latest Snapshot.
    pub window: Option<String>,
    /// Mouse button to use. Defaults to `left`.
    pub button: Option<ClickButton>,
    /// Number of clicks: 0 = hover only, 1 = single, 2 = double, 3 = triple.
    /// Defaults to 1. In background mode, plain single left/right clicks and
    /// double left clicks are posted without moving the mouse.
    pub clicks: Option<i64>,
    /// Optional keyboard modifier held atomically during the click.
    pub modifier: Option<String>,
}

/// The window `name` names, or the one `@opened` does.
pub(crate) fn window_named(name: &str) -> Result<isize, String> {
    let windows = crate::window::list_snapshot_windows();
    crate::window_search::find(name, &windows)
        .map(|window| window.handle)
        .map_err(|error| format!("{}. {}", error.trim_end_matches('.'), semantic::NOT_SENT))
}

/// Resolves the window `name` and refuses points outside its bounds.
pub(crate) fn window_containing(name: &str, x: i32, y: i32) -> Result<isize, String> {
    let refuse = |error: String| format!("{error}. {}", semantic::NOT_SENT);
    let handle = window_named(name)?;
    let (left, top, width, height) = crate::window::get_window_rect(handle)
        .ok_or_else(|| refuse(format!("The window {name:?} is gone")))?;
    if !(left..left + width).contains(&x) || !(top..top + height).contains(&y) {
        return Err(refuse(format!(
            "({x},{y}) is outside the window {:?}, which is at ({left},{top})-({},{})",
            crate::window::shown_name(handle),
            left + width,
            top + height
        )));
    }
    Ok(handle)
}

/// Returns the explicitly named window containing `(x, y)`, or the window of
/// the latest Snapshot when it contains `(x, y)`.
pub(crate) fn window_for_point(
    name: Option<&str>,
    x: i32,
    y: i32,
) -> Result<Option<isize>, String> {
    if let Some(name) = name {
        return window_containing(name, x, y).map(Some);
    }
    let Some(latest) = crate::state::latest_target() else {
        return Ok(None);
    };
    let Some((left, top, width, height)) = crate::window::get_window_rect(latest) else {
        return Ok(None);
    };
    if (left..left + width).contains(&x) && (top..top + height).contains(&y) {
        Ok(Some(latest))
    } else {
        Ok(None)
    }
}

/// The window `params` names, once `loc` is known to be in it.
fn named_window(params: &ClickParams) -> Result<Option<isize>, String> {
    let Some(name) = &params.window else {
        return Ok(None);
    };
    let refuse = |error: String| format!("{error}. {}", semantic::NOT_SENT);
    if params.loc.is_none() || params.label.is_some() {
        return Err(refuse(
            "window says which window loc is in; pass it with loc alone".to_string(),
        ));
    }
    let (x, y) = resolve_point_required(params.loc.clone(), None)?;
    window_containing(name, x, y).map(Some)
}

/// Performs `clicks` clicks with `button` at the resolved location.
pub fn click(params: ClickParams) -> Result<String, String> {
    let button = params.button.unwrap_or(ClickButton::Left);
    let clicks = params.clicks.unwrap_or(1);
    if !(0..=3).contains(&clicks) {
        return Err("clicks must be 0 (hover), 1 (single), 2 (double), or 3 (triple).".to_string());
    }
    let window = named_window(&params)?;
    if crate::background::reason().is_some() {
        let allowed_double = clicks == 2 && button == ClickButton::Left;
        if button == ClickButton::Middle
            || (clicks != 1 && !allowed_double)
            || params.modifier.is_some()
        {
            crate::background::ensure_input_allowed(
                "Click other than a plain single left/right click or double left click",
            )?;
        }
        if allowed_double {
            let point = resolve_point_required(params.loc, params.label)?;
            return posted_double_click(point, window);
        }
        let has_loc = params.loc.is_some();
        if button == ClickButton::Left {
            let meant = match window {
                Some(window) => {
                    let (x, y) = resolve_point_required(params.loc.clone(), None)?;
                    semantic::node_in_window_at(x, y, window, PointTarget::Action)
                }
                None => {
                    resolve_node_required(params.loc.clone(), params.label, PointTarget::Action)
                }
            };
            let pressed = meant.and_then(|node| {
                semantic::perform(&node, ElementAction::Auto).map(|done| (node, done))
            });
            match pressed {
                Ok((node, performed)) => {
                    crate::delivery::performed(&performed);
                    let provider = if node.ia2_target.is_some() {
                        "IAccessible2"
                    } else {
                        "UI Automation"
                    };
                    return Ok(format!(
                        "Pressed {} through {provider} ({}).{}",
                        describe_node(&node),
                        performed.action,
                        performed.describe()
                    ));
                }
                // Only where UI Automation had no way to press: an error that
                // may have reached the application, or that refuses on
                // purpose (a text field, a disabled control), stands.
                Err(error) if !has_loc || !semantic::has_no_uia_route(&error) => {
                    return Err(error);
                }
                Err(_) => {}
            }
        }
        let point = resolve_point_required(params.loc, params.label)?;
        return posted_click(point, window, button);
    }
    // A hover needs no window in front.
    let brought = if clicks == 0 {
        None
    } else if let Some(window) = window {
        let (x, y) = resolve_point_required(params.loc.clone(), None)?;
        let brought = crate::window::bring_forward_for_click(x, y, Some(window));
        if crate::window::root_window_at(x, y) != Some(window) {
            return Err(format!(
                "Another window covers ({x},{y}) of {:?}. {}",
                crate::window::shown_name(window),
                semantic::NOT_SENT
            ));
        }
        brought
    } else {
        bring_forward(params.loc.as_ref(), params.label)?
    };
    let (x, y) = resolve_point_required(params.loc, params.label)?;

    // Tell the human the desktop is being driven; concurrent manual input
    // steals focus and breaks the capture path.
    let _overlay = crate::overlay::InputOverlay::show();
    if clicks > 0 {
        input_sim::separate_from_last_click(x, y);
    }
    let _modifier = input_sim::ModifierGuard::press(params.modifier.as_deref())?;

    if clicks == 0 {
        input_sim::set_cursor_pos(x, y)?;
    } else if button == ClickButton::Left && clicks >= 2 {
        let dbl_wait =
            std::time::Duration::from_millis((input_sim::get_double_click_time_ms() / 2) as u64);
        for i in 0..clicks {
            let wait_after = if i < clicks - 1 {
                dbl_wait
            } else {
                input_sim::input_settle_delay()
            };
            input_sim::click_once(x, y, button.as_mouse_button(), wait_after)?;
        }
    } else {
        for _ in 0..clicks {
            input_sim::click_once(
                x,
                y,
                button.as_mouse_button(),
                input_sim::input_settle_delay(),
            )?;
        }
    }

    let clicks_word = match clicks {
        0 => "Hover",
        1 => "Single",
        2 => "Double",
        3 => "Triple",
        _ => unreachable!("click count validated above"),
    };
    let front = brought_note(brought);
    Ok(format!(
        "{clicks_word} {} clicked at ({x},{y}).{front}",
        button.label()
    ))
}

/// Background-mode click on a point UI Automation offers nothing to press at,
/// such as a cell of a grid drawn by the application: posted to the window
/// under it, or to `window` when one was named, without the mouse.
fn posted_click(
    (x, y): (i32, i32),
    window: Option<isize>,
    button: ClickButton,
) -> Result<String, String> {
    use crate::native::PostedButton;
    let posted = match button {
        ClickButton::Left => PostedButton::Left,
        ClickButton::Right => PostedButton::Right,
        ClickButton::Middle => unreachable!("refused above in background mode"),
    };
    let host = window
        .or_else(|| crate::native::host_at(x, y))
        .ok_or_else(|| format!("No window is at ({x},{y}). {}", semantic::NOT_SENT))?;
    crate::badge::set_target(host);
    crate::delivery::attempt_instead();
    let (confirmed, observation) =
        super::invoke_element::observe_posted_click(host, (x, y), || {
            crate::native::post_click(host, x, y, posted).map(|_| ())
        })?;
    crate::delivery::observed(confirmed);
    Ok(format!(
        "Single {} click posted at ({x},{y}) to the window there, without the mouse \
         (background mode).{observation}{}",
        button.label(),
        if confirmed {
            ""
        } else {
            " Look before repeating it."
        }
    ))
}

/// Background-mode double-click at a point: posted with `WM_LBUTTONDBLCLK`
/// and `WM_LBUTTONUP` without moving the mouse or bringing the window forward.
fn posted_double_click((x, y): (i32, i32), window: Option<isize>) -> Result<String, String> {
    let host = window
        .or_else(|| crate::native::host_at(x, y))
        .ok_or_else(|| format!("No window is at ({x},{y}). {}", semantic::NOT_SENT))?;
    crate::badge::set_target(host);
    crate::delivery::attempt_instead();
    let (confirmed, observation) =
        super::invoke_element::observe_posted_click(host, (x, y), || {
            crate::native::post_double_click(host, x, y)
        })?;
    crate::delivery::observed(confirmed);
    Ok(format!(
        "Double left click posted at ({x},{y}) to the window there, without the mouse \
         (background mode).{observation}{}",
        if confirmed {
            ""
        } else {
            " Look before repeating it."
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_click_count_before_input() {
        let result = click(ClickParams {
            window: None,
            loc: Some(ListOrString::List(vec![10, 20])),
            label: None,
            button: None,
            clicks: Some(4),
            modifier: None,
        });
        assert!(result.unwrap_err().contains("clicks must be"));
    }

    #[test]
    fn rejects_unknown_modifier_before_input() {
        let result = click(ClickParams {
            window: None,
            loc: Some(ListOrString::List(vec![10, 20])),
            label: None,
            button: None,
            clicks: Some(1),
            modifier: Some("meta".to_string()),
        });
        assert!(result.unwrap_err().contains("modifier must be"));
    }
}
