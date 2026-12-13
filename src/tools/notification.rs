//! `Notification` tool: sends a Windows toast notification via WinRT, and
//! reads the ones in the notification center.

use rmcp::schemars;
use serde::Deserialize;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{
    KnownNotificationBindings, NotificationKinds, ToastNotification, ToastNotificationManager,
    UserNotification,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::HSTRING;

/// The identity a toast is shown under when the caller names none. A toast of
/// an application Windows does not know is dropped without an error, and this
/// one is part of every Windows.
const DEFAULT_APP_ID: &str =
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

/// Most notifications one answer lists.
const MAX_LISTED: usize = 50;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NotificationMode {
    #[default]
    Send,
    List,
}

/// Parameters for the `Notification` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct NotificationParams {
    #[serde(default)]
    pub mode: NotificationMode,
    /// Heading of the toast, `send` only (required).
    pub title: Option<String>,
    /// Body text of the toast, `send` only (required).
    pub message: Option<String>,
    /// Application User Model ID the toast is shown under, `send` only.
    /// Defaults to Windows PowerShell's.
    pub app_id: Option<String>,
}

/// Executes the `Notification` tool.
pub fn notification(params: NotificationParams) -> Result<String, String> {
    // Safe to call on every send: WinRT treats re-initialization on the same
    // thread as a no-op success (S_FALSE).
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|error| error.message())?;
    match params.mode {
        NotificationMode::Send => {
            let (Some(title), Some(message)) = (&params.title, &params.message) else {
                return Err(r#"title and message are required for mode="send""#.to_string());
            };
            let app_id = params.app_id.as_deref().unwrap_or(DEFAULT_APP_ID);
            send(title, message, app_id)
                .map(|()| format!("Notification sent: \"{title}\" - {message}"))
                .map_err(|error| format!("Notification may have failed to send: {error}"))
        }
        NotificationMode::List => {
            if params.title.is_some() || params.message.is_some() || params.app_id.is_some() {
                return Err(r#"title, message and app_id require mode="send""#.to_string());
            }
            list().map_err(|error| format!("The notifications could not be read: {error}"))
        }
    }
}

fn send(title: &str, message: &str, app_id: &str) -> windows::core::Result<()> {
    let template = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        xml_escape(title),
        xml_escape(message),
    );

    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(template))?;

    let toast = ToastNotification::CreateToastNotification(&xml)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?;
    notifier.Show(&toast)
}

/// The toasts in the notification center, newest first.
fn list() -> windows::core::Result<String> {
    let listener = UserNotificationListener::Current()?;
    // Asking for access may put a question on the user's screen, so it is
    // only looked up.
    if listener.GetAccessStatus()? == UserNotificationListenerAccessStatus::Denied {
        return Ok(
            "Windows does not let applications read notifications here. The user can allow it \
             under Settings > Privacy & security > Notifications."
                .to_string(),
        );
    }
    let mut shown: Vec<UserNotification> = listener
        .GetNotificationsAsync(NotificationKinds::Toast)?
        .join()?
        .into_iter()
        .collect();
    let created = |notification: &UserNotification| {
        notification
            .CreationTime()
            .map_or(0, |time| time.UniversalTime)
    };
    shown.sort_by_key(|notification| std::cmp::Reverse(created(notification)));
    let mut lines = vec![format!("Notifications: {}", shown.len())];
    for notification in shown.iter().take(MAX_LISTED) {
        let application = notification
            .AppInfo()
            .and_then(|app| app.DisplayInfo()?.DisplayName())
            .map_or_else(
                |_| "unknown application".to_string(),
                |name| name.to_string(),
            );
        lines.push(format!(
            "{} {application}: {}",
            local_time(created(notification)),
            texts(notification).unwrap_or_default().join(" | ")
        ));
    }
    if shown.len() > MAX_LISTED {
        lines.push(format!("The latest {MAX_LISTED} are listed."));
    }
    Ok(lines.join("\n"))
}

/// The lines of text a toast shows.
fn texts(notification: &UserNotification) -> windows::core::Result<Vec<String>> {
    Ok(notification
        .Notification()?
        .Visual()?
        .GetBinding(&KnownNotificationBindings::ToastGeneric()?)?
        .GetTextElements()?
        .into_iter()
        .filter_map(|text| text.Text().ok())
        .map(|text| {
            text.to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|text| !text.is_empty())
        .collect())
}

/// A WinRT time, in 100 ns since 1601, as local time.
fn local_time(ticks: i64) -> String {
    const UNIX_EPOCH_SECONDS: i64 = 11_644_473_600;
    chrono::DateTime::from_timestamp(ticks / 10_000_000 - UNIX_EPOCH_SECONDS, 0).map_or_else(
        String::new,
        |time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

/// Escapes text for embedding inside XML element content.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_special_characters() {
        assert_eq!(
            xml_escape("<a> & \"b\" 'c'"),
            "&lt;a&gt; &amp; &quot;b&quot; &apos;c&apos;"
        );
    }

    #[test]
    fn each_mode_takes_its_own_inputs() {
        let error = notification(NotificationParams::default()).unwrap_err();
        assert!(error.contains("title and message"), "{error}");
        let error = notification(NotificationParams {
            mode: NotificationMode::List,
            title: Some("x".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(error.contains("mode=\"send\""), "{error}");
    }

    #[test]
    fn times_count_from_1601() {
        // 2020-01-01T12:00:00Z, the same year in every time zone.
        let shown = local_time(132_223_104_000_000_000);
        assert!(shown.starts_with("2020-01-0"), "{shown}");
    }

    #[test]
    #[ignore = "reads the notification center of an interactive Windows desktop; run with --ignored"]
    fn a_sent_toast_is_listed() {
        let title = format!("desktop-operation test {}", std::process::id());
        notification(NotificationParams {
            title: Some(title.clone()),
            message: Some("listed".into()),
            ..Default::default()
        })
        .unwrap();
        let mut answer = String::new();
        for _ in 0..30 {
            answer = notification(NotificationParams {
                mode: NotificationMode::List,
                ..Default::default()
            })
            .unwrap();
            if answer.contains(&title) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{answer}");
    }
}
