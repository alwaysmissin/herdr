use super::render::put_text;
use super::*;

pub(super) fn render_collapsed(
    buffer: &mut Buffer,
    area: Rect,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let rows = agent_rows(endpoints, active_endpoint_id, config);
    for (index, row) in rows.into_iter().take(area.height as usize).enumerate() {
        let rect = Rect::new(area.x, area.y + index as u16, area.width, 1);
        if row.agent.focused {
            buffer.set_style(rect, Style::default().bg(config.palette.active_row_bg));
        }
        let initial = row.machine_label.chars().next().unwrap_or('?');
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width,
            &format!(
                "{initial}{}",
                status_icon(row.agent.status, config.status_indicators)
            ),
            Style::default()
                .fg(if row.stale {
                    config.palette.overlay0
                } else {
                    status_color(row.agent.status, &config.palette)
                })
                .add_modifier(if row.stale {
                    Modifier::DIM
                } else {
                    Modifier::empty()
                }),
        );
        hits.endpoint_agents
            .push((rect, row.endpoint_id, row.agent.pane_id));
    }
}

pub(super) fn render_expanded(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !super::agent_sidebar::render_agent_panel_header(
        buffer,
        area,
        agent_view_label,
        config,
        hits,
    ) {
        return;
    }
    let rows = agent_rows(endpoints, active_endpoint_id, config);
    super::agent_sidebar::render_agent_list(
        buffer,
        area,
        &rows,
        agent_view_label.map(|_| " no matching agents"),
        config,
        agent_scroll,
        hits,
        |row| row.agent.rows.len(),
        |buffer, rect, row, hits| {
            super::agent_sidebar::render_agent_row(buffer, rect, &row.agent, config);
            if row.stale {
                buffer.set_style(
                    rect,
                    Style::default()
                        .fg(config.palette.overlay0)
                        .add_modifier(Modifier::DIM),
                );
            }
            hits.endpoint_agents
                .push((rect, row.endpoint_id.clone(), row.agent.pane_id.clone()));
        },
    );
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct AgentActionTarget {
    pub(super) endpoint_id: ClientEndpointId,
    generation: Option<u64>,
    boot_id: String,
    pub(super) pane_id: String,
    agent: Option<String>,
    state_change_seq: u64,
    status: crate::api::schema::AgentStatus,
}

impl AgentActionTarget {
    pub(super) fn can_mark_unread(&self) -> bool {
        self.status == crate::api::schema::AgentStatus::Idle
    }
}

impl ClientShellState {
    pub(super) fn agent_action_target(
        &self,
        endpoint_id: &ClientEndpointId,
        pane_id: &str,
    ) -> Option<AgentActionTarget> {
        let endpoint = self.endpoints.iter().find(|endpoint| {
            &endpoint.endpoint_id == endpoint_id && endpoint.status == ClientEndpointStatus::Online
        })?;
        let snapshot = endpoint.snapshot.as_deref()?;
        // The aggregate sidebar can get a newer snapshot before the active surface does.
        if endpoint_id == &self.active_endpoint_id
            && self.snapshot.as_ref().is_none_or(|shown| {
                shown.boot_id != snapshot.boot_id
                    || shown.revision != snapshot.revision
                    || self.active_snapshot_generation != endpoint.snapshot_generation
            })
        {
            return None;
        }
        let agent = snapshot
            .agents
            .iter()
            .find(|agent| agent.pane_id == pane_id)?;
        Some(AgentActionTarget {
            endpoint_id: endpoint_id.clone(),
            generation: endpoint.snapshot_generation,
            boot_id: snapshot.boot_id.clone(),
            pane_id: agent.pane_id.clone(),
            agent: agent.agent.clone(),
            state_change_seq: agent.state_change_seq,
            status: agent.agent_status,
        })
    }

    pub(super) fn agent_unread_target(
        &self,
        endpoint_id: &ClientEndpointId,
        pane_id: &str,
    ) -> Option<AgentActionTarget> {
        self.agent_action_target(endpoint_id, pane_id)
            .filter(AgentActionTarget::can_mark_unread)
    }

    pub(super) fn agent_target_is_current(&self, target: &AgentActionTarget) -> bool {
        // A menu or dialog can outlive a task, the agent, or the connection.
        self.agent_action_target(&target.endpoint_id, &target.pane_id)
            .as_ref()
            == Some(target)
    }

    pub(super) fn mark_agent_unread(&mut self, target: AgentActionTarget) -> bool {
        if !target.can_mark_unread() || !self.agent_target_is_current(&target) {
            return false;
        }
        let Some(endpoint) = self
            .endpoints
            .iter_mut()
            .find(|endpoint| endpoint.endpoint_id == target.endpoint_id)
        else {
            return false;
        };
        let Some(snapshot) = endpoint.snapshot.as_deref_mut() else {
            return false;
        };
        let active = target.endpoint_id == self.active_endpoint_id;
        if !endpoint
            .agent_presentation
            .mark_unread(snapshot, target.pane_id, active)
        {
            return false;
        }
        if active {
            self.snapshot = endpoint.snapshot.clone();
        }
        true
    }

    pub(super) fn reveal_endpoint_agent(
        &mut self,
        endpoint_id: &ClientEndpointId,
        pane_id: &str,
        body_height: u16,
    ) {
        if body_height == 0 {
            return;
        }
        let rows = agent_rows(&self.endpoints, &self.active_endpoint_id, &self.config);
        let Some(target) = rows
            .iter()
            .position(|row| &row.endpoint_id == endpoint_id && row.agent.pane_id == pane_id)
        else {
            return;
        };
        let heights = rows
            .iter()
            .map(|row| row.agent.rows.len().max(1).min(u16::MAX as usize) as u16)
            .collect::<Vec<_>>();
        let mut gaps = vec![self.config.agents.row_gap; rows.len()];
        if let Some(last) = gaps.last_mut() {
            *last = 0;
        }
        self.agent_scroll = super::scroll::list_scroll_start_to_reveal(
            &heights,
            &gaps,
            body_height,
            self.agent_scroll,
            target,
        );
    }
}

struct EndpointAgentRow {
    endpoint_id: ClientEndpointId,
    machine_label: String,
    stale: bool,
    agent: super::agent_sidebar::AgentRow,
}

fn agent_rows(
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
) -> Vec<EndpointAgentRow> {
    let mut rendered_rows = endpoints
        .iter()
        .filter_map(|endpoint| {
            endpoint.snapshot.as_deref().map(|snapshot| {
                snapshot
                    .agents
                    .iter()
                    .filter_map(|agent| {
                        super::agent_sidebar::agent_row(
                            snapshot,
                            &agent.pane_id,
                            config,
                            Some(&endpoint.label),
                        )
                    })
                    .map(|agent| ((endpoint.endpoint_id.clone(), agent.pane_id.clone()), agent))
                    .collect::<Vec<_>>()
            })
        })
        .flatten()
        .collect::<HashMap<_, _>>();

    super::aggregate_navigation::aggregate_agent_rows(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
    )
    .into_iter()
    .filter_map(|row| {
        let key = (row.endpoint.endpoint_id.clone(), row.agent.pane_id.clone());
        let mut agent = rendered_rows.remove(&key)?;
        agent.focused &= row.endpoint.endpoint_id == active_endpoint_id;
        Some(EndpointAgentRow {
            endpoint_id: row.endpoint.endpoint_id.clone(),
            machine_label: row.endpoint.label.to_owned(),
            stale: row.endpoint.stale(),
            agent,
        })
    })
    .collect()
}
