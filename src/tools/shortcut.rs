//! `Shortcut` tool: presses a `+`-separated key combination as a
//! simultaneous chord (e.g. `"ctrl+shift+esc"`).

use rmcp::schemars;
use serde::Deserialize;

use crate::input_sim;
use crate::keys;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShortcutParams {
    /// Key combination, e.g. `"ctrl+c"`, `"alt+tab"`, `"win+r"`.
    pub shortcut: String,
}

/// Presses the `+`-separated keys in `shortcut` together and returns the
/// confirmation message.
pub fn shortcut(params: ShortcutParams) -> Result<String, String> {
    // Escape alone closes a menu or drop-down, or cancels, and is posted to
    // the window of the latest Snapshot without taking the keyboard.
    if crate::background::reason().is_some()
        && keys::resolve_chord(&params.shortcut)
            .is_ok_and(|vks| vks == [windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0])
    {
        let target = crate::state::latest_target().ok_or_else(|| {
            format!(
                "Escape goes to the window of the latest Snapshot; Snapshot it first. {}",
                crate::semantic::NOT_SENT
            )
        })?;
        return crate::native::post_escape(target);
    }
    crate::background::ensure_input_allowed("Shortcut")?;
    // Tell the human the desktop is being driven; concurrent manual input
    // steals focus and breaks the capture path.
    let _overlay = crate::overlay::InputOverlay::show();
    // `split('+')` always yields at least one token, and an empty one is
    // rejected by `resolve_key`, so an empty shortcut fails here rather than
    // reaching an emptiness check of its own.
    let vks = keys::resolve_chord(&params.shortcut)?;

    input_sim::chord(&vks, input_sim::input_settle_delay())?;
    Ok(format!("Pressed {}.", params.shortcut))
}
