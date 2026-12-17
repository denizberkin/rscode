//! A remote window's link to its server while it reconnects (remote.ts `RemoteAgentConnectionStatusListener` and
//! remoteIndicator.ts's connection states): a lost connection shows the wait before the next attempt with Reconnect
//! Now, the indicator says Reconnecting, and a connection the server no longer knows asks to reload the window.

use gpui::{Context, PromptLevel, Window};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;
use crate::notifications::{Action, Notification, Progress, Run, Severity};

/// Reconnect Now: the window's connections waiting to reconnect try at once.
pub const RECONNECT_NOW: &str = "_remote.reconnectNow";
const RELOAD_WINDOW: &str = "workbench.action.reloadWindow";

/// remoteIndicator.ts `connectionState`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum LinkState {
    #[default]
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Default)]
pub struct RemoteLink {
    pub state: LinkState,
    /// The connections (by kind) that lost their link and have not reconnected.
    lost: Vec<String>,
    /// The reconnection's progress notification.
    notification: Option<u64>,
}

/// `remote::endpoint::Event` as a status line of the extension host start carries it.
pub(crate) fn event_json(event: &remote::endpoint::Event) -> Value {
    use remote::endpoint::Event;
    match event {
        Event::Lost { kind, attempt, retry_in } => json!({ "state": "lost", "kind": format!("{kind:?}"), "attempt": attempt, "retryIn": retry_in.as_secs() }),
        Event::Reconnecting { kind, attempt } => json!({ "state": "reconnecting", "kind": format!("{kind:?}"), "attempt": attempt }),
        Event::Reconnected { kind } => json!({ "state": "reconnected", "kind": format!("{kind:?}") }),
        Event::Failed { kind, reason } => json!({ "state": "failed", "kind": format!("{kind:?}"), "reason": reason }),
    }
}

/// remote.ts's messages of the wait before an attempt and of the attempt.
pub(crate) fn reconnection_message(retry_in: u64) -> String {
    match retry_in {
        0 => "Disconnected. Attempting to reconnect...".to_owned(),
        1 => "Attempting to reconnect in 1 second...".to_owned(),
        seconds => format!("Attempting to reconnect in {seconds} seconds..."),
    }
}

impl Workbench {
    pub(super) fn register_remote_link_commands(&mut self) {
        self.commands.register(RECONNECT_NOW, |workbench, _, _, _| {
            if let Some(endpoint) = workbench.remote_folder().and_then(|(authority, _)| remote::resolver::endpoint(&authority)) {
                endpoint.reconnect_now();
            }
            Outcome::done()
        });
    }

    /// A connection of the window lost its link, tries again, is back, or is gone for good.
    pub(crate) fn remote_link_event(&mut self, event: Value, window: &mut Window, cx: &mut Context<Self>) {
        let kind = event["kind"].as_str().unwrap_or_default().to_owned();
        match event["state"].as_str() {
            Some("lost") => {
                if !self.remote_link.lost.contains(&kind) {
                    self.remote_link.lost.push(kind);
                }
                if self.remote_link.state != LinkState::Disconnected {
                    self.remote_link.state = LinkState::Reconnecting;
                    let retry_in = event["retryIn"].as_u64().unwrap_or_default();
                    self.show_reconnection(reconnection_message(retry_in), retry_in > 0, window, cx);
                }
            }
            Some("reconnecting") if self.remote_link.state == LinkState::Reconnecting => self.show_reconnection(reconnection_message(0), false, window, cx),
            Some("reconnected") => {
                self.remote_link.lost.retain(|lost| *lost != kind);
                if self.remote_link.lost.is_empty() && self.remote_link.state == LinkState::Reconnecting {
                    self.remote_link.state = LinkState::Connected;
                    self.close_reconnection(window, cx);
                }
            }
            Some("failed") if self.remote_link.state != LinkState::Disconnected => {
                eprintln!("[remote] cannot reconnect: {}", event["reason"].as_str().unwrap_or_default());
                self.remote_link.state = LinkState::Disconnected;
                self.close_reconnection(window, cx);
                let answer = crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Critical, "Cannot reconnect. Please reload the window.", None, &["Reload Window", "Cancel"], None, cx);
                cx.spawn_in(window, async move |workbench, cx| {
                    if matches!(answer.await, Ok((0, _))) {
                        let _ = workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(RELOAD_WINDOW, Vec::new(), window, cx)));
                    }
                })
                .detach();
            }
            _ => {}
        }
        cx.notify();
    }

    /// The reconnection's progress notification, in place of the last one; Reconnect Now while it waits.
    fn show_reconnection(&mut self, message: String, waiting: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_reconnection(window, cx);
        let mut notification = Notification::new(Severity::Info, message);
        notification.sticky = true;
        notification.progress = Some(Progress { infinite: true, ..Progress::default() });
        if waiting {
            notification.primary.push(Action { id: RECONNECT_NOW.into(), label: "Reconnect Now".into(), run: Run::Command(RECONNECT_NOW.into(), Vec::new()) });
        }
        self.remote_link.notification = self.notify(notification);
    }

    fn close_reconnection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(key) = self.remote_link.notification.take() {
            self.close_notification(key, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remote::connection::ConnectionType;
    use remote::endpoint::Event;
    use std::time::Duration;

    #[test]
    fn the_wait_reads_as_upstream_says_it() {
        assert_eq!(reconnection_message(0), "Disconnected. Attempting to reconnect...");
        assert_eq!(reconnection_message(1), "Attempting to reconnect in 1 second...");
        assert_eq!(reconnection_message(30), "Attempting to reconnect in 30 seconds...");
    }

    #[test]
    fn events_cross_as_json() {
        let lost = event_json(&Event::Lost { kind: ConnectionType::ExtensionHost, attempt: 2, retry_in: Duration::from_secs(10) });
        assert_eq!(lost, json!({ "state": "lost", "kind": "ExtensionHost", "attempt": 2, "retryIn": 10 }));
        let failed = event_json(&Event::Failed { kind: ConnectionType::Management, reason: "gone".into() });
        assert_eq!(failed, json!({ "state": "failed", "kind": "Management", "reason": "gone" }));
    }
}
