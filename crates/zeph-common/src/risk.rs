// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed risk state of the trajectory sentinel (spec 050).
//!
//! The tool executors in `zeph-tools` emit [`RiskSignal`] values and read a [`RiskLevel`]; the
//! agent loop in `zeph-core` accumulates the former and publishes the latter. The types live here
//! so both crates share one definition without depending on each other.
//!
//! # LLM isolation
//!
//! Risk state MUST NEVER be exposed to LLM-callable tools or any context surface the LLM can read.

use serde::{Deserialize, Serialize};

/// Confidence of a VIGIL prompt-injection match on a tool output.
///
/// The serialized form (`low`, `medium`, `high`) is part of the audit JSONL schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VigilRiskLevel {
    /// Reserved: heuristic match below the primary threshold; the current VIGIL gate does not
    /// emit it.
    Low,
    /// Single-pattern match in non-strict mode.
    Medium,
    /// Two or more distinct pattern categories, or `strict_mode = true`.
    High,
}

/// Risk signal emitted by security subsystems and accumulated by the trajectory sentinel.
///
/// Producers push these into the signal queue shared with the agent loop, so a signal can never
/// be mistaken for another one in transit.
///
/// # NEVER
///
/// Never expose signal values or the accumulated score to any LLM-callable surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskSignal {
    /// VIGIL flagged a tool output with the given confidence level.
    VigilFlagged(VigilRiskLevel),
    /// The policy enforcer denied a structured tool call.
    PolicyDeny,
    /// The exfiltration guard redacted at least one outbound URL or HTML img.
    ExfiltrationRedaction,
    /// A tool call was rejected as out-of-scope.
    OutOfScope,
    /// The PII filter redacted at least one span in a tool output.
    PiiRedaction,
    /// A tool returned a non-zero exit code or an unrecoverable error.
    ToolFailure,
    /// More tool calls than the configured rate threshold in the last turns.
    HighCallRate,
    /// More distinct paths read within the window than the configured threshold.
    UnusualReadVolume,
    /// A configured high-risk tool-pair transition occurred within K turns.
    ToolPairTransition,
    /// A confirmed sensitive-read-then-network-egress attack chain.
    ExfilReadThenSend,
    /// A confirmed credential-access-then-network-egress attack chain.
    CredThenEgress,
}

impl RiskSignal {
    /// Returns the default weight of this signal in the sentinel score.
    ///
    /// Weights are finite and non-negative, which keeps the accumulated score non-negative.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_common::risk::RiskSignal;
    ///
    /// assert!(RiskSignal::PolicyDeny.default_weight() > RiskSignal::PiiRedaction.default_weight());
    /// ```
    #[must_use]
    pub fn default_weight(self) -> f32 {
        match self {
            // Confirmed attack chains are not heuristics, so they weigh at least as much as the
            // strongest VIGIL tier and `ExfiltrationRedaction`.
            Self::ExfilReadThenSend | Self::VigilFlagged(VigilRiskLevel::High) => 2.5,
            Self::CredThenEgress | Self::ExfiltrationRedaction | Self::ToolPairTransition => 2.0,
            Self::VigilFlagged(VigilRiskLevel::Medium) => 1.0,
            Self::PolicyDeny | Self::OutOfScope | Self::HighCallRate | Self::UnusualReadVolume => {
                1.5
            }
            Self::PiiRedaction => 0.5,
            Self::VigilFlagged(VigilRiskLevel::Low) | Self::ToolFailure => 0.3,
        }
    }
}

/// Advisory risk level computed from the accumulated sentinel score.
///
/// The policy gate consumes it to decide whether to downgrade an `Allow` decision. Variants are
/// ordered from the lowest to the highest risk.
///
/// # LLM isolation
///
/// This enum MUST NOT appear in any tool output, slash-command response, or LLM context.
///
/// # Examples
///
/// ```
/// use zeph_common::risk::RiskLevel;
///
/// assert!(RiskLevel::Calm < RiskLevel::Critical);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    /// Score below the elevated threshold. Normal operation.
    Calm,
    /// Score in the elevated band. Audit tag only.
    Elevated,
    /// Score in the high band. Audit tag and alert.
    High,
    /// Score at or above the critical threshold. `Allow` decisions are downgraded to `Deny`.
    Critical,
}
