//! `Doctor` tool: reports environment diagnostics as JSON.

use crate::capture::{self, Backend, WindowCapture};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DoctorParams {
    /// Probe a particular window by title or pid:<id> and optional title.
    pub window: Option<String>,
}

pub fn doctor() -> String {
    diagnose(DoctorParams { window: None })
}

fn window_capture(query: &str) -> Result<String, String> {
    if query.trim().is_empty() {
        return Err("Specify a non-empty window title or pid".into());
    }
    let windows = crate::window::list_snapshot_windows();
    let target = super::snapshot::find_window(query, &windows)?;
    let (image, _, method) = capture::capture_window_bounded(target.handle)?;
    if capture::is_blank(&image) {
        return Err("Window capture returned a blank frame".into());
    }
    Ok(match method {
        WindowCapture::PrintWindow => "PrintWindow".to_string(),
        WindowCapture::ScreenRegion(backend) => format!("screen_region:{}", backend.name()),
    })
}

fn desktop_available(backend: Backend, gdi: bool, dxgi: bool) -> bool {
    match backend {
        Backend::Auto => gdi || dxgi,
        Backend::Gdi => gdi,
        Backend::Dxgi => dxgi,
    }
}

pub fn diagnose(params: DoctorParams) -> String {
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();

    let uia = crate::uia::ensure_com_initialized().and_then(|()| {
        crate::uia::create_automation()
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    if let Err(error) = &uia {
        blockers.push(format!("UI Automation initialization failed: {error}"));
    }

    let monitor_count = crate::display::get_displays().len();
    if monitor_count == 0 {
        blockers.push("No active monitors were detected.".to_string());
    }

    let dxgi = capture::dxgi_available();
    let gdi = capture::capture_rect_with_backend(capture::virtual_screen_rect(), Backend::Gdi)
        .and_then(|(image, _)| {
            if capture::is_blank(&image) {
                Err("blank frame".to_string())
            } else {
                Ok(())
            }
        });
    for (name, result) in [("GDI", &gdi), ("DXGI", &dxgi)] {
        if let Err(error) = result {
            warnings.push(format!("{name} desktop capture failed: {error}"));
        }
    }
    let backend = capture::resolve_backend();
    let desktop = desktop_available(backend, gdi.is_ok(), dxgi.is_ok());
    if !desktop && monitor_count > 0 {
        blockers.push(format!(
            "Desktop capture unavailable with backend {}. Window capture is independent.",
            backend.name()
        ));
    }
    let window = params
        .window
        .as_deref()
        .map(|query| match window_capture(query) {
            Ok(method) => {
                if method.starts_with("screen_region") {
                    warnings.push(
                        "Window capture used a screen region. Covering windows may be visible."
                            .to_string(),
                    );
                }
                json!({"ok":true,"method":method})
            }
            Err(error) => {
                warnings.push(format!("Window capture probe failed: {error}"));
                json!({"ok":false,"error":error})
            }
        });

    let shell = ["pwsh.exe", "powershell.exe"]
        .into_iter()
        .find(|name| command_exists(name));
    if shell.is_none() {
        blockers.push("Neither pwsh.exe nor powershell.exe was found on PATH.".to_string());
    }

    let elevated = unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() };
    let virtual_desktop = crate::vdm::api_available();
    if let Err(error) = &virtual_desktop {
        blockers.push(format!(
            "Virtual desktop API initialization failed: {error}"
        ));
    }

    serde_json::to_string_pretty(&serde_json::json!({
        "checks": {
            "uia_com": uia.is_ok(),
            "monitor_count": monitor_count,
            "dxgi": dxgi.is_ok(),
            "gdi": gdi.is_ok(),
            "desktop_capture": desktop,
            "desktop_backend": backend.name(),
            "window_capture": window,
            "powershell": shell,
            "administrator": elevated,
            "virtual_desktop_api": virtual_desktop.is_ok(),
        },
        "blockers": blockers,
        "warnings": warnings,
    }))
    .expect("doctor report only contains serializable values")
}

/// Scans `PATH` in-process; spawning `where.exe` for each shell cost more
/// than every other check put together.
fn command_exists(name: &str) -> bool {
    crate::powershell::which(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_capture_only_needs_one_backend() {
        assert!(desktop_available(Backend::Auto, true, false));
        assert!(desktop_available(Backend::Auto, false, true));
        assert!(!desktop_available(Backend::Auto, false, false));
        assert!(!desktop_available(Backend::Dxgi, true, false));
        assert!(!desktop_available(Backend::Gdi, false, true));
    }

    #[test]
    fn command_detection_rejects_missing_program() {
        assert!(!command_exists("desktop-operation-definitely-missing.exe"));
    }
}
