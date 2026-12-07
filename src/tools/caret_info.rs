//! `CaretInfo` tool: reports the focused text caret or selection.

use rmcp::schemars;
use serde::Deserialize;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CaretInfoParams {
    /// Window title, matched as in Snapshot.
    pub window: Option<String>,
    /// Element id from a retained Snapshot.
    pub element_id: Option<u64>,
}

pub fn caret_info(params: CaretInfoParams) -> Result<String, String> {
    use crate::uia::{self, CaretTarget};

    match (params.window.as_deref(), params.element_id) {
        (Some(_), Some(_)) => Err("Provide either window or element_id, not both.".to_string()),
        (None, Some(id)) => {
            let identity = crate::state::resolve_element(id)?;
            uia::caret_info(CaretTarget::Element(&identity))
        }
        (Some(title), None) => {
            if title.trim().is_empty() {
                return Err("Provide a non-empty window title.".to_string());
            }
            let windows = crate::window::list_snapshot_windows();
            let target = super::snapshot::find_window(title, &windows)?;
            uia::caret_info(CaretTarget::Window(target))
        }
        (None, None) => uia::caret_info(CaretTarget::Focused),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_info_rejects_both_targets() {
        let error = caret_info(CaretInfoParams {
            window: Some("Editor".to_string()),
            element_id: Some(1),
        })
        .unwrap_err();
        assert!(error.contains("either window or element_id"));
    }
}
