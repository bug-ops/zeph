// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout acceptance tests for #7371 and #7330.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::mpsc;
use zeph_tui::{App, AppEvent};

fn submit(typed: &str) -> Option<String> {
    let (user_tx, mut user_rx) = mpsc::channel(8);
    let (_agent_tx, agent_rx) = mpsc::channel(8);
    let mut app = App::new(user_tx, agent_rx);
    let keys = typed.chars().map(KeyCode::Char).chain([KeyCode::Enter]);
    for code in keys {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
    user_rx.try_recv().ok()
}

#[test]
fn enter_on_model_runs_it() {
    assert_eq!(submit("/model").as_deref(), Some("/model"));
}
