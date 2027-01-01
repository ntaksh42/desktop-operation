//! `Scroll` tool: mouse wheel scrolling at coordinates, a UI element label,
//! or the current cursor position.

use std::time::Duration;

use rmcp::schemars;
use serde::Deserialize;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;

use crate::input_sim;
use crate::params::ListOrString;
use crate::semantic::{self, PointTarget};
use crate::tools::invoke_element::NamedTarget;
use crate::tools::support::{
    bring_forward, brought_note, describe_node, resolve_node_required, resolve_point_optional,
    resolve_point_required,
};

const NOTCH_INTERVAL: Duration = Duration::from_millis(50);
const SHIFT_KEY_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScrollType {
    Horizontal,
    Vertical,
}

impl ScrollType {
    fn label(self) -> &'static str {
        match self {
            ScrollType::Horizontal => "horizontal",
            ScrollType::Vertical => "vertical",
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

impl ScrollDirection {
    fn label(self) -> &'static str {
        match self {
            ScrollDirection::Up => "up",
            ScrollDirection::Down => "down",
            ScrollDirection::Left => "left",
            ScrollDirection::Right => "right",
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScrollParams {
    /// Target coordinates `[x, y]`.
    pub loc: Option<ListOrString<i32>>,
    /// UI element id from a retained Snapshot.
    pub label: Option<i64>,
    #[serde(flatten)]
    pub named_target: NamedTarget,
    /// Scroll axis: `vertical` (default) or `horizontal`.
    #[serde(rename = "type")]
    pub scroll_type: Option<ScrollType>,
    /// Scroll direction: `up`/`down` for vertical, `left`/`right` for
    /// horizontal. Defaults to `down`.
    pub direction: Option<ScrollDirection>,
    /// Number of wheel notches. Defaults to 1.
    pub wheel_times: Option<i64>,
    /// Optional keyboard modifier held atomically during scrolling.
    pub modifier: Option<String>,
}

/// Scrolls at the resolved location (or the current cursor position) and
/// returns the confirmation message, or an error string for an invalid
/// type/direction combination.
pub fn scroll(mut params: ScrollParams) -> Result<String, String> {
    let scroll_type = params.scroll_type.unwrap_or(ScrollType::Vertical);
    let direction = params.direction.unwrap_or(ScrollDirection::Down);
    let wheel_times = params.wheel_times.unwrap_or(1);
    if !(0..=100).contains(&wheel_times) {
        return Err("wheel_times must be between 0 and 100".to_string());
    }
    let wheel_times = wheel_times as i32;

    if scroll_type == ScrollType::Vertical
        && !matches!(direction, ScrollDirection::Up | ScrollDirection::Down)
    {
        return Ok(r#"Invalid direction. Use "up" or "down"."#.to_string());
    }
    if scroll_type == ScrollType::Horizontal
        && !matches!(direction, ScrollDirection::Left | ScrollDirection::Right)
    {
        return Ok(r#"Invalid direction. Use "left" or "right"."#.to_string());
    }

    params.label = params
        .named_target
        .resolve_label(params.loc.is_some(), params.label)?;
    if crate::background::reason().is_some() {
        return scroll_in_background(params, scroll_type, direction, wheel_times as u32);
    }

    // Tell the human the desktop is being driven; concurrent manual input
    // steals focus and breaks the capture path.
    let brought = bring_forward(params.loc.as_ref(), params.label)?;
    let _overlay = crate::overlay::InputOverlay::show();
    let has_loc = params.loc.is_some();
    let point = resolve_point_optional(params.loc, params.label)?;
    if let (Some(window), Some((x, y))) = (params.named_target.window.as_deref(), point)
        && params.label.is_none()
        && has_loc
    {
        crate::tools::click::window_containing(window, x, y)?;
    }
    let modifier = input_sim::ModifierGuard::press(params.modifier.as_deref())?;

    if let Some((x, y)) = point {
        input_sim::set_cursor_pos(x, y)?;
        std::thread::sleep(input_sim::input_settle_delay());
        // With this setting the wheel would turn whatever has the focus, such
        // as the pane next to the one at the point.
        if modifier.is_none()
            && !input_sim::wheel_goes_to_the_pointer()
            && let Some(host) = crate::window::root_window_at(x, y)
        {
            crate::native::post_wheel(
                host,
                (x, y),
                scroll_type == ScrollType::Horizontal,
                matches!(direction, ScrollDirection::Down | ScrollDirection::Right),
                wheel_times as u32,
            )?;
            return Ok(format!(
                "Scrolled {} {} by {wheel_times} wheel times at ({x},{y}), sent to the window \
                 there because Windows is set to turn the wheel for the focused one.{}",
                scroll_type.label(),
                direction.label(),
                brought_note(brought)
            ));
        }
    }

    match (scroll_type, direction) {
        (ScrollType::Vertical, ScrollDirection::Up) => {
            input_sim::wheel(wheel_times, NOTCH_INTERVAL, input_sim::input_settle_delay())?;
        }
        (ScrollType::Vertical, ScrollDirection::Down) => {
            input_sim::wheel(
                -wheel_times,
                NOTCH_INTERVAL,
                input_sim::input_settle_delay(),
            )?;
        }
        (ScrollType::Vertical, _) => unreachable!("direction validated above"),
        (ScrollType::Horizontal, ScrollDirection::Left) => {
            let shift_already_held = modifier
                .as_ref()
                .is_some_and(|guard| guard.virtual_key() == VK_SHIFT.0);
            let shift = (!shift_already_held)
                .then(|| input_sim::KeyGuard::press(VK_SHIFT.0))
                .transpose()?;
            std::thread::sleep(SHIFT_KEY_WAIT);
            input_sim::wheel(wheel_times, NOTCH_INTERVAL, input_sim::input_settle_delay())?;
            std::thread::sleep(NOTCH_INTERVAL);
            drop(shift);
            std::thread::sleep(SHIFT_KEY_WAIT);
        }
        (ScrollType::Horizontal, ScrollDirection::Right) => {
            let shift_already_held = modifier
                .as_ref()
                .is_some_and(|guard| guard.virtual_key() == VK_SHIFT.0);
            let shift = (!shift_already_held)
                .then(|| input_sim::KeyGuard::press(VK_SHIFT.0))
                .transpose()?;
            std::thread::sleep(SHIFT_KEY_WAIT);
            input_sim::wheel(
                -wheel_times,
                NOTCH_INTERVAL,
                input_sim::input_settle_delay(),
            )?;
            std::thread::sleep(NOTCH_INTERVAL);
            drop(shift);
            std::thread::sleep(SHIFT_KEY_WAIT);
        }
        (ScrollType::Horizontal, _) => unreachable!("direction validated above"),
    }

    let (x, y) = point.unwrap_or_else(input_sim::get_cursor_pos);
    Ok(format!(
        "Scrolled {} {} by {wheel_times} wheel times at ({x},{y}).{}",
        scroll_type.label(),
        direction.label(),
        brought_note(brought)
    ))
}

/// UIA small-increment steps per wheel notch; one notch scrolls about three
/// lines.
const STEPS_PER_NOTCH: u32 = 3;

/// Background-mode `Scroll`: scrolls the container around the element through
/// UI Automation instead of moving the cursor and turning the wheel.
fn scroll_in_background(
    params: ScrollParams,
    scroll_type: ScrollType,
    direction: ScrollDirection,
    wheel_times: u32,
) -> Result<String, String> {
    if params.modifier.is_some() {
        crate::background::ensure_input_allowed("Scroll with a modifier")?;
    }
    if params.loc.is_none() && params.label.is_none() {
        return Err(
            "Background mode does not scroll at the cursor, which is the user's. Pass a label \
             or loc from Snapshot."
                .to_string(),
        );
    }
    let forward = matches!(direction, ScrollDirection::Down | ScrollDirection::Right);
    let horizontal = scroll_type == ScrollType::Horizontal;
    let explicit_point = (params.loc.is_some() && params.label.is_none())
        .then(|| resolve_point_required(params.loc.clone(), None))
        .transpose()?;
    let target_window = match explicit_point {
        Some((x, y)) => {
            crate::tools::click::window_for_point(params.named_target.window.as_deref(), x, y)?
        }
        None => None,
    };
    let read = match (
        params.named_target.window.is_some(),
        explicit_point,
        target_window,
    ) {
        (true, Some((x, y)), Some(host)) => {
            semantic::node_in_window_at(x, y, host, PointTarget::Any)
        }
        _ => resolve_node_required(params.loc.clone(), params.label, PointTarget::Any),
    };
    let scrolled = read.and_then(|node| {
        semantic::scroll(&node, horizontal, forward, wheel_times * STEPS_PER_NOTCH)
            .map(|scrolled| (node, scrolled))
    });
    let (node, scrolled) = match scrolled {
        Ok(done) => done,
        // Only where UI Automation had no way to scroll.
        Err(error)
            if !(semantic::has_no_uia_route(&error)
                || (target_window.is_some() && semantic::is_nothing_recorded(&error))) =>
        {
            return Err(error);
        }
        Err(_) => {
            let (host, point) = if let Some(label) = params.label {
                let node = resolve_node_required(None, Some(label), PointTarget::Any)?;
                let point = semantic::live_center(&node).unwrap_or(node.center);
                (crate::window::root_window(node.owner_handle), point)
            } else {
                let point = match explicit_point {
                    Some(point) => point,
                    None => resolve_point_required(params.loc, None)?,
                };
                let host = target_window
                    .or_else(|| crate::native::host_at(point.0, point.1))
                    .ok_or_else(|| {
                        format!(
                            "No window is at ({},{}). {}",
                            point.0,
                            point.1,
                            semantic::NOT_SENT
                        )
                    })?;
                (host, point)
            };
            crate::badge::set_target(host);
            crate::delivery::attempt_instead();
            let moved = super::invoke_element::picture_changes(host, || {
                crate::native::post_wheel(host, point, horizontal, forward, wheel_times)
            })?;
            crate::delivery::observed(moved == Some(true));
            let (scroll_type, direction) = (scroll_type.label(), direction.label());
            let seen = match moved {
                Some(true) => "The picture of the window changed.",
                // The view can also be at its end.
                Some(false) => {
                    "The picture of the window did not change: the view is at its end, or the \
                     application takes only a real mouse wheel. If there is more to see, ask the \
                     user before passing headed=true."
                }
                None => "Whether the view moved was not read back; look before repeating it.",
            };
            return Ok(format!(
                "Turned the wheel {scroll_type} {direction} {wheel_times} times at ({},{}) by \
                 posting messages, without the mouse (background mode): UI Automation has no \
                 way to scroll there. {seen}",
                point.0, point.1
            ));
        }
    };
    crate::delivery::observed(scrolled.moved);
    let position = scrolled
        .percent
        .map(|percent| format!(" Now at {percent:.0}%."))
        .unwrap_or_default();
    let target = describe_node(&node);
    let (scroll_type, direction) = (scroll_type.label(), direction.label());
    Ok(if scrolled.moved {
        format!(
            "Scrolled {scroll_type} {direction} by {wheel_times} wheel times at {target} \
             (background mode).{position}"
        )
    } else {
        format!("The view at {target} did not scroll {direction} (background mode).{position}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(wheel_times: i64) -> ScrollParams {
        ScrollParams {
            named_target: Default::default(),
            loc: None,
            label: None,
            scroll_type: None,
            direction: None,
            wheel_times: Some(wheel_times),
            modifier: None,
        }
    }

    #[test]
    fn wheel_times_is_limited_to_one_hundred() {
        assert_eq!(
            scroll(params(-1)).unwrap_err(),
            "wheel_times must be between 0 and 100"
        );
        assert_eq!(
            scroll(params(101)).unwrap_err(),
            "wheel_times must be between 0 and 100"
        );
    }
}
