use super::*;
use crate::api::schema::Method;

fn local(status: AgentStatus, split: bool) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.config.confirm_close = true;
    let mut current = snapshot();
    let mut row = agent("selected", status, 1);
    if split {
        let mut other = current.panes[0].clone();
        other.pane_id = "pane_2".into();
        other.focused = false;
        row.pane_id = other.pane_id.clone();
        row.focused = false;
        current.panes.push(other);
    }
    current.agents.push(row);
    state.set_snapshot(Box::new(current));
    state.set_pane_surface(surface());
    state
}

fn click(state: &mut ClientShellState, button: MouseButton, rect: Rect) -> ClientShellInput {
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(button),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::empty(),
    })])
}

fn menu_labels(state: &ClientShellState) -> Vec<&'static str> {
    let Some(ClientShellOverlay::ContextMenu(menu)) = &state.overlay else {
        panic!("expected agent menu");
    };
    menu.items().iter().map(|item| item.label).collect()
}

fn open(state: &mut ClientShellState, label: &str) -> usize {
    state.compose(112, 32).unwrap();
    let row = state.hits.agents[0].0;
    let outcome = click(state, MouseButton::Right, row);
    assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
    state.compose(112, 32).unwrap();
    menu_labels(state)
        .iter()
        .position(|item| *item == label)
        .unwrap()
}

fn select(state: &mut ClientShellState, label: &str) -> ClientShellInput {
    let index = open(state, label);
    let row = state.hits.context_menu_rows[index].0;
    click(state, MouseButton::Left, row)
}

fn method(outcome: &ClientShellInput) -> &Method {
    assert!(outcome.requests.is_empty());
    let [ClientShellAction::Endpoint { request, .. }] = &outcome.actions[..] else {
        panic!("expected a single endpoint action");
    };
    &request.method
}

#[test]
fn sidebar_actions_target_the_clicked_split_without_implicit_focus() {
    let mut state = local(AgentStatus::Working, true);
    assert!(matches!(
        method(&select(&mut state, "Focus agent")),
        Method::PaneFocus(target) if target.pane_id == "pane_2"
    ));
    let rename = select(&mut state, "Rename pane");
    assert!(rename.actions.is_empty());
    assert!(state.insert_overlay_text("review"));
    assert!(matches!(
        method(&state.handle_input_bytes(b"\r")),
        Method::PaneRename(target)
            if target.pane_id == "pane_2" && target.label.as_deref() == Some("review")
    ));
    assert!(matches!(
        method(&select(&mut state, "Close pane")),
        Method::PaneClose(target) if target.pane_id == "pane_2"
    ));
}

#[test]
fn unread_is_idle_only_and_close_is_last() {
    for status in [
        AgentStatus::Idle,
        AgentStatus::Working,
        AgentStatus::Blocked,
        AgentStatus::Unknown,
    ] {
        let mut state = local(status, false);
        open(&mut state, "Focus agent");
        let mut expected = vec!["Focus agent", "Rename pane", "Close pane"];
        if status == AgentStatus::Idle {
            expected.insert(0, "Mark as unread");
        }
        assert_eq!(menu_labels(&state), expected);
    }
    let mut state = local(AgentStatus::Idle, false);
    select(&mut state, "Mark as unread");
    open(&mut state, "Focus agent");
    assert_eq!(
        menu_labels(&state),
        ["Focus agent", "Rename pane", "Close pane"]
    );
}

#[test]
fn last_pane_uses_existing_close_confirmation_and_setting() {
    let mut state = local(AgentStatus::Blocked, false);
    for key in [b"\x1b", b"\r"] {
        assert!(select(&mut state, "Close pane").actions.is_empty());
        assert!(matches!(
            state.overlay,
            Some(ClientShellOverlay::ConfirmClose(_))
        ));
        let result = state.handle_input_bytes(key);
        if key == b"\x1b" {
            assert!(result.actions.is_empty());
        } else {
            assert!(
                matches!(method(&result), Method::PaneClose(target) if target.pane_id == "pane_1")
            );
        }
    }
    state.config.confirm_close = false;
    assert!(matches!(
        method(&select(&mut state, "Close pane")),
        Method::PaneClose(_)
    ));
}

#[test]
fn inactive_machine_offers_focus_without_exposing_local_pane_actions() {
    let (mut state, remote) = state_with_remote();
    let mut current = snapshot();
    current.boot_id = "remote-boot".into();
    current
        .agents
        .push(agent("remote", AgentStatus::Working, 1));
    state.set_endpoint_snapshot(&remote, Box::new(current));
    state.open_agent_context_menu(&remote, "pane_1", 1, 2);
    assert_eq!(menu_labels(&state), ["Focus agent"]);
    let outcome = state.handle_input_bytes(b"\r");
    assert!(matches!(&outcome.actions[..],
        [ClientShellAction::ActivateEndpoint {
            endpoint_id,
            target: Some(ClientEndpointFocusTarget::Pane(pane_id)),
        }] if endpoint_id == &remote && pane_id == "pane_1"
    ));
    assert!(state.activate_endpoint_projection(&remote));
    state.config.confirm_close = false;
    state.open_agent_context_menu(&remote, "pane_1", 1, 2);
    let close = menu_labels(&state)
        .iter()
        .position(|item| *item == "Close pane")
        .unwrap();
    let mut outcome = ClientShellInput::default();
    state.activate_context_menu_item(close, &mut outcome);
    assert!(matches!(&outcome.actions[..],
        [ClientShellAction::Endpoint { endpoint_id, boot_id, request }]
            if endpoint_id == &remote && boot_id == "remote-boot"
                && matches!(&request.method, Method::PaneClose(target) if target.pane_id == "pane_1")
    ));
}

#[test]
fn reconnect_invalidates_a_menu_even_with_the_same_agent_and_pane_ids() {
    let mut state = local(AgentStatus::Working, true);
    let close = open(&mut state, "Close pane");
    let same = state.snapshot.as_ref().unwrap().clone();
    state.set_endpoint_snapshot_for_generation(&ClientEndpointId::Local, 2, same);
    let mut outcome = ClientShellInput::default();
    state.activate_context_menu_item(close, &mut outcome);
    assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
    assert!(state.overlay.is_none());
}

#[test]
fn stale_menu_and_dialogs_cannot_change_a_replacement_agent() {
    for action in ["Close pane", "Rename pane"] {
        for before_dialog in [true, false] {
            let mut state = local(AgentStatus::Idle, false);
            let index = open(&mut state, action);
            let mut outcome = ClientShellInput::default();
            if !before_dialog {
                state.activate_context_menu_item(index, &mut outcome);
                assert!(state.overlay.is_some());
                assert!(outcome.actions.is_empty());
            }
            let mut next = snapshot();
            next.revision += 1;
            next.agents.push(agent("replacement", AgentStatus::Idle, 2));
            state.set_snapshot(Box::new(next));
            if before_dialog {
                state.activate_context_menu_item(index, &mut outcome);
            } else {
                outcome = state.handle_input_bytes(b"\r");
            }
            assert!(state.overlay.is_none());
            assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
        }
    }
}
