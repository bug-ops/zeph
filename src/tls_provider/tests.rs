// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance test for #7247: the process-wide rustls provider is aws-lc-rs with the hybrid
//! `X25519MLKEM768` group first, and it can be installed only once.
//!
//! One test on purpose: it owns the process-global default provider, so the first/second
//! install ordering must not depend on test scheduling.

use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

use super::install_process_crypto_provider;

#[test]
fn install_process_crypto_provider_installs_hybrid_aws_lc_once() {
    install_process_crypto_provider().expect("first install succeeds");

    let provider = CryptoProvider::get_default().expect("a default provider is installed");
    assert_eq!(
        provider.kx_groups[0].name(),
        NamedGroup::X25519MLKEM768,
        "hybrid post-quantum group must be preferred"
    );

    assert!(
        install_process_crypto_provider().is_err(),
        "a second install is a programmer error"
    );
}
