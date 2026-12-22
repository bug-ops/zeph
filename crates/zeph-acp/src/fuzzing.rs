// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Entry points for the `fuzz/` targets; not a stable API.
//!
//! JSON-RPC framing is decoded by the external protocol SDK and is not covered here.

/// Extension methods whose parameters this crate decodes itself.
pub const EXT_METHODS: [&str; 7] = [
    "_session/list",
    "_session/get",
    "_session/delete",
    "_session/export",
    "_session/import",
    "_agent/tools",
    "_agent/working_dir/update",
];

/// LSP payloads received from the client; `lsp/diagnostics` is a response, not a notification.
pub const LSP_METHODS: [&str; 3] = ["lsp/publishDiagnostics", "lsp/didSave", "lsp/diagnostics"];

/// Decode `params` as the parameters of the extension method `method`, discarding the result.
pub fn ext_method_params(method: &str, params: &str) {
    crate::custom::decode_params(method, params);
}

/// Decode `params` as the LSP payload of `method`, discarding the result.
pub fn lsp_params(method: &str, params: &str) {
    crate::agent::decode_notification(method, params);
}
