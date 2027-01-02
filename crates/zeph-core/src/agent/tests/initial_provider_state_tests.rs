// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Returning to the initial provider restores everything a runtime switch can change, not only
//! which provider answers (#7629).

use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use crate::PendingModelSwitch;
use crate::agent::agent_tests::{
    MockChannel, MockToolExecutor, create_test_registry, mock_provider, pending_switch,
};
use crate::instructions::InstructionReloadState;
use crate::metrics::MetricsSnapshot;

#[tokio::test]
async fn initial_restores_names_settings_instructions_and_metrics() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rules.md"), "initial rules").unwrap();
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (metrics_tx, metrics_rx) = watch::channel(MetricsSnapshot::default());
    let slot = Arc::new(parking_lot::RwLock::new(None::<PendingModelSwitch>));
    let mut agent = crate::agent::Agent::new(
        mock_provider(vec![]),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
    .with_metrics(metrics_tx)
    .with_provider_override(Arc::clone(&slot))
    .with_instruction_reload(
        events_rx,
        InstructionReloadState {
            base_dir: dir.path().to_path_buf(),
            provider_kinds: vec![zeph_config::ProviderKind::Claude],
            explicit_files: vec!["rules.md".into()],
            auto_detect: false,
        },
    );
    agent.runtime.providers.provider_pool = vec![zeph_config::ProviderEntry {
        name: Some("initial".to_owned()),
        ..zeph_config::ProviderEntry::default()
    }];
    agent.runtime.config.model_name = "initial-model".to_owned();
    agent.runtime.config.active_provider_name = "initial".to_owned();
    agent.runtime.providers.server_compaction_active = true;
    agent.runtime.metrics.extended_context = true;
    agent.runtime.providers.runtime_overrides.model = true;
    agent.runtime.providers.runtime_overrides.reasoning = true;
    agent.update_metrics(|m| {
        m.provider_name = "initial".to_owned();
        m.model_name = "initial-model".to_owned();
        m.provider_temperature = Some(0.25);
        m.provider_top_p = Some(0.5);
    });

    *slot.write() = Some(pending_switch(mock_provider(vec![])));
    agent.apply_provider_override().await;
    // What a switch to a configured entry changes besides the provider.
    agent.runtime.providers.server_compaction_active = false;
    agent.runtime.metrics.extended_context = false;
    let reload_state = agent.runtime.instructions.reload_state.as_mut().unwrap();
    reload_state.provider_kinds = vec![zeph_config::ProviderKind::OpenAi];
    reload_state.explicit_files.clear();
    agent.runtime.instructions.blocks.clear();
    agent.update_metrics(|m| {
        m.provider_temperature = None;
        m.provider_top_p = None;
        m.extended_context = false;
        m.providers = Arc::from([]);
    });

    *slot.write() = Some(PendingModelSwitch::Initial);
    agent.apply_provider_override().await;

    assert_eq!(agent.runtime.config.model_name, "initial-model");
    assert_eq!(agent.runtime.config.active_provider_name, "initial");
    assert!(agent.runtime.providers.server_compaction_active);
    assert!(agent.runtime.metrics.extended_context);
    assert!(agent.runtime.providers.runtime_overrides.model);
    assert!(agent.runtime.providers.runtime_overrides.reasoning);
    let reload_state = agent.runtime.instructions.reload_state.as_ref().unwrap();
    assert_eq!(
        reload_state.provider_kinds,
        [zeph_config::ProviderKind::Claude]
    );
    assert_eq!(
        reload_state.explicit_files,
        [std::path::PathBuf::from("rules.md")]
    );
    assert!(
        agent
            .runtime
            .instructions
            .blocks
            .iter()
            .any(|block| block.content.contains("initial rules"))
    );
    let metrics = metrics_rx.borrow();
    assert_eq!(metrics.provider_name, "initial");
    assert_eq!(metrics.model_name, "initial-model");
    assert_eq!(metrics.provider_temperature, Some(0.25));
    assert_eq!(metrics.provider_top_p, Some(0.5));
    assert!(metrics.extended_context);
    assert!(
        metrics
            .providers
            .iter()
            .any(|p| p.name == "initial" && p.active)
    );
}
