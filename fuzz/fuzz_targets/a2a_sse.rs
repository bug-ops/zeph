// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![no_main]

use std::num::NonZeroUsize;

use libfuzzer_sys::fuzz_target;

// The first byte picks the chunk size, so event boundaries also split across chunks.
fuzz_target!(|data: &[u8]| {
    let Some((&chunk, body)) = data.split_first() else {
        return;
    };
    zeph_a2a::fuzzing::sse_events(body, NonZeroUsize::MIN.saturating_add(usize::from(chunk)));
});
