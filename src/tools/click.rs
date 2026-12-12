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

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClickParams {
    /// Target coordinates `[x, y]`. Provide either `loc` or `label`.
    pub loc: Option<ListOrString<i32>>,
    /// UI element id from a retained Snapshot. Provide either
    /// `loc` or `label`.
    pub label: Option<i64>,
    /// Mouse button to use. Defaults to `left`.
    pub button: Option<ClickButton>,
    /// Number of clicks: 0 = hover only, 1 = single, 2 = double, 3 = triple.
    /// Defaults to 1.
    pub clicks: Option<i64>,
    /// Optional keyboard modifier held atomically during the click.
    pub modifier: Option<String>,
}

/// Performs `clicks` clicks with `button` at the resolved location.
pub fn click(params: ClickParams) -> Result<String, String> {
    let button = params.button.unwrap_or(ClickButton::Left);
    let clicks = params.clicks.unwrap_or(1);
    if !(0..=3).contains(&clicks) {
        return Err("clicks must be 0 (hover), 1 (single), 2 (double), or 3 (triple).".to_string());
    }
    if crate::background::reason().is_some() {
        if button == ClickButton::Middle || clicks != 1 || params.modifier.is_some() {
            crate::background::ensure_input_allowed(
                "Click other than a plain single left or right click",
            )?;
        }
        let has_loc = params.loc.is_some();
        if button == ClickButton::Left {
            let pressed =
                resolve_node_required(params.loc.clone(), params.label, PointTarget::Action)
                    .and_then(|node| {
                        semantic::perform(&node, ElementAction::Auto).map(|done| (node, done))
                    });
            match pressed {
                Ok((node, performed)) => {
                    crate::delivery::performed(&performed);
                    let provider = if node.ia2_target.is_some() {
                        "Firefox accessibility"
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
        return posted_click(point, button);
    }
    // A hover needs no window in front.
    let brought = if clicks == 0 {
        None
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
/// under it, without the mouse.
fn posted_click((x, y): (i32, i32), button: ClickButton) -> Result<String, String> {
    use crate::native::PostedButton;
    let posted = match button {
        ClickButton::Left => PostedButton::Left,
        ClickButton::Right => PostedButton::Right,
        ClickButton::Middle => unreachable!("refused above in background mode"),
    };
    let host = crate::native::host_at(x, y)
        .ok_or_else(|| format!("No window is at ({x},{y}). {}", semantic::NOT_SENT))?;
    crate::badge::set_target(host);
    crate::delivery::attempt_instead();
    crate::native::post_click(host, x, y, posted)?;
    std::thread::sleep(input_sim::input_settle_delay());
    crate::delivery::observed(false);
    Ok(format!(
        "Single {} click posted at ({x},{y}) to the window there, without the mouse \
         (background mode). Look before repeating it.",
        button.label()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_click_count_before_input() {
        let result = click(ClickParams {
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
            loc: Some(ListOrString::List(vec![10, 20])),
            label: None,
            button: None,
            clicks: Some(1),
            modifier: Some("meta".to_string()),
        });
        assert!(result.unwrap_err().contains("modifier must be"));
    }
}
