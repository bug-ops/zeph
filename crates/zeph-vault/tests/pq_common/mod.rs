// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fixtures for the post-quantum vault tests: a pre-migration x25519 vault in a temp dir.
#![expect(deprecated, reason = "the fixtures build pre-migration x25519 vaults")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use age::secrecy::ExposeSecret as _;

pub fn temp_paths() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("vault-key.txt");
    let vault = dir.path().join("secrets.age");
    (dir, key, vault)
}

pub struct LegacyKey {
    pub secret: String,
}

impl LegacyKey {
    pub fn can_decrypt(&self, ciphertext: &[u8]) -> bool {
        let identity = age::x25519::Identity::from_str(&self.secret).unwrap();
        let Ok(decryptor) = age::Decryptor::new(ciphertext) else {
            return false;
        };
        decryptor
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .is_ok_and(|mut r| r.read_to_end(&mut Vec::new()).is_ok())
    }
}

/// Writes a vault holding `A = 1`, wrapped to a fresh x25519 identity.
pub fn legacy_vault(key: &Path, vault: &Path) -> LegacyKey {
    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public();
    let secret = identity.to_string().expose_secret().to_owned();
    std::fs::write(key, format!("{secret}\n")).unwrap();

    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .unwrap();
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).unwrap();
    writer.write_all(br#"{"A":"1"}"#).unwrap();
    writer.finish().unwrap();
    std::fs::write(vault, out).unwrap();
    LegacyKey { secret }
}
