use super::*;
use crate::{
    agent::AgentKind,
    backend::{Backend, RemoteBackend},
    state::HostId,
};

fn with_hosts(count: usize, width: u16, height: u16) -> TestDashboard {
    let mut d = TestDashboard::new(width, height);
    d.app.recent_cwds = vec!["~/project".into()];
    for i in 1..count {
        let host = HostId(format!("host-{i:02}"));
        d.app
            .backends
            .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
                host.clone(),
                vec![],
            )));
        d.app
            .recent_dirs_cache
            .insert(host, vec!["~/other".into(), "~/project".into()]);
    }
    d
}

#[test]
fn inline_settings_follow_preferences_and_advance_without_eating_path_keys() {
    let mut d = with_hosts(3, 120, 24);
    d.app.agent_order = vec![
        (AgentKind::Kimi, false),
        (AgentKind::Codex, true),
        (AgentKind::Claude, true),
    ];
    d.app.new_session_agent = AgentKind::Codex;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.app.extra_prefs.host_order = Some(vec!["host-02".into(), "local".into(), "host-01".into()]);
    d.press(KeyCode::Char('O'));
    for c in "qw12".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press_ctrl(KeyCode::Char('o'));
    assert!(d.app.launch_options.is_none());
    assert_eq!(d.app.launcher.focus, Some(0));
    d.press_ctrl(KeyCode::Char('o'));
    assert_eq!(d.app.launcher.focus, None);
    assert_eq!(picker_input_text(&d.app), "qw12");
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('w'));
    assert_eq!(d.app.launcher.focus, Some(1));
    let out = d.render();
    assert!(
        out.contains("q ⬡ Codex") && out.contains("w ✳ Claude") && !out.contains("Kimi"),
        "{out}"
    );
    d.press(KeyCode::Char('w'));
    assert_eq!(d.app.launcher.focus, None);
    assert_eq!(picker_input_text(&d.app), "qw12");
    assert!(
        matches!(&d.app.picker.as_ref().unwrap().kind,super::super::PickerKind::Workdir{agent:AgentKind::Claude,host,..} if host.is_local())
    );
    assert_eq!(d.app.new_session_agent, AgentKind::Codex);
}

#[test]
fn settings_page_reaches_last_host_and_restores_each_search() {
    let mut d = with_hosts(30, 120, 24);
    d.press(KeyCode::Char('O'));
    d.press(KeyCode::Char('p'));
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('1'));
    for _ in 0..30 {
        let out = d.render();
        if let Some((before, _)) = out.split_once(" host-29") {
            d.press(KeyCode::Char(before.chars().last().unwrap()));
            break;
        }
        d.press(KeyCode::Char(']'));
    }
    assert!(
        matches!(&d.app.picker.as_ref().unwrap().kind,super::super::PickerKind::Workdir{host,..} if host.0=="host-29")
    );
    assert_eq!(picker_input_text(&d.app), "");
    assert_eq!(d.app.launcher.focus, Some(1));
    d.press(KeyCode::Esc);
    d.press_ctrl(KeyCode::Char('h'));
    assert_eq!(picker_input_text(&d.app), "p");
}

#[test]
fn settings_enter_launches_highlight_and_esc_returns_to_search() {
    let mut d = with_hosts(1, 80, 24);
    d.app.recent_cwds.push("~/other".into());
    d.press(KeyCode::Char('O'));
    d.press(KeyCode::Down);
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Picker);
    d.press_ctrl(KeyCode::Char('o'));
    assert!(
        matches!(d.press(KeyCode::Enter),Some(Action::NewSessionSplit{cwd,..}) if cwd=="~/other")
    );
}

#[test]
fn catalog_choices_advance_and_only_explicit_ids_reach_launch() {
    let mut d = with_hosts(1, 120, 24);
    d.press(KeyCode::Char('O'));
    d.app.launcher.catalog = serde_json::from_value(serde_json::json!({
        "models":[{"id":"standard-v1","label":"Standard","efforts":["low","high"]},
                  {"id":"fast-v2","label":"Fast","efforts":["low"]}]
    }))
    .unwrap();
    d.render();
    d.press_ctrl(KeyCode::Char('o'));
    for c in "3we".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(d.app.launcher.focus, None);
    assert_eq!(d.app.launcher.options.effort.as_deref(), Some("high"));
    d.press_ctrl(KeyCode::Char('o'));
    for c in "3e".chars() {
        d.press(KeyCode::Char(c));
    }
    assert!(d.app.launcher.options.effort.is_none());
    assert_eq!(d.app.launcher.focus, Some(3));
    d.press(KeyCode::Char('w'));
    assert!(
        matches!(d.press(KeyCode::Enter),Some(Action::NewSessionSplit{options,..}) if options.model.as_deref()==Some("fast-v2") && options.effort.as_deref()==Some("low"))
    );
    d.press(KeyCode::Char('O'));
    assert_eq!(d.app.launcher.options, Default::default());
}

#[tokio::test(start_paused = true)]
async fn stale_completions_cannot_replace_a_newer_search() {
    use crate::backend::test_support;
    use cm_core::protocol::{ClientFrame, ServerFrame};
    let mut d = TestDashboard::new(100, 24);
    let host = HostId("build".into());
    let (remote, mut peer) = test_support::connected(host.clone());
    d.app.backends.push(Backend::Remote(remote));
    d.app.extra_prefs.host_order = Some(vec![host.0.clone()]);
    d.app.recent_dirs_cache.insert(host, vec!["~/apple".into()]);
    d.press(KeyCode::Char('O'));
    d.press(KeyCode::Char('a'));
    let (ClientFrame::CompletePath { req_id: old, .. }, late) = peer.recv().await else {
        panic!("expected first lookup")
    };
    d.press(KeyCode::Char('p'));
    let (ClientFrame::CompletePath { req_id, prefix }, reply) = peer.recv().await else {
        panic!("expected second lookup")
    };
    assert_eq!(prefix, "~/ap");
    assert!(d.render().contains("Loading…"));
    reply
        .send(ServerFrame::PathCompletions {
            req_id,
            matches: vec!["~/apple/".into(), "~/apricot/".into()],
        })
        .unwrap();
    let _ = late.send(ServerFrame::PathCompletions {
        req_id: old,
        matches: vec!["~/ap-old/".into()],
    });
    tokio::task::yield_now().await;
    d.app.poll_operations();
    assert!(!d.render().contains("Loading…"));
    assert_eq!(workdir_highlighted(&d.app), "~/apple");
    assert_eq!(workdir_visible_paths(&d.app), ["~/apple", "~/apricot"]);
}

#[tokio::test(start_paused = true)]
async fn tab_narrows_remote_matches_locally_until_the_next_component() {
    use cm_core::protocol::{ClientFrame, ServerFrame};
    let mut d = TestDashboard::new(100, 24);
    let host = HostId("build".into());
    let (remote, mut peer) = crate::backend::test_support::connected(host.clone());
    d.app.backends.push(Backend::Remote(remote));
    d.app.extra_prefs.host_order = Some(vec![host.0.clone()]);
    d.app.recent_dirs_cache.insert(host, vec!["/a/b".into()]);
    d.press(KeyCode::Char('O'));
    for c in "/a/b".chars() {
        d.press(KeyCode::Char(c));
    }
    assert!(workdir_visible_paths(&d.app).is_empty());
    let (ClientFrame::CompletePath { req_id, prefix }, reply) = peer.recv().await else {
        panic!("expected prefix lookup")
    };
    assert_eq!(prefix, "/a/b");
    reply
        .send(ServerFrame::PathCompletions {
            req_id,
            matches: vec!["/a/bar/".into(), "/a/beta/".into()],
        })
        .unwrap();
    tokio::task::yield_now().await;
    d.app.poll_operations();
    assert_eq!(workdir_visible_paths(&d.app), ["/a/bar", "/a/beta"]);
    d.press(KeyCode::Char('e'));
    assert_eq!(workdir_visible_paths(&d.app), ["/a/beta"]);
    d.press(KeyCode::Char('z'));
    assert!(workdir_visible_paths(&d.app).is_empty());
    d.press(KeyCode::Backspace);
    assert_eq!(workdir_visible_paths(&d.app), ["/a/beta"]);
    assert!(d.app.operations.is_empty());
    assert!(peer.is_empty());
    d.press(KeyCode::Tab);
    assert_eq!(picker_input_text(&d.app), "/a/beta/");
    let (ClientFrame::CompletePath { prefix, .. }, _) = peer.recv().await else {
        panic!("expected child lookup")
    };
    assert_eq!(prefix, "/a/beta/");
}

#[tokio::test(start_paused = true)]
async fn empty_remote_listing_requires_confirmation_and_excludes_hidden_names() {
    use cm_core::protocol::{ClientFrame, ServerFrame};
    for exists in [true, false] {
        let mut d = TestDashboard::new(100, 24);
        let host = HostId("build".into());
        let (remote, mut peer) = crate::backend::test_support::connected(host.clone());
        d.app.backends.push(Backend::Remote(remote));
        d.app.extra_prefs.host_order = Some(vec![host.0.clone()]);
        d.app.recent_dirs_cache.insert(host, vec!["~/repo".into()]);
        d.press(KeyCode::Char('O'));
        d.press(KeyCode::Tab);
        let (ClientFrame::CompletePath { req_id, prefix }, reply) = peer.recv().await else {
            panic!("expected directory listing")
        };
        assert_eq!(prefix, "~/repo/");
        reply
            .send(ServerFrame::PathCompletions {
                req_id,
                matches: vec![],
            })
            .unwrap();
        let (ClientFrame::CheckDir { req_id, path }, reply) = peer.recv().await else {
            panic!("expected directory check")
        };
        assert_eq!(path, prefix);
        reply
            .send(ServerFrame::DirChecked { req_id, exists })
            .unwrap();
        tokio::task::yield_now().await;
        d.app.poll_operations();
        assert!(d.app.operations.is_empty());
        assert_eq!(workdir_visible_paths(&d.app).len(), usize::from(exists));

        d.press(KeyCode::Char('.'));
        let (ClientFrame::CompletePath { prefix, .. }, _) = peer.recv().await else {
            panic!("expected hidden directory lookup")
        };
        assert_eq!(prefix, "~/repo/.");
    }
}

#[test]
fn long_directory_siblings_stay_distinguishable_in_split_view() {
    let mut d = with_hosts(1, 120, 24);
    let base = "~/workspace/a-very-long-project-directory/packages/";
    d.app.recent_cwds = vec![format!("{base}alpha"), format!("{base}beta")];
    d.press(KeyCode::Char('O'));
    let out = d.render();
    assert!(
        ["alpha", "beta"].iter().all(|name| out
            .lines()
            .any(|line| line.contains(name) && line.contains(base))),
        "{out}"
    );
    d.press(KeyCode::Down);
    d.press_ctrl(KeyCode::Char('l'));
    assert_eq!(picker_input_text(&d.app), base.trim_end_matches('/'));
}

#[test]
fn inventory_keeps_preference_order_and_never_silently_retargets() {
    let mut d = with_hosts(1, 100, 24);
    d.app.new_session_agent = AgentKind::Pi;
    d.app.agent_order = vec![
        (AgentKind::Claude, true),
        (AgentKind::Codex, true),
        (AgentKind::Pi, true),
        (AgentKind::Kimi, false),
    ];
    d.press(KeyCode::Char('O'));
    let inventory = std::sync::Arc::<crate::backend::tower_remote::Inventory>::new(
        serde_json::from_value(serde_json::json!({"harnesses":[
            {"harness":"codex","models":[{"id":"sample","label":"Sample","efforts":["high"]}]},
            {"harness":"claude-code","models":[]},
            {"harness":"kimi","models":[]}
        ]}))
        .unwrap(),
    );
    d.app.use_inventory(AgentKind::Pi, inventory.clone());
    assert_eq!(
        d.app.enabled_harnesses(),
        [AgentKind::Claude, AgentKind::Codex]
    );
    assert!(d.press(KeyCode::Enter).is_none());
    assert!(d.render().contains("Harness unavailable"));
    d.app.select_harness(AgentKind::Claude);
    d.app.use_inventory(AgentKind::Claude, inventory.clone());
    let view = d.render();
    for row in ["Model", "Effort"] {
        let line = view.lines().find(|line| line.contains(row)).unwrap();
        assert_eq!(
            line.split_once(row)
                .unwrap()
                .1
                .split('│')
                .next()
                .unwrap()
                .trim(),
            "Default",
            "{view}"
        );
    }
    d.app.select_harness(AgentKind::Codex);
    d.app.use_inventory(AgentKind::Codex, inventory);
    let view = d.render();
    assert!(
        view.contains("Sample") && view.contains("choose a model first"),
        "{view}"
    );
}

#[test]
fn tab_completes_the_highlighted_path_without_leaving_search() {
    let mut d = with_hosts(1, 80, 24);
    d.app.recent_cwds = vec!["~/projects/hovo/".into()];
    d.press(KeyCode::Char('O'));
    for c in "~/projects/".chars() {
        d.press(KeyCode::Char(c));
    }
    if workdir_highlighted(&d.app).trim_end_matches('/') != "~/projects/hovo" {
        d.press(KeyCode::Down);
    }
    d.press(KeyCode::Tab);
    assert_eq!(picker_input_text(&d.app), "~/projects/hovo/");
    assert_eq!(d.app.launcher.focus, None);
}

#[tokio::test(start_paused = true)]
async fn repeated_tab_keeps_pending_and_completed_remote_suggestions() {
    use cm_core::protocol::{ClientFrame, ServerFrame};
    let mut d = TestDashboard::new(100, 24);
    let host = HostId("build".into());
    let (remote, mut peer) = crate::backend::test_support::connected(host.clone());
    d.app.backends.push(Backend::Remote(remote));
    d.app.extra_prefs.host_order = Some(vec![host.0.clone()]);
    d.app
        .recent_dirs_cache
        .insert(host, vec!["~/projects".into()]);
    d.press(KeyCode::Char('O'));
    d.press(KeyCode::Tab);
    let (ClientFrame::CompletePath { req_id, .. }, reply) = peer.recv().await else {
        panic!("expected directory lookup")
    };
    assert_eq!(picker_input_text(&d.app), "~/projects/");
    d.press(KeyCode::Tab);
    reply
        .send(ServerFrame::PathCompletions {
            req_id,
            matches: vec!["~/projects/hovo/".into()],
        })
        .unwrap();
    tokio::task::yield_now().await;
    d.app.poll_operations();
    d.press(KeyCode::Tab);
    assert_eq!(
        workdir_visible_paths(&d.app),
        ["~/projects", "~/projects/hovo"]
    );
    assert!(
        d.app.operations.is_empty(),
        "unchanged path scheduled another lookup"
    );
    assert!(peer.is_empty());
}

#[test]
fn directory_keys_follow_six_visible_rows_and_focus_host() {
    let mut d = with_hosts(3, 110, 24);
    d.app.recent_cwds = (1..=9).map(|i| format!("~/folder-{i}")).collect();
    d.press(KeyCode::Char('O'));
    let out = d.render();
    assert!(
        out.contains("6  folder-6") && !out.contains("folder-7"),
        "{out}"
    );
    let mut lines = out.lines().skip_while(|line| !line.contains("6  folder-6"));
    lines.next();
    assert!(
        lines
            .next()
            .unwrap()
            .split('│')
            .nth(1)
            .unwrap()
            .trim()
            .is_empty(),
        "{out}"
    );
    assert!(lines.next().unwrap().contains("Settings"), "{out}");
    for _ in 0..7 {
        d.press(KeyCode::Down);
    }
    d.press_ctrl(KeyCode::Char('o'));
    let out = d.render();
    d.press_ctrl(KeyCode::Char('o'));
    assert!(
        out.contains("1  folder-3") && out.contains("6  folder-8"),
        "{out}"
    );
    d.press_ctrl(KeyCode::Char('2'));
    assert_eq!(d.app.launcher.focus, Some(0));
    assert_eq!(workdir_highlighted(&d.app), "~/folder-4");
    assert!(
        matches!(d.press(KeyCode::Enter),Some(Action::NewSessionSplit{cwd,..}) if cwd=="~/folder-4")
    );
}

#[test]
fn model_visibility_persists_by_harness_and_can_restore_hidden_choices() {
    let mut d = with_hosts(3, 100, 24);
    let dir = tempfile::tempdir().unwrap();
    d.app.dashboard_state = super::super::dashboard_state::DashboardState::new(
        dir.path().join("dashboard-overrides.json"),
        env!("CARGO_PKG_VERSION"),
    );
    d.app.new_session_agent = AgentKind::Codex;
    d.press(KeyCode::Char('O'));
    let inv=std::sync::Arc::new(serde_json::from_value(serde_json::json!({"harnesses":[
        {"harness":"codex","models":[{"id":"old","label":"Legacy","efforts":["low","high"]},{"id":"new","label":"Modern"}]}
    ]})).unwrap());
    d.app.use_inventory(AgentKind::Codex, inv);
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('3'));
    d.press(KeyCode::Char('w'));
    d.press(KeyCode::Char('m'));
    assert!(d.render().contains("Model visibility"));
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(d.app.launcher.options.model.is_none());
    assert!(!d.render().contains("Legacy"));
    d.app.extra_prefs = Default::default();
    d.app.load_overrides();
    assert!(d.app.extra_prefs.model_hidden(AgentKind::Codex, "old"));
    assert!(!d.app.extra_prefs.model_hidden(AgentKind::Claude, "old"));
    d.press(KeyCode::Char('m'));
    d.press(KeyCode::Char('r'));
    d.press(KeyCode::Esc);
    assert!(d.render().contains("Legacy"));
}

#[test]
fn settings_navigation_changes_choices_without_advancing_and_tracks_pages() {
    let mut d = with_hosts(17, 80, 24);
    d.app.agent_order = vec![(AgentKind::Claude, true), (AgentKind::Codex, true)];
    d.press(KeyCode::Char('O'));
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('h'));
    assert!(launcher_selection(&mut d, "host-16"));
    d.press(KeyCode::Char('l'));
    assert!(launcher_selection(&mut d, "local"));
    d.press_ctrl(KeyCode::Char('f'));
    assert!(launcher_selection(&mut d, "host-01"));
    d.press_ctrl(KeyCode::Char('b'));
    assert!(launcher_selection(&mut d, "local"));
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Right);
    assert!(launcher_selection(&mut d, "Codex"));
    d.press(KeyCode::Left);
    assert!(launcher_selection(&mut d, "Claude"));
    d.press(KeyCode::Char('k'));
    assert_eq!(d.app.launcher.focus, Some(0));
    d.press_ctrl(KeyCode::Char('n'));
    assert_eq!(d.app.launcher.focus, Some(1));
    d.press_ctrl(KeyCode::Char('p'));
    assert_eq!(d.app.launcher.focus, Some(0));
    d.press(KeyCode::Up);
    assert_eq!(d.app.launcher.focus, Some(3));
    d.press(KeyCode::Down);
    assert_eq!(d.app.launcher.focus, Some(0));
}

#[test]
fn launcher_focus_moves_without_shifting_labels_or_directory_numbers() {
    use ratatui::style::Color;
    let mut d = with_hosts(2, 100, 24);
    d.app.agent_order = vec![(AgentKind::Claude, true), (AgentKind::Codex, true)];
    d.press(KeyCode::Char('O'));
    let out = d.render();
    assert!(
        !out.contains("1 Host") && out.contains("1  project") && !out.contains("q local"),
        "{out}"
    );
    let buf = d.terminal.backend().buffer();
    let pos = |buf: &ratatui::buffer::Buffer| {
        ["project", "host-01", "Harness"].map(|s| find_cell(buf, s).unwrap())
    };
    let initial = pos(buf);
    let highlight = crate::config::get().colors.picker.highlight_bg;
    assert_eq!(buf[initial[0]].bg, highlight);
    assert_eq!(buf[find_cell(buf, "1  project").unwrap()].fg, Color::Yellow);
    assert_eq!(
        buf[find_cell(buf, "Ctrl-o settings").unwrap()].fg,
        Color::Yellow
    );
    d.press_ctrl(KeyCode::Char('o'));
    let out = d.render();
    assert!(!out.contains("q ✳ Claude"), "{out}");
    let buf = d.terminal.backend().buffer();
    assert_eq!(pos(buf), initial);
    assert_ne!(buf[initial[0]].bg, highlight);
    assert_eq!(buf[initial[1]].bg, highlight);
    assert!(
        out.contains("• 1  project") && out.contains("› 1 Host"),
        "{out}"
    );
    for s in ["1 Host", "2 Harness", "q local", "1  project"] {
        assert_eq!(buf[find_cell(buf, s).unwrap()].fg, Color::Yellow, "{out}");
    }
    d.press(KeyCode::Down);
    let out = d.render();
    assert_eq!(pos(d.terminal.backend().buffer()), initial);
    assert!(
        out.contains("q ✳ Claude") && !out.contains("q local"),
        "{out}"
    );
}

#[test]
fn claude_navigation_keeps_the_versioned_model_and_effort() {
    let mut d = with_hosts(1, 80, 24);
    d.app.new_session_agent = AgentKind::Claude;
    d.press(KeyCode::Char('O'));
    d.app.use_inventory(
        AgentKind::Claude,
        std::sync::Arc::new(
            serde_json::from_value(serde_json::json!({"harnesses":[
                {"harness":"claude-code","models":[
                    {"id":"claude-opus-5-5","label":"Opus 5.5"},
                    {"id":"claude-fable-5-2","label":"Fable 5.2","efforts":["high","xhigh"]},
                    {"id":"claude-sonnet-5-5","label":"Sonnet 5.5"},
                    {"id":"claude-haiku-5-5","label":"Haiku 5.5"}
                ]}
            ]}))
            .unwrap(),
        ),
    );
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('3'));
    d.press(KeyCode::Char('l'));
    d.press_ctrl(KeyCode::Char('f'));
    assert_eq!(d.app.launcher.focus, Some(2));
    assert!(launcher_selection(&mut d, "Fable 5.2"));
    d.press(KeyCode::Down);
    d.press(KeyCode::Left);
    assert_eq!(d.app.launcher.focus, Some(3));
    assert!(launcher_selection(&mut d, "xhigh"));
    assert!(
        matches!(d.press(KeyCode::Enter),Some(Action::NewSessionSplit{options,..}) if options.model.as_deref()==Some("claude-fable-5-2") && options.effort.as_deref()==Some("xhigh"))
    );
}

fn focused_claude(model: &str, effort: &str) -> TestDashboard {
    let mut d = with_hosts(2, 100, 24);
    let mut row = session(1, "/home/test/project", SessionStatus::Idle);
    row.model = Some(model.into());
    row.effort = Some(effort.into());
    d.set_sessions(vec![row]);
    d.press(KeyCode::Char('O'));
    d
}

fn claude_catalog() -> std::sync::Arc<crate::backend::tower_remote::Inventory> {
    std::sync::Arc::new(
        serde_json::from_value(serde_json::json!({"harnesses":[
            {"harness":"claude-code","models":[
                {"id":"claude-opus-5-5","label":"Opus 5.5","efforts":["high"]},
                {"id":"claude-fable-5-2","label":"Fable 5.2","efforts":["high","xhigh"]}
            ]}
        ]}))
        .unwrap(),
    )
}

#[test]
fn opening_row_is_matched_once_even_when_the_dashboard_changes() {
    let mut d = focused_claude("claude-fable-5-2[1m]", "xhigh");
    d.set_sessions(vec![session(2, "/home/test/other", SessionStatus::Idle)]);
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert!(launcher_selection(&mut d, "Fable 5.2"));
    assert!(launcher_selection(&mut d, "xhigh"));
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('3'));
    d.press(KeyCode::Left);
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert!(launcher_selection(&mut d, "Opus 5.5"));
    assert!(d.app.launcher.options.effort.is_none());
}

#[test]
fn preselection_only_uses_visible_supported_choices_on_the_original_target() {
    let mut d = focused_claude("claude-opus-5-5", "xhigh");
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert_eq!(
        d.app.launcher.options.model.as_deref(),
        Some("claude-opus-5-5")
    );
    assert!(d.app.launcher.options.effort.is_none());

    let mut d = focused_claude("unavailable", "high");
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert_eq!(d.app.launcher.options, Default::default());

    let mut d = focused_claude("claude-opus-5-5", "high");
    d.app.extra_prefs =
        serde_json::from_value(serde_json::json!({"hidden_models":{"claude":["claude-opus-5-5"]}}))
            .unwrap();
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert_eq!(d.app.launcher.options, Default::default());

    let mut d = focused_claude("claude-opus-5-5", "high");
    d.press_ctrl(KeyCode::Char('h'));
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert_eq!(d.app.launcher.options, Default::default());
}

#[test]
fn switching_hosts_silently_resets_model_and_effort() {
    let mut d = focused_claude("claude-opus-5-5", "high");
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    assert_eq!(d.app.launcher.options.effort.as_deref(), Some("high"));

    d.press_ctrl(KeyCode::Char('h'));
    assert_eq!(d.app.launcher.options, Default::default());
    assert!(d.app.picker.as_ref().unwrap().picker.error.is_none());
}

#[test]
fn quick_enter_waits_for_the_catalog_and_further_input_cancels_it() {
    let mut d = focused_claude("claude-fable-5-2", "high");
    d.app.launcher.loading = true;
    assert!(d.press(KeyCode::Enter).is_none());
    d.app
        .finish_catalog(AgentKind::Claude, Some(claude_catalog()));
    assert!(
        matches!(d.app.pending_actions.pop_front(),Some(Action::NewSessionSplit{options,..})
        if options.model.as_deref()==Some("claude-fable-5-2") && options.effort.as_deref()==Some("high"))
    );

    let mut d = focused_claude("claude-fable-5-2", "high");
    d.app.launcher.loading = true;
    assert!(d.press(KeyCode::Enter).is_none());
    d.press_ctrl(KeyCode::Char('o'));
    d.app
        .finish_catalog(AgentKind::Claude, Some(claude_catalog()));
    assert!(d.app.pending_actions.is_empty());
    assert_eq!(d.app.input_mode, InputMode::Picker);
}

#[test]
fn direct_cycles_preserve_search_and_focus_and_wrap_through_default() {
    let mut d = focused_claude("claude-fable-5-2", "xhigh");
    d.app.use_inventory(AgentKind::Claude, claude_catalog());
    d.press(KeyCode::Char('p'));
    let path = workdir_highlighted(&d.app);
    let view = d.render();
    assert!(
        view.contains("Ctrl-y model") && view.contains("Ctrl-r effort"),
        "{view}"
    );
    d.press_ctrl(KeyCode::Char('r'));
    assert!(d.app.launcher.options.effort.is_none());
    d.press_ctrl(KeyCode::Char('r'));
    assert_eq!(d.app.launcher.options.effort.as_deref(), Some("high"));
    d.press_ctrl(KeyCode::Char('y'));
    assert_eq!(d.app.launcher.options, Default::default());
    assert!(!d.render().contains("Ctrl-r effort"));
    d.press_ctrl(KeyCode::Char('r'));
    assert_eq!(d.app.launcher.options, Default::default());
    d.press_ctrl(KeyCode::Char('y'));
    assert_eq!(
        d.app.launcher.options.model.as_deref(),
        Some("claude-opus-5-5")
    );
    assert_eq!(picker_input_text(&d.app), "p");
    assert_eq!(workdir_highlighted(&d.app), path);
    assert_eq!(d.app.launcher.focus, None);
    d.press_ctrl(KeyCode::Char('o'));
    d.press_ctrl(KeyCode::Char('r'));
    d.press_ctrl(KeyCode::Char('y'));
    assert_eq!(d.app.launcher.focus, Some(0));
    assert!(
        matches!(d.press(KeyCode::Enter), Some(Action::NewSessionSplit{options,..})
        if options.model.as_deref()==Some("claude-fable-5-2") && options.effort.as_deref()==Some("high"))
    );
}

#[test]
fn narrow_launcher_disambiguates_duplicate_names_and_launches_full_path() {
    let mut d = with_hosts(1, 64, 18);
    let base = "~/a-long-common-directory/workspaces";
    let tail = "packages/shared/components/frontend/modules/界面";
    let west = format!("{base}/west/{tail}");
    d.app.recent_cwds = vec![format!("{base}/east/{tail}"), west.clone(), "/".into()];
    d.press(KeyCode::Char('O'));
    let out = d.render();
    let buf = d.terminal.backend().buffer();
    let (x, y) = find_cell(buf, "east/").unwrap();
    assert_eq!(find_cell(buf, "west/"), Some((x, y + 1)), "{out}");
    for row in [y, y + 1] {
        // Each wide character occupies two terminal cells.
        assert_eq!(buf[(7, row)].symbol(), "界");
        assert_eq!(buf[(9, row)].symbol(), "面");
        assert_eq!(buf[(63, row)].symbol(), "│");
    }
    assert!(
        out.contains("3  /") && out.contains("Enter launch"),
        "{out}"
    );
    d.press_ctrl(KeyCode::Char('2'));
    assert!(
        matches!(d.press(KeyCode::Enter), Some(Action::NewSessionSplit { cwd, .. }) if cwd == west)
    );
}

#[test]
fn short_launcher_numbers_only_visible_results() {
    for (height, rows) in [(18, 6), (16, 6), (14, 4)] {
        let mut d = with_hosts(1, 64, height);
        d.app.recent_cwds = (1..=8).map(|i| format!("~/dir-{i}")).collect();
        d.press(KeyCode::Char('O'));
        let out = d.render();
        assert!(
            out.contains(&format!("{rows}  dir-{rows}"))
                && !out.contains(&format!("dir-{}", rows + 1)),
            "{out}"
        );
        if rows < 6 {
            d.press_ctrl(KeyCode::Char('6'));
            assert_eq!(d.app.launcher.focus, None);
        }
        d.press_ctrl(KeyCode::Char(char::from_digit(rows, 10).unwrap()));
        assert_eq!(workdir_highlighted(&d.app), format!("~/dir-{rows}"));
    }
}
