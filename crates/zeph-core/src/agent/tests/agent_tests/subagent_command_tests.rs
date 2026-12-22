// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

// ── handle_agent_command tests ────────────────────────────────────────────

use zeph_subagent::AgentCommand;

fn make_agent_with_manager() -> Agent<MockChannel> {
    use zeph_subagent::def::{SkillFilter, SubAgentPermissions, ToolPolicy};
    use zeph_subagent::hooks::SubagentHooks;
    use zeph_subagent::{SubAgentDef, SubAgentManager};

    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

    let mut mgr = SubAgentManager::new(4);
    mgr.definitions_mut().push(SubAgentDef {
        name: "helper".into(),
        description: "A helper bot".into(),
        model: None,
        tools: ToolPolicy::InheritAll,
        disallowed_tools: vec![],
        permissions: SubAgentPermissions::default(),
        skills: SkillFilter::default(),
        system_prompt: "You are helpful.".into(),
        hooks: SubagentHooks::default(),
        memory: None,
        effort: None,
        source: None,
        file_path: None,
    });
    agent.services.orchestration.subagent_manager = Some(mgr);
    agent
}

#[tokio::test]
async fn agent_command_no_manager_returns_none() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
    // no subagent_manager set — List needs manager to return Some
    assert!(
        agent
            .handle_agent_command(AgentCommand::List)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn agent_command_list_returns_definitions() {
    let mut agent = make_agent_with_manager();
    let resp = agent
        .handle_agent_command(AgentCommand::List)
        .await
        .unwrap();
    assert!(resp.contains("helper"));
    assert!(resp.contains("A helper bot"));
}

#[tokio::test]
async fn agent_command_spawn_unknown_name_returns_error() {
    let mut agent = make_agent_with_manager();
    let resp = agent
        .handle_agent_command(AgentCommand::Background {
            name: "unknown-bot".into(),
            prompt: "do something".into(),
            overrides: zeph_subagent::SpawnOverrides::default(),
        })
        .await
        .unwrap();
    assert!(resp.contains("Failed to spawn"));
}

#[tokio::test]
async fn agent_command_spawn_known_name_returns_started() {
    let mut agent = make_agent_with_manager();
    let resp = agent
        .handle_agent_command(AgentCommand::Background {
            name: "helper".into(),
            prompt: "do some work".into(),
            overrides: zeph_subagent::SpawnOverrides::default(),
        })
        .await
        .unwrap();
    assert!(resp.contains("helper"));
    assert!(resp.contains("started"));
}

#[tokio::test]
async fn agent_command_status_no_agents_returns_empty_message() {
    let mut agent = make_agent_with_manager();
    let resp = agent
        .handle_agent_command(AgentCommand::Status)
        .await
        .unwrap();
    assert!(resp.contains("No active sub-agents"));
    // Issue #6545, S4 regression: the "Session spawns: N/max" line must survive the early
    // return — this is exactly the state right after the cap fires, when an operator most
    // needs to see the count. Default config's max_spawns_per_session is 100.
    assert!(
        resp.starts_with("Session spawns: 0/100"),
        "expected the spawns line as the first line, got: {resp}"
    );
}

/// Issue #6545, S4 regression: `handle_agent_list`'s *other* early return (no definitions
/// loaded at all, distinct from the "no active agents" branch above) must also carry the
/// spawns line — `make_agent_with_manager()` always pushes a "helper" definition, so this
/// test builds its own manager with none.
#[tokio::test]
async fn agent_command_list_no_definitions_still_shows_spawns_line() {
    use zeph_subagent::SubAgentManager;

    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
    agent.services.orchestration.subagent_manager = Some(SubAgentManager::new(4));

    let resp = agent
        .handle_agent_command(AgentCommand::List)
        .await
        .unwrap();
    assert!(resp.contains("No sub-agent definitions found."));
    assert!(
        resp.starts_with("Session spawns: 0/100"),
        "expected the spawns line as the first line, got: {resp}"
    );
}

#[tokio::test]
async fn agent_command_cancel_unknown_id_returns_not_found() {
    let mut agent = make_agent_with_manager();
    let resp = agent
        .handle_agent_command(AgentCommand::Cancel {
            id: "deadbeef".into(),
        })
        .await
        .unwrap();
    assert!(resp.contains("No sub-agent"));
}

#[tokio::test]
async fn agent_command_cancel_valid_id_succeeds() {
    let mut agent = make_agent_with_manager();
    // spawn first so we have a task to cancel
    let spawn_resp = agent
        .handle_agent_command(AgentCommand::Background {
            name: "helper".into(),
            prompt: "cancel this".into(),
            overrides: zeph_subagent::SpawnOverrides::default(),
        })
        .await
        .unwrap();
    // extract short id from "started in background (id: XXXXXXXX)"
    let short_id = spawn_resp
        .split("id: ")
        .nth(1)
        .unwrap()
        .trim_end_matches(')')
        .trim()
        .to_string();
    let resp = agent
        .handle_agent_command(AgentCommand::Cancel { id: short_id })
        .await
        .unwrap();
    assert!(resp.contains("Cancelled"));
}

#[tokio::test]
async fn agent_command_approve_no_pending_request() {
    let mut agent = make_agent_with_manager();
    // Spawn an agent first so there's an active agent to reference
    let spawn_resp = agent
        .handle_agent_command(AgentCommand::Background {
            name: "helper".into(),
            prompt: "do work".into(),
            overrides: zeph_subagent::SpawnOverrides::default(),
        })
        .await
        .unwrap();
    let short_id = spawn_resp
        .split("id: ")
        .nth(1)
        .unwrap()
        .trim_end_matches(')')
        .trim()
        .to_string();
    let resp = agent
        .handle_agent_command(AgentCommand::Approve { id: short_id })
        .await
        .unwrap();
    assert!(resp.contains("No pending secret request"));
}
