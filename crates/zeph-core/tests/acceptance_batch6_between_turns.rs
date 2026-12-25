// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7487 (opt-in between-turn delivery) and #7383 (typed consent slot).

use std::sync::Arc;

use parking_lot::RwLock;
use zeph_common::trust_level::TurnContextTrust;
use zeph_core::channel::{Channel, LoopbackChannel};
use zeph_core::memory_tools::MemoryConsentTrustSlot;

#[test]
fn loopback_delivers_between_turns_only_when_opted_in() {
    let (plain, _handle) = LoopbackChannel::pair(1);
    assert!(!plain.delivers_between_turns());
    let (delivering, _handle) = LoopbackChannel::pair(1);
    assert!(
        delivering
            .with_between_turn_delivery()
            .delivers_between_turns()
    );
}

#[test]
fn memory_consent_slot_holds_a_typed_trust_level() {
    let slot: MemoryConsentTrustSlot = Arc::new(RwLock::new(TurnContextTrust::Trusted));
    *slot.write() = TurnContextTrust::ExternalUntrusted;
    assert_eq!(*slot.read(), TurnContextTrust::ExternalUntrusted);
}
