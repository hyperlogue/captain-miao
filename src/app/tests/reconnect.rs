use super::{
    Action, KeyCode, LauncherState, SessionStatus, TestDashboard, WindowId, bindings_file_guard,
    session,
};
use crate::backend::{
    Backend, ConnState, RemoteBackend,
    test_support::{self, Peer},
};
use crate::state::{HostId, SessionFlags};
use std::sync::Arc;

fn pool_row(pid: u32) -> LauncherState {
    let mut row = session(pid, "~/work", SessionStatus::Idle);
    row.pool_session = Some(format!("pool-{pid}"));
    row.name = Some(format!("project-{pid}"));
    row.attached = Some(false);
    row.flags = Some(SessionFlags::default());
    row
}

fn dashboard() -> (TestDashboard, Arc<RemoteBackend>, Peer) {
    let mut d = TestDashboard::new(130, 20);
    // No disk reads from other tests' launchers.
    d.app.backends[0] = Backend::Remote(test_support::connected(HostId::local()).0);
    let (remote, peer) = test_support::connected(HostId("box".into()));
    d.app.backends.push(Backend::Remote(remote.clone()));
    peer.snapshot(vec![pool_row(1)]);
    d.app.reload_sessions();
    (d, remote, peer)
}

fn dispatch(d: &mut TestDashboard) -> Option<Action> {
    let i = d
        .app
        .ready_deferred()
        .expect("a command ready after the snapshot");
    d.app.take_deferred(i)
}

#[test]
fn reconnect_icon_appears_once_in_the_sessions_title() {
    let _guard = bindings_file_guard();
    let (mut d, remote, peer) = dashboard();
    peer.snapshot(vec![pool_row(1), pool_row(2)]);
    d.app.reload_sessions();
    remote.simulate_link_for_tests(ConnState::Disconnected, false);
    d.app.reload_sessions();
    for width in [130, 55] {
        d.terminal.backend_mut().resize(width, 20);
        let rendered = d.render();
        assert!(rendered.contains("Sessions · ↻ reconnecting"), "{rendered}");
        assert_eq!(rendered.matches('↻').count(), 1, "{rendered}");
        assert!(
            rendered.contains("project-1") && rendered.contains("project-2"),
            "{rendered}"
        );
    }
}

#[test]
fn cached_row_and_selection_survive_until_the_snapshot_and_close_targets_only_that_row() {
    let _guard = bindings_file_guard();
    let (mut d, remote, peer) = dashboard();
    let key = d.app.selected_key().unwrap();
    remote.simulate_link_for_tests(ConnState::Disconnected, false);
    d.app.reload_sessions();
    assert_eq!(d.app.selected_key().as_ref(), Some(&key));
    assert!(d.press(KeyCode::Char('X')).is_none());
    assert!(d.press(KeyCode::Char('X')).is_none());
    assert!(d.render().contains("1 action queued"));
    for state in [
        ConnState::Failed("no network".into()),
        ConnState::Connecting,
    ] {
        remote.simulate_link_for_tests(state, false);
        d.app.reload_sessions();
        assert_eq!(d.app.selected_key().as_ref(), Some(&key));
        assert!(d.app.ready_deferred().is_none());
    }
    peer.reconnect();
    d.app.reload_sessions();
    assert!(d.app.ready_deferred().is_none(), "handshake alone");
    assert!(peer.is_empty());
    let mut updated = pool_row(1);
    updated.status = SessionStatus::Active;
    peer.snapshot(vec![updated, pool_row(2)]);
    assert!(
        d.app.ready_deferred().is_none(),
        "UI still holds the old rows"
    );
    d.app.reload_sessions();
    assert_eq!(d.app.sessions.len(), 2);
    assert_eq!(
        d.app.selected_session_ref().unwrap().status,
        SessionStatus::Active
    );
    assert!(!d.render().contains("↻ reconnecting"));
    d.app.reselect(&(key.0.clone(), 2));
    assert!(
        matches!(dispatch(&mut d), Some(Action::KillSession { host, key: target, .. })
        if host == key.0 && target == pool_row(1).key())
    );
    assert_eq!(d.app.selected_pid(), Some(2));
    assert!(d.app.deferred.is_empty());
}

#[test]
fn empty_snapshot_recycled_key_and_replaced_host_reject_a_queued_close() {
    let _guard = bindings_file_guard();
    for case in ["ended", "recycled", "retargeted"] {
        let (mut d, remote, peer) = dashboard();
        remote.simulate_link_for_tests(ConnState::Disconnected, false);
        assert!(d.press(KeyCode::Char('X')).is_none());
        peer.reconnect();
        let mut replacement = pool_row(1);
        match case {
            "ended" => peer.snapshot(vec![]),
            "recycled" => {
                replacement.pool_session = Some("different-pool".into());
                peer.snapshot(vec![replacement]);
            }
            _ => {
                let (new, other) = test_support::connected(HostId("box".into()));
                other.snapshot(vec![replacement]);
                d.app.backends[1] = Backend::Remote(new);
            }
        }
        d.app.reload_sessions();
        assert_eq!(d.app.sessions.is_empty(), case == "ended");
        assert!(dispatch(&mut d).is_none());
        assert!(d.app.status_is_error, "{case}");
        assert!(
            d.app
                .status_msg
                .as_deref()
                .unwrap()
                .contains("Skipped queued close")
        );
        assert!(peer.is_empty());
    }
}

#[test]
fn wake_probe_defers_focus_and_rechecks_the_new_holder_before_stealing() {
    let _guard = bindings_file_guard();
    let (mut d, _, peer) = dashboard();
    let mut row = pool_row(1);
    row.flags.as_mut().unwrap().follow_up = true;
    peer.snapshot(vec![row.clone()]);
    d.app.reload_sessions();
    peer.set_recovery_active(true);
    assert!(d.press(KeyCode::Enter).is_none());
    assert!(d.app.is_follow_up(&d.app.selected_key().unwrap()));
    assert!(peer.is_empty());
    assert!(d.app.ready_deferred().is_none());
    row.attached = Some(true);
    peer.snapshot(vec![row]);
    d.app.reload_sessions();
    peer.set_recovery_active(false);
    assert!(dispatch(&mut d).is_none());
    assert!(d.app.confirmation.is_some());
    assert!(d.press(KeyCode::Esc).is_none());
    assert!(peer.is_empty());
}

#[test]
fn reconnect_rechecks_flag_intent_and_preserves_independent_host_actions() {
    let _guard = bindings_file_guard();
    let (mut d, remote, peer) = dashboard();
    remote.simulate_link_for_tests(ConnState::Disconnected, false);
    for c in ['p', 'i'] {
        assert!(d.press(KeyCode::Char(c)).is_none());
    }
    assert!(peer.is_empty());
    assert!(d.app.flags_of(&d.app.selected_key().unwrap()).is_default());
    let healthy = HostId("other".into());
    let (other, other_peer) = test_support::connected(healthy.clone());
    other_peer.snapshot(vec![pool_row(1)]);
    d.app.backends.push(Backend::Remote(other));
    d.app.reload_sessions();
    d.app.reselect(&(healthy.clone(), 1));
    assert!(
        matches!(d.press(KeyCode::Char('X')), Some(Action::KillSession { host, .. }) if host == healthy)
    );
    let mut updated = pool_row(1);
    updated.flags.as_mut().unwrap().pinned = true;
    updated.status = SessionStatus::Active;
    peer.reconnect();
    peer.snapshot(vec![updated]);
    d.app.reload_sessions();
    assert!(dispatch(&mut d).is_none(), "already pinned");
    assert!(dispatch(&mut d).is_none(), "newly busy");
    assert!(peer.is_empty());
    assert!(d.app.flags_of(&(HostId("box".into()), 1)).pinned);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap()
            .contains("only works on idle")
    );
}

#[test]
fn reconnect_sweep_waits_for_the_snapshot_and_defers_to_a_confirmed_restart() {
    let _guard = bindings_file_guard();
    let (mut d, remote, peer) = dashboard();
    let host = HostId("box".into());
    peer.snapshot(vec![pool_row(1), pool_row(2)]);
    d.app.reload_sessions();
    for i in [1, 2] {
        d.app.record_window_binding(
            host.clone(),
            format!("pool-{i}"),
            WindowId::from(i as u64),
            "original",
        );
    }
    remote.simulate_link_for_tests(ConnState::Disconnected, false);
    d.app.reselect(&(host.clone(), 1));
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('e'));
    assert!(d.app.confirmation.is_some());
    assert!(d.press(KeyCode::Char('y')).is_none());
    d.app.prune_detached_sessions(&Default::default());
    peer.reconnect();
    d.app.reload_sessions();
    assert!(d.app.pending_reattach.is_empty());
    peer.snapshot(vec![pool_row(1), pool_row(2)]);
    d.app.reload_sessions();
    assert_eq!(d.app.pending_reattach, [(host, "pool-2".into())]);
    assert!(
        matches!(dispatch(&mut d), Some(Action::RestartSession(spec))
        if spec.key == pool_row(1).key() && spec.window_id.is_none())
    );
}

#[test]
fn reconnect_defers_window_close_until_the_same_pool_reservation_returns() {
    use crate::app::ReportOrigin;
    use crate::state::DetachReport;
    let _guard = bindings_file_guard();
    for replaced in [false, true] {
        let (mut d, remote, peer) = dashboard();
        let host = HostId("box".into());
        d.app.on_window_close = crate::config::OnWindowClose::Close;
        d.app
            .record_window_binding(host.clone(), "pool-1".into(), WindowId::from(9), "original");
        remote.simulate_link_for_tests(ConnState::Disconnected, false);
        d.app.apply_detach_reports(
            vec![DetachReport {
                host: host.0.clone(),
                token: "pool-1".into(),
                attach_id: Some("original".into()),
                status: Some(129),
                held_secs: Some(10),
            }],
            ReportOrigin::Live,
        );
        let due = d.app.pending_session_close[0].due;
        assert!(d.app.take_due_session_closes(due).is_empty());
        assert!(
            d.app.next_session_close_due().is_none(),
            "avoid polling an expired timer"
        );
        peer.reconnect();
        d.app.reload_sessions();
        assert_eq!(d.app.sessions.len(), 1);
        assert!(d.app.take_due_session_closes(due).is_empty());
        let mut row = pool_row(1);
        if replaced {
            row.pool_session = Some("other-pool".into());
        }
        peer.snapshot(vec![row]);
        d.app.reload_sessions();
        assert!(d.app.pending_reattach.is_empty());
        let sent = d.app.take_due_session_closes(due);
        if replaced {
            assert!(sent.is_empty());
        } else {
            assert_eq!(sent, [(host, pool_row(1).key())]);
        }
        assert!(d.app.pending_session_close.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn reconnect_writes_the_requested_flag_once_and_preserves_other_new_flags() {
    use crate::protocol::ClientFrame;
    let (d, mut peer) = {
        let _guard = bindings_file_guard();
        let (mut d, remote, peer) = dashboard();
        remote.simulate_link_for_tests(ConnState::Disconnected, false);
        assert!(d.press(KeyCode::Char('p')).is_none());
        assert!(d.app.operations.is_empty());
        assert!(peer.is_empty());
        let mut updated = pool_row(1);
        updated.flags.as_mut().unwrap().follow_up = true;
        peer.reconnect();
        peer.snapshot(vec![updated]);
        d.app.reload_sessions();
        assert!(dispatch(&mut d).is_none());
        (d, peer)
    };
    let (frame, _reply) = tokio::time::timeout(std::time::Duration::from_secs(1), peer.recv())
        .await
        .expect("waiting for the deferred flag write");
    assert!(
        matches!(frame, ClientFrame::SetSessionFlags { key, flags, .. }
        if key == pool_row(1).key() && flags.pinned && flags.follow_up)
    );
    assert!(d.app.deferred.is_empty() && peer.is_empty());
    assert!(d.app.ready_deferred().is_none());
}
