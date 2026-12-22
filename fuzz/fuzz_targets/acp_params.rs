// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![no_main]

use libfuzzer_sys::fuzz_target;
use zeph_acp::fuzzing::{EXT_METHODS, LSP_METHODS, ext_method_params, lsp_params};

// The first byte picks the method, the rest is its JSON parameters.
fuzz_target!(|data: &[u8]| {
    let Some((&selector, params)) = data.split_first() else {
        return;
    };
    let Ok(params) = std::str::from_utf8(params) else {
        return;
    };
    let index = usize::from(selector) % (EXT_METHODS.len() + LSP_METHODS.len());
    if let Some(method) = EXT_METHODS.get(index) {
        ext_method_params(method, params);
    } else {
        lsp_params(LSP_METHODS[index - EXT_METHODS.len()], params);
    }
});
