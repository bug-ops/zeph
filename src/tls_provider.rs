// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Process-wide rustls crypto provider selection.
//!
//! Installs aws-lc-rs as the default provider so every rustls consumer in the process
//! negotiates the hybrid post-quantum `X25519MLKEM768` key exchange when the peer supports it.

/// Installs the aws-lc-rs provider (hybrid `X25519MLKEM768` preferred) as the process default.
///
/// Must be called at most once, before any TLS connection is created. A second call is a
/// programmer error and returns an error.
///
/// # Errors
///
/// Returns an error when a default provider is already installed.
pub(crate) fn install_process_crypto_provider() -> anyhow::Result<()> {
    todo!("T4: install aws-lc-rs default provider")
}

#[cfg(test)]
mod tests;
