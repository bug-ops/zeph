// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7281: the agent can tell the TUI loop to quit so the terminal is restored.

use tokio::sync::mpsc;
use zeph_tui::{AgentEvent, App};

#[test]
fn handle_agent_event_shutdown_sets_should_quit() {
    let (user_tx, _user_rx) = mpsc::channel(1);
    let (_agent_tx, agent_rx) = mpsc::channel(1);
    let mut app = App::new(user_tx, agent_rx);
    assert!(!app.should_quit);
    app.handle_agent_event(AgentEvent::Shutdown);
    assert!(app.should_quit);
}
