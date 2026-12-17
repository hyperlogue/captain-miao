//! Commands on last-known rows wait here, before any optimistic mutation or
//! worker starts. Only the UI can resolve the current window and confirmation.
//! Never replay an RPC whose outcome became unknown on a broken connection.

use std::sync::{Arc, Weak};

use super::{
    Action, App, Backend, BindingSource, HostId, InputMode, LauncherState, RemoteBackend,
    RestartSpec, SessionKey, flag_key, format::Detached, keymap::Command,
};

const LIMIT: usize = 64;

pub(super) struct Pending {
    owner: Weak<RemoteBackend>,
    host: HostId,
    key: SessionKey,
    token: String,
    reservation: crate::backend::Reservation,
    agent: crate::agent::AgentKind,
    session_id: Option<String>,
    child_pid: Option<u32>,
    cwd: String,
    command: Command,
    /// A toggle means the opposite of the value the user saw. A second
    /// dashboard may already have made that change in the meantime.
    wanted: Option<bool>,
    opening: Option<String>,
}

impl Pending {
    fn matches(&self, s: &LauncherState) -> bool {
        self.host == s.host
            && self.key == s.key()
            && Some(self.token.as_str()) == s.binding_token()
            && self.agent == s.agent
            && self
                .session_id
                .as_ref()
                .is_none_or(|id| s.session_id.as_ref() == Some(id))
            && self.child_pid.is_none_or(|pid| s.child_pid == Some(pid))
            && self.cwd == s.cwd
    }
}

impl App {
    pub(super) fn waiting_for_session(&self, host: &HostId, key: &SessionKey) -> bool {
        let Some(Backend::Remote(remote)) = self.backend_for(host) else {
            return false;
        };
        let source = BindingSource::remote(key);
        let Some(epoch) = remote.session_epoch(source) else {
            return true;
        };
        // Subscribe may already have answered on the background task while
        // the UI still displays the previous generation during debounce.
        self.reconnect_epochs
            .get(&(host.clone(), source))
            .is_some_and(|old| *old != epoch)
    }

    pub(super) fn session_reconnecting(&self, row: &LauncherState) -> bool {
        self.waiting_for_session(&row.host, &row.key())
    }

    pub(super) fn has_deferred_window_action(&self, s: &LauncherState) -> bool {
        self.deferred.iter().any(|p| {
            p.matches(s)
                && matches!(
                    p.command,
                    Command::CloseSession
                        | Command::RestartSelected
                        | Command::DetachRemote
                        | Command::FocusSelected
                        | Command::StealAttach
                        | Command::AttachAll
                )
        })
    }

    pub(super) fn cancel_deferred_for_host(&mut self, host: &HostId) {
        let before = self.deferred.len();
        self.deferred.retain(|pending| &pending.host != host);
        if self.deferred.len() != before {
            self.set_status(
                format!(
                    "Cancelled queued commands on {} because the host changed",
                    host.0
                ),
                true,
            );
        }
    }

    fn flag_value(&self, s: &LauncherState, command: Command) -> Option<bool> {
        let flags = self.flags_of(&flag_key(s));
        match command {
            Command::TogglePin => Some(flags.pinned),
            Command::ToggleFollowUp => Some(flags.follow_up),
            _ => None,
        }
    }

    fn opening_for(&self, s: &LauncherState) -> Option<&str> {
        self.window_bindings
            .attach_id_for(&s.host, s.binding_token()?)
    }

    /// Returns true when this input was handled without dispatching it.
    pub(super) fn defer_session_command(&mut self, s: &LauncherState, command: Command) -> bool {
        if !self.session_reconnecting(s) {
            return false;
        }
        let Some(Backend::Remote(remote)) = self.backend_for(&s.host) else {
            return false;
        };
        let Some((token, reservation)) = s
            .binding_token()
            .and_then(|token| Some((token, remote.reservation(&s.key(), token)?)))
        else {
            self.set_status(
                format!(
                    "Cannot queue {} on {}. The session has changed.",
                    command.short_label(),
                    s.host
                ),
                true,
            );
            return true;
        };
        let owner = Arc::downgrade(remote);
        let wanted = self.flag_value(s, command).map(|was| !was);
        if let Some(i) = self
            .deferred
            .iter()
            .position(|p| p.matches(s) && p.command == command)
        {
            if wanted.is_some() {
                self.deferred.remove(i);
                self.set_status(
                    format!("Cancelled queued {} on {}", command.short_label(), s.host),
                    false,
                );
            }
            return true;
        }
        if self.deferred.len() >= LIMIT {
            self.set_status(
                "Too many queued session commands. Try again after reconnecting.".into(),
                true,
            );
            return true;
        }
        if self.deferred.iter().any(|p| {
            p.matches(s) && matches!(p.command, Command::CloseSession | Command::RestartSelected)
        }) {
            self.set_status(
                format!(
                    "{} already has a close or restart queued for this session",
                    s.host
                ),
                true,
            );
            return true;
        }
        self.deferred.push_back(Pending {
            owner,
            host: s.host.clone(),
            key: s.key(),
            token: token.to_owned(),
            reservation,
            agent: s.agent,
            session_id: s.session_id.clone(),
            child_pid: s.child_pid,
            cwd: s.cwd.clone(),
            command,
            wanted,
            opening: self.opening_for(s).map(str::to_owned),
        });
        self.set_status(
            format!(
                "Queued {} until {} reconnects",
                command.short_label(),
                s.host
            ),
            false,
        );
        true
    }

    /// Confirmations can outlive a connection. Split batches at acceptance so
    /// a single unavailable host never stalls the rest of the batch.
    pub(super) fn confirmed_session_action(&mut self, action: Action) -> Option<Action> {
        match action {
            Action::RestartSession(spec) => {
                self.confirmed_restart(spec).map(Action::RestartSession)
            }
            Action::RestartAll { sessions } if !sessions.is_empty() => {
                let sessions: Vec<_> = sessions
                    .into_iter()
                    .filter_map(|s| self.confirmed_restart(s))
                    .collect();
                (!sessions.is_empty()).then_some(Action::RestartAll { sessions })
            }
            Action::AttachRemoteRunning {
                ref host,
                ref pool_session,
                ..
            } if matches!(self.backend_for(host), Some(Backend::Remote(_))) => {
                let Some(row) = self
                    .sessions
                    .iter()
                    .find(|s| s.host == *host && s.pool_session.as_ref() == Some(pool_session))
                    .cloned()
                else {
                    self.set_status(
                        format!("Cannot attach on {host}. The session has ended."),
                        true,
                    );
                    return None;
                };
                // A different client might hold it on return. Ask again then.
                (!self.defer_session_command(&row, Command::StealAttach)).then_some(action)
            }
            _ => Some(action),
        }
    }

    fn confirmed_restart(&mut self, spec: RestartSpec) -> Option<RestartSpec> {
        if !matches!(self.backend_for(&spec.host), Some(Backend::Remote(_))) {
            return Some(spec);
        }
        let Some(row) = self
            .sessions
            .iter()
            .find(|s| {
                s.host == spec.host
                    && s.key() == spec.key
                    && s.agent == spec.agent
                    && s.session_id.as_ref() == Some(&spec.session_id)
                    && s.cwd == spec.cwd
            })
            .cloned()
        else {
            self.set_status(
                format!(
                    "Cannot restart on {}. The session ended or changed.",
                    spec.host
                ),
                true,
            );
            return None;
        };
        (!self.defer_session_command(&row, Command::RestartSelected)).then_some(spec)
    }

    /// Look past hosts still waiting. Only take one command per turn so that
    /// a newly opened prompt or another disconnect can stop the next one.
    pub(super) fn ready_deferred(&self) -> Option<usize> {
        if self.should_quit
            || self.input_mode != InputMode::Normal
            || self.confirmation.is_some()
            || self.upgrade_notices.is_some()
            || self.session_detail
        {
            return None;
        }
        self.deferred
            .iter()
            .position(|p| !self.waiting_for_session(&p.host, &p.key))
    }

    pub(super) fn take_deferred(&mut self, index: usize) -> Option<Action> {
        let pending = self.deferred.get(index)?;
        if self.waiting_for_session(&pending.host, &pending.key) {
            return None;
        }
        let pending = self.deferred.remove(index)?;
        let command = pending.command;
        let reject = |app: &mut Self, reason: &str| {
            app.set_status(
                format!(
                    "Skipped queued {} on {}. {reason}",
                    command.short_label(),
                    pending.host
                ),
                true,
            );
            None
        };
        let Some(Backend::Remote(remote)) = self.backend_for(&pending.host) else {
            return reject(self, "The host was removed.");
        };
        if !pending.owner.ptr_eq(&Arc::downgrade(remote)) {
            return reject(self, "The host changed.");
        }
        if remote.reservation(&pending.key, &pending.token) != Some(pending.reservation) {
            return reject(self, "The session already ended or was replaced.");
        }
        let Some(row) = self.sessions.iter().find(|s| pending.matches(s)).cloned() else {
            return reject(self, "The session already ended or was replaced.");
        };
        if matches!(command, Command::MoveToTab | Command::DetachRemote)
            && (self.window_id_for_session(&row).is_none()
                || self.opening_for(&row) != pending.opening.as_deref())
        {
            return reject(self, "The original window is no longer attached.");
        }
        if pending.wanted.is_some() && pending.wanted == self.flag_value(&row, command) {
            return None;
        }
        match command {
            Command::FocusSelected => self.focus_session(&row),
            Command::RestartSelected => match self.restart_spec_for(&row) {
                Ok(spec) => Some(Action::RestartSession(spec)),
                Err(reason) => reject(self, reason),
            },
            Command::AttachAll => {
                if self.detached_kind(&row) != Some(Detached::Free) {
                    return reject(self, "The session is already attached.");
                }
                Some(Action::AttachAll {
                    targets: vec![(row.host, row.pool_session?)],
                })
            }
            _ => self.run_command_for(command, Some(row)),
        }
    }
}
