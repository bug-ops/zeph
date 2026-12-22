// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Process-wide rustls crypto provider selection.
//!
//! Installs aws-lc-rs as the default provider so every rustls consumer in the process
//! negotiates the hybrid post-quantum `X25519MLKEM768` key exchange when the peer supports it.
//! This also covers tonic via qdrant-client, which still links `ring` but consults the process
//! default first, and reqwest 0.12 via teloxide, which has no provider of its own and panics
//! when none is installed.

/// Installs the aws-lc-rs provider (hybrid `X25519MLKEM768` preferred) as the process default.
///
/// Must be called at most once, before any TLS connection is created. A second call is a
/// programmer error and returns an error.
///
/// # Errors
///
/// Returns an error when a default provider is already installed.
pub(crate) fn install_process_crypto_provider() -> anyhow::Result<()> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| {
            anyhow::anyhow!("a process-default rustls CryptoProvider was already installed")
        })
}

#[cfg(test)]
mod tests;
