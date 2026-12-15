use super::*;

fn local_with_agent() -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut current = snapshot();
    current.agents.push(agent("local", AgentStatus::Idle, 1));
    state.set_snapshot(Box::new(current));
    state.set_pane_surface(surface());
    state
}

fn mark_local(state: &mut ClientShellState) {
    let target = state
        .agent_unread_target(&ClientEndpointId::Local, "pane_1")
        .unwrap();
    assert!(state.mark_agent_unread(target));
}

fn local_status(state: &ClientShellState) -> AgentStatus {
    state.snapshot.as_ref().unwrap().agents[0].agent_status
}

#[test]
fn mark_agent_unread_binding_waits_for_refocus_and_stays_client_local() {
    let config: Config = toml::from_str("[keys]\nmark_agent_unread = 'prefix+u'").unwrap();
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&config));
    let mut current = snapshot();
    current.agents.push(agent("local", AgentStatus::Idle, 1));
    state.set_snapshot(Box::new(current.clone()));
    state.set_pane_surface(surface());
    let key = |c, modifiers| {
        RawInputEvent::Key(crate::input::TerminalKey::new(KeyCode::Char(c), modifiers))
    };
    let outcome = state.handle_raw_events(vec![
        key('b', KeyModifiers::CONTROL),
        key('u', KeyModifiers::NONE),
    ]);
    assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
    let marked = state.snapshot.as_ref().unwrap();
    assert_eq!(marked.agents[0].agent_status, AgentStatus::Done);
    assert_eq!(marked.tabs[0].agent_status, AgentStatus::Done);
    assert_eq!(marked.workspaces[0].agent_status, AgentStatus::Done);
    assert_eq!(
        state.endpoints[0].snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Done
    );

    // The same surface can be presented repeatedly or regain outer focus.
    state.set_pane_surface(surface());
    state.handle_raw_events(vec![
        RawInputEvent::OuterFocusLost,
        RawInputEvent::OuterFocusGained,
    ]);
    assert_eq!(
        state.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Done
    );

    // Another pane in the same split gets focus. The agent stays visible.
    current.revision = 2;
    current.focused_pane_id = Some("pane_2".into());
    current.agents[0].focused = false;
    state.set_snapshot(Box::new(current.clone()));
    let mut split = surface();
    split.projection_revision = 2;
    split.panes[0].focused = false;
    state.set_pane_surface(split);
    assert_eq!(
        state.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Done
    );

    current.revision = 3;
    current.focused_pane_id = Some("pane_1".into());
    current.agents[0].focused = true;
    state.set_snapshot(Box::new(current));
    assert_eq!(
        state.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Done
    );
    let mut focused = surface();
    focused.projection_revision = 3;
    state.set_pane_surface(focused);
    let viewed = state.snapshot.as_ref().unwrap();
    assert_eq!(viewed.agents[0].agent_status, AgentStatus::Idle);
    assert_eq!(viewed.tabs[0].agent_status, AgentStatus::Idle);
    assert_eq!(viewed.workspaces[0].agent_status, AgentStatus::Idle);
}

#[test]
fn mark_agent_unread_context_menu_does_not_activate_remote_or_touch_local_pane() {
    let (mut state, remote) = state_with_remote();
    let mut current = snapshot();
    current.agents.push(agent("local", AgentStatus::Idle, 1));
    state.set_snapshot(Box::new(current.clone()));
    current.boot_id = "remote-boot".into();
    current.agents[0].name = Some("remote".into());
    state.set_endpoint_snapshot(&remote, Box::new(current));
    state.compose(112, 32).unwrap();
    let row = state
        .hits
        .endpoint_agents
        .iter()
        .find(|(_, id, _)| id == &remote)
        .unwrap()
        .0;
    let click = |button, rect: Rect| {
        RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(button),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };
    let open = state.handle_raw_events(vec![click(MouseButton::Right, row)]);
    assert!(open.actions.is_empty());
    let Some(ClientShellOverlay::ContextMenu(menu)) = &state.overlay else {
        panic!("expected agent menu");
    };
    assert_eq!(menu.items()[0].label, "Mark as unread");
    state.compose(112, 32).unwrap();
    let item = state.hits.context_menu_rows[0].0;
    let outcome = state.handle_raw_events(vec![click(MouseButton::Left, item)]);
    assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
    assert_eq!(state.active_endpoint_id, ClientEndpointId::Local);
    assert_eq!(
        state.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Idle
    );
    mark_local(&mut state);
    assert!(state.activate_endpoint_projection(&remote));
    assert_eq!(
        state.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Done
    );
    let mut frame = surface();
    frame.boot_id = "remote-boot".into();
    state.set_pane_surface(frame);
    assert_eq!(local_status(&state), AgentStatus::Idle);
    assert!(state.activate_endpoint_projection(&ClientEndpointId::Local));
    assert_eq!(local_status(&state), AgentStatus::Done);
    state.set_pane_surface(surface());
    assert_eq!(local_status(&state), AgentStatus::Idle);
}

#[test]
fn unread_expires_with_the_agent_or_turn_and_rejects_stale_actions() {
    for next in [
        AgentStatus::Working,
        AgentStatus::Blocked,
        AgentStatus::Unknown,
        AgentStatus::Idle,
    ] {
        let mut state = local_with_agent();
        let stale = state
            .agent_unread_target(&ClientEndpointId::Local, "pane_1")
            .unwrap();
        mark_local(&mut state);
        assert!(state
            .agent_unread_target(&ClientEndpointId::Local, "pane_1")
            .is_none());
        let mut update = snapshot();
        update.revision = 2;
        update.agents.push(agent("local", next, 2));
        state.set_snapshot(Box::new(update.clone()));
        assert!(!state.mark_agent_unread(stale));
        assert_eq!(local_status(&state), next);
        assert_eq!(
            state
                .agent_unread_target(&ClientEndpointId::Local, "pane_1")
                .is_some(),
            next == AgentStatus::Idle
        );
        if next == AgentStatus::Working {
            update.revision = 3;
            update.agents[0] = agent("local", AgentStatus::Idle, 3);
            state.set_snapshot(Box::new(update));
            assert_eq!(local_status(&state), AgentStatus::Done);
            assert!(!state.endpoints[0]
                .agent_presentation
                .completion_seen(&state.snapshot.as_ref().unwrap().agents[0]));
        }
    }
    for replacement in ["exit", "reboot", "different agent"] {
        let mut state = local_with_agent();
        mark_local(&mut state);
        let mut update = snapshot();
        update.revision = 2;
        if replacement == "exit" {
            state.set_snapshot(Box::new(update.clone()));
            update.revision += 1;
        }
        if replacement == "reboot" {
            update.boot_id = "new boot".into();
        }
        update.agents.push(agent("local", AgentStatus::Idle, 1));
        if replacement == "different agent" {
            update.agents[0].agent = Some("other".into());
        }
        state.set_snapshot(Box::new(update));
        assert_eq!(local_status(&state), AgentStatus::Idle, "{replacement}");
    }
}

#[test]
fn manual_unread_is_visible_to_seen_filters_without_replaying_finished_effects() {
    use crate::api::schema::{
        AgentViewBuiltinField, AgentViewField, AgentViewFilter, AgentViewValue,
    };

    let (mut state, remote) = state_with_remote();
    let mut current = snapshot();
    current.boot_id = "remote-boot".into();
    current.agents.push(agent("remote", AgentStatus::Idle, 1));
    state.set_endpoint_snapshot(&remote, Box::new(current));
    let mut view = current_workspace_view();
    view.filter = Some(AgentViewFilter::Eq {
        field: AgentViewField::Builtin(AgentViewBuiltinField::Seen),
        value: AgentViewValue::Bool(false),
    });
    state.set_test_endpoint_agent_view(&ClientEndpointId::Local, Some(view));
    state.compose(112, 32).unwrap();
    assert!(state.hits.endpoint_agents.is_empty());
    let target = state.agent_unread_target(&remote, "pane_1").unwrap();
    assert!(state.mark_agent_unread(target));
    state.compose(112, 32).unwrap();
    assert_eq!(state.hits.endpoint_agents[0].1, remote);
    state.config.toast_delay_seconds = 0;
    state.config.toast_delivery = crate::config::ToastDelivery::Herdr;
    let (effects, repaint) = state.receive_notification(
        &remote,
        SemanticNotification {
            kind: SemanticNotificationKind::Finished,
            title: "finished".into(),
            body: None,
            sound: Some(SemanticNotificationSound::Done),
            agent: None,
            workspace_id: Some("ws_1".into()),
            tab_id: Some("tab_1".into()),
            pane_id: Some("pane_1".into()),
            position: None,
        },
        std::time::Instant::now(),
    );
    assert!(effects.is_empty() && !repaint);
    assert!(state.visible_notification.is_none());
}
