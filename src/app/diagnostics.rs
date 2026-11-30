//! Explain the evidence behind a session's health without polling its agent.
//! Host connectivity outranks a cached launcher observation. An old timestamp
//! alone is never a failure: idle sessions may have nothing new to report.
use super::keymap::{Command, Keymap};
use crate::backend::ConnState;
use crate::state::{CleanupStatus, LauncherState, SessionStatus};

pub(super) struct Diagnostic {
    pub label: &'static str,
    pub message: String,
    pub attention: bool,
}

pub(super) fn session_diagnostics(
    state: &LauncherState,
    host: ConnState,
    keys: &Keymap,
) -> Vec<Diagnostic> {
    let mut lines = Vec::new();
    let mut add = |label, message: String, attention| {
        lines.push(Diagnostic {
            label,
            message,
            attention,
        });
    };
    if !host.is_connected() {
        let message = match host {
            ConnState::Connecting => "Connecting to host; session state is unverified".into(),
            ConnState::Disconnected => "Host disconnected; session state is unverified".into(),
            ConnState::Failed(reason) => format!("Host connection failed: {reason}"),
            ConnState::Connected => unreachable!(),
        };
        add("Host", message, true);
        if let Some(key) = keys.primary_key(Command::ManageHosts) {
            add("Next", format!("{key}: inspect host connection"), true);
        }
        return lines;
    }
    if !state.codex_mode.is_native() {
        let (message, attention) = match state.codex_connected {
            Some(true) => ("Codex app-server connected", false),
            Some(false) => ("Codex app-server disconnected", true),
            None if state.codex_control && state.session_id.is_none() => {
                ("Waiting for Codex to connect", true)
            }
            // Tower reports the mode without exposing the TUI's connection state.
            None => ("Codex app-server connection status unavailable", false),
        };
        add("Link", message.into(), attention);
    }
    match &state.cleanup {
        Some(CleanupStatus::InProgress) => {
            add(
                "Cleanup",
                "Waiting for the agent to confirm cleanup".into(),
                true,
            );
        }
        Some(CleanupStatus::Failed { message }) => {
            if let Some(key) = keys.primary_key(Command::CloseSession) {
                add(
                    "Next",
                    format!("{key}: retry Close session; session retained after failed cleanup"),
                    true,
                );
            }
            add("Cleanup", message.clone(), true);
        }
        _ if state.codex_connected == Some(false) => {
            // The Codex TUI owns reconnection. Do not promise a retry timer or
            // infer that server-owned execution stopped with the connection.
            let mut next = if state.child_pid.is_some() {
                "Reconnect in the Codex terminal".to_string()
            } else {
                "Codex terminal has exited; launcher retained for cleanup".to_string()
            };
            if state.session_id.is_some()
                && let Some(key) = keys.primary_key(Command::RestartSelected)
            {
                next.push_str(&format!("; {key}: restart saved conversation"));
            }
            if let Some(key) = keys.primary_key(Command::CloseSession) {
                next.push_str(&format!("; {key}: remove session"));
            }
            add("Next", next, true);
        }
        _ if state.status == SessionStatus::FailedToStart => {
            if let Some(key) = keys.primary_key(Command::CloseSession) {
                add(
                    "Next",
                    format!("Fix the launch error; {key}: remove failed session"),
                    true,
                );
            }
        }
        _ => {}
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentKind;
    use crate::config::KeyBinding;
    use std::collections::HashMap;

    #[test]
    fn failed_host_outranks_cached_agent_health() {
        let mut row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle);
        row.codex_mode = cm_core::agents::codex::CodexMode::AppServer;
        row.codex_connected = Some(true);
        let lines = session_diagnostics(
            &row,
            ConnState::Failed("authentication failed".into()),
            &Keymap::defaults(),
        );
        assert!(lines[0].message.contains("authentication failed"));
        assert!(
            lines
                .iter()
                .all(|line| !line.message.contains("app-server connected"))
        );
        assert!(lines[1].message.contains("inspect host connection"));
    }

    #[test]
    fn cleanup_and_reconnect_hints_follow_remaps_and_unbindings() {
        let mut row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Starting);
        row.codex_mode = cm_core::agents::codex::CodexMode::AppServer;
        row.codex_connected = Some(false);
        row.codex_control = true;
        let (keys, warnings) = Keymap::from_config(&HashMap::from([
            ("kill".into(), KeyBinding::One("delete".into())),
            ("restart".into(), KeyBinding::Many(vec![])),
        ]));
        assert!(warnings.is_empty(), "{warnings:?}");
        let lines = session_diagnostics(&row, ConnState::Connected, &keys);
        let next = &lines
            .iter()
            .find(|line| line.label == "Next")
            .unwrap()
            .message;
        assert!(next.contains("Del: remove session"));
        assert!(!next.contains("restart saved conversation"));
        row.cleanup = Some(CleanupStatus::Failed {
            message: "cleanup refused".into(),
        });
        let lines = session_diagnostics(&row, ConnState::Connected, &keys);
        assert!(
            lines
                .iter()
                .any(|line| line.message.contains("Del: retry Close session"))
        );
        assert!(lines.iter().any(|line| line.message == "cleanup refused"));
    }

    #[test]
    fn quiet_native_session_is_not_reported_as_disconnected() {
        let mut row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle);
        row.updated_at = 0;
        assert!(session_diagnostics(&row, ConnState::Connected, &Keymap::defaults()).is_empty());
    }

    #[test]
    fn unreported_codex_link_is_informational_with_or_without_a_thread_id() {
        let mut row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle);
        row.codex_mode = cm_core::agents::codex::CodexMode::AppServer;
        for id in [Some("thread".to_owned()), None] {
            row.session_id = id;
            let lines = session_diagnostics(&row, ConnState::Connected, &Keymap::defaults());
            let link = lines.iter().find(|line| line.label == "Link").unwrap();
            assert!(!link.attention, "{}", link.message);
            assert_eq!(
                link.message,
                "Codex app-server connection status unavailable"
            );
        }
    }
}
