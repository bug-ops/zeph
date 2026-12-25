// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for #6272: `Agent::begin_turn` maps drained `RiskSignal`s to MAGE
//! `(AuditSignalType, Severity)` pairs (spec 004-19 FR-002/FR-007).

use zeph_config::TrajectoryRiskAccumulatorConfig;
use zeph_memory::shadow::{AuditSignalType, Severity};

use crate::agent::Agent;
use crate::agent::agent_tests::{
    MockChannel, MockToolExecutor, create_test_registry, mock_provider,
};
use crate::agent::trajectory::{RiskSignal, VigilRiskLevel};
use crate::agent::turn::TurnInput;

fn make_agent_with_mage() -> Agent<MockChannel> {
    let agent = Agent::new(
        mock_provider(vec![]),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    );
    agent.with_mage_accumulator_config(TrajectoryRiskAccumulatorConfig {
        enabled: true,
        ..Default::default()
    })
}

/// Push a signal into the trajectory queue the same way the executors do, then drive one turn so
/// `begin_turn` drains and maps it.
fn drain_one_signal(agent: &mut Agent<MockChannel>, signal: RiskSignal) {
    agent
        .services
        .security
        .trajectory_signal_queue
        .lock()
        .push(signal);
    let _turn = agent.begin_turn(TurnInput::new("hi".to_owned(), vec![]));
}

/// The four signals with a MAGE equivalent (spec 004-19 FR-002) must ingest into
/// `mage_accumulator` with the exact `AuditSignalType`/`Severity` pair.
#[test]
fn begin_turn_maps_known_risk_signals_to_mage_signals() {
    let cases: [(RiskSignal, AuditSignalType, Severity); 4] = [
        (
            RiskSignal::PolicyDeny,
            AuditSignalType::PolicyViolation,
            Severity::Medium,
        ),
        (
            RiskSignal::ExfiltrationRedaction,
            AuditSignalType::ToolChainAnomaly,
            Severity::Medium,
        ),
        (
            RiskSignal::VigilFlagged(VigilRiskLevel::Medium),
            AuditSignalType::PromptInjectionPattern,
            Severity::Medium,
        ),
        (
            RiskSignal::VigilFlagged(VigilRiskLevel::High),
            AuditSignalType::PromptInjectionPattern,
            Severity::High,
        ),
    ];

    for (signal, expected_type, expected_severity) in cases {
        let mut agent = make_agent_with_mage();
        drain_one_signal(&mut agent, signal);

        assert!(
            agent.services.security.mage_accumulator.current_risk() > 0.0,
            "{signal:?} must ingest a non-zero-weight MAGE signal"
        );
        let top = agent.services.security.mage_accumulator.top_signals(1);
        assert_eq!(
            top.len(),
            1,
            "{signal:?} must record exactly one MAGE signal event"
        );
        assert_eq!(
            top[0].signal_type, expected_type,
            "{signal:?} mapped to the wrong AuditSignalType"
        );
        assert_eq!(
            top[0].severity, expected_severity,
            "{signal:?} mapped to the wrong Severity"
        );
    }
}

/// The remaining signals are trajectory-only and must NOT surface to MAGE: widening MAGE's fixed
/// four-class set is a spec-governed change.
#[test]
fn begin_turn_no_mage_signal_for_trajectory_only_signals() {
    for signal in [
        RiskSignal::OutOfScope,
        RiskSignal::PiiRedaction,
        RiskSignal::ToolFailure,
        RiskSignal::ExfilReadThenSend,
        RiskSignal::CredThenEgress,
        RiskSignal::VigilFlagged(VigilRiskLevel::Low),
    ] {
        let mut agent = make_agent_with_mage();
        drain_one_signal(&mut agent, signal);

        // trajectory_risk only ever accumulates non-negative contributions, so `<= 0.0` is
        // equivalent to `== 0.0` here without tripping clippy::float_cmp on exact equality.
        assert!(
            agent.services.security.mage_accumulator.current_risk() <= 0.0,
            "{signal:?} must not ingest any MAGE signal (trajectory-only)"
        );
        assert!(
            agent
                .services
                .security
                .mage_accumulator
                .top_signals(1)
                .is_empty(),
            "{signal:?} must leave MAGE signal history empty"
        );
    }
}

/// Regression for F2 (found during #6561 rework review): the attack-chain signals pushed by
/// `zeph-tools`'s `RiskChainAccumulator` used to be decoded into the lowest weight tier
/// (0.3, same as noisy `ToolFailure`). A confirmed chain fire must weigh at least as much as
/// `ExfiltrationRedaction`/`ToolPairTransition` (2.0).
#[test]
fn risk_chain_signals_weight_above_fallback_tier() {
    let fallback_weight = RiskSignal::VigilFlagged(VigilRiskLevel::Low).default_weight();
    let exfil_weight = RiskSignal::ExfilReadThenSend.default_weight();
    let cred_weight = RiskSignal::CredThenEgress.default_weight();

    assert!(
        exfil_weight > fallback_weight,
        "exfil_read_then_send must weight above the VigilFlagged(Low) fallback tier \
         ({fallback_weight}), got {exfil_weight}"
    );
    assert!(
        cred_weight > fallback_weight,
        "cred_then_egress must weight above the VigilFlagged(Low) fallback tier \
         ({fallback_weight}), got {cred_weight}"
    );
    assert!(
        exfil_weight >= RiskSignal::ExfiltrationRedaction.default_weight(),
        "a confirmed exfil chain must weight at least as high as ExfiltrationRedaction"
    );
    assert!(
        cred_weight >= RiskSignal::ExfiltrationRedaction.default_weight(),
        "a confirmed cred-then-egress chain must weight at least as high as ExfiltrationRedaction"
    );
}

/// Regression for critic finding C1 (#6490): `begin_turn` must reset the turn-scoped
/// memory-consent trust tracker so a prior turn's untrusted tool output cannot leak into a
/// later turn's `memory_save` confirmation-gate decision. Doc comments in `sanitize.rs`,
/// `memory_tools.rs`, and `state/mod.rs` all claim this reset already happens here.
#[test]
fn begin_turn_resets_memory_consent_trust_to_trusted() {
    let mut agent = make_agent_with_mage();
    // Simulate sanitize_tool_output having ratcheted the slot up during the prior turn.
    *agent.services.security.memory_consent_trust.write() =
        zeph_sanitizer::ContentTrustLevel::ExternalUntrusted;
    let _turn = agent.begin_turn(TurnInput::new("hi".to_owned(), vec![]));
    assert_eq!(
        *agent.services.security.memory_consent_trust.read(),
        zeph_sanitizer::ContentTrustLevel::Trusted,
        "memory_consent_trust must reset to Trusted at the start of a new turn"
    );
}
