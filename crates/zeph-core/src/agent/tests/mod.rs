// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod agent_tests; // path-preserving — DO NOT rename (used by 24+ modules via crate::agent::agent_tests::*)

#[cfg(test)]
mod background_billing_tests;
#[cfg(test)]
mod bare_mode_shutdown_tests;
#[cfg(test)]
mod bg_metrics_tick_race_tests;
#[cfg(test)]
mod budget_hint_reset_tests;
#[cfg(test)]
mod commands_rs_drift_tests;
#[cfg(test)]
mod compaction_e2e;
#[cfg(test)]
mod confirmation_propagation_tests;
#[cfg(all(test, feature = "scheduler"))]
mod ensemble_billing_tests;
#[cfg(all(test, feature = "scheduler"))]
mod ensemble_scheduler_loop_tests;
#[cfg(test)]
mod failed_turn_error_log_tests;
#[cfg(test)]
mod flush_orphaned_tests;
#[cfg(test)]
mod initial_provider_state_tests;
#[cfg(test)]
mod inline_tool_loop_tests;
#[cfg(test)]
mod mage_signal_mapping_tests;
#[cfg(test)]
mod mcp_tool_scope_membership_tests;
#[cfg(test)]
mod mcp_tool_scope_tests;
#[cfg(all(test, feature = "scheduler"))]
mod per_task_verify_signal_tests;
#[cfg(test)]
mod pre_execution_audit_tests;
#[cfg(test)]
mod provider_override_masking_tests;
#[cfg(test)]
mod provider_override_timing_tests;
#[cfg(test)]
mod prune_turn_boundary_tests;
#[cfg(test)]
mod runtime_note_loop_tests;
#[cfg(test)]
mod runtime_note_tests;
#[cfg(test)]
mod secret_reason_truncation;
#[cfg(test)]
mod shutdown_summary_tests;
#[cfg(test)]
mod small_misc_tests;
#[cfg(test)]
mod subagent_provider_instructions_tests;
#[cfg(test)]
mod trim_parent_messages_tests;
#[cfg(test)]
mod turn_summary_counters_tests;
#[cfg(all(test, feature = "scheduler"))]
mod whole_plan_verify_signal_tests;
