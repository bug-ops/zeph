// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7371, #7372 and #7330.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;
use zeph_tui::command::filter_commands;
use zeph_tui::event::{AgentEvent, LaneUpdate, ProducerLane};
use zeph_tui::{App, AppEvent};

fn app() -> (App, mpsc::Receiver<String>) {
    let (user_tx, user_rx) = mpsc::channel(8);
    let (_agent_tx, agent_rx) = mpsc::channel(8);
    (App::new(user_tx, agent_rx), user_rx)
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_event(AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn submit(typed: &str) -> Option<String> {
    let (mut app, mut user_rx) = app();
    for c in typed.chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    user_rx.try_recv().ok()
}

fn screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

#[test]
fn filter_commands_exact_id_ranks_first() {
    for name in ["status", "compact", "provider", "model"] {
        let first = filter_commands(name).first().map(|e| e.id);
        assert_eq!(first, Some(format!("/{name}").as_str()), "query {name}");
    }
}

#[test]
fn enter_on_typed_command_runs_that_command() {
    for typed in ["/status", "/compact", "/provider"] {
        assert_eq!(submit(typed).as_deref(), Some(typed), "typed {typed}");
    }
}

#[test]
fn enter_on_command_without_own_palette_entry_sends_it_verbatim() {
    for typed in [
        "/skills",
        "/mcp",
        "/memory",
        "/guidelines",
        "/log",
        "/undo",
        "/redo",
        "/graph",
        "/lsp",
        "/scheduler",
    ] {
        assert_eq!(submit(typed).as_deref(), Some(typed), "typed {typed}");
    }
}

#[test]
fn palette_has_no_compaction_status_entry() {
    assert!(
        filter_commands("")
            .iter()
            .all(|e| e.id != "compaction:status")
    );
}

#[test]
fn background_work_shows_no_interrupt_hint() {
    let (mut app, _user_rx) = app();
    app.handle_agent_event(AgentEvent::LaneStatus {
        lane: ProducerLane::Background,
        update: LaneUpdate::Set("Backfilling embeddings".into()),
    });
    let text = screen(&mut app);
    assert!(
        !text.contains("ctrl+c to interrupt"),
        "idle agent must not offer an interrupt: {text}"
    );
}
