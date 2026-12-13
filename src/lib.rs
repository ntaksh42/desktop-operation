//! Windows desktop automation MCP server.
//!
//! The crate is a library so integration tests in `tests/` can drive the real
//! tool code paths (`uia`, `state`, `window`, `tools::*`) against a live test
//! window, rather than re-including individual source files with `#[path]` —
//! which only ever worked for modules with no `crate::` references.
//! `src/main.rs` is the thin stdio binary on top of this.

pub mod apps;
pub mod background;
pub mod badge;
pub mod capture;
pub mod deadline;
pub mod delivery;
pub mod display;
pub mod foreground;
pub mod fuzzy;
pub mod ia2;
pub mod input_sim;
pub(crate) mod item_list;
pub mod keys;
mod list_view;
mod native;
pub mod overlay;
pub mod params;
pub mod powershell;
mod remote_buffer;
pub mod semantic;
pub mod server;
pub mod state;
pub mod tool_policy;
pub mod tools;
mod tree_view;
pub mod uia;
pub mod vdm;
pub mod win;
mod win32_tree;
pub mod window;
pub(crate) mod window_search;
