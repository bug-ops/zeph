// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Entry points for the `fuzz/` targets; not a stable API.
//!
//! Each function runs a private wire decoder over untrusted bytes and discards the result, so
//! only panics and hangs are observable.

use std::num::NonZeroUsize;

use futures::{FutureExt as _, StreamExt as _};

use crate::client::task_events;
use crate::error::A2aError;

/// Decode `data` as a streaming response body delivered in chunks of `chunk_len` bytes.
pub fn sse_events(data: &[u8], chunk_len: NonZeroUsize) {
    let chunks = data.chunks(chunk_len.get()).map(Ok::<_, A2aError>);
    let events = task_events(futures::stream::iter(chunks));
    // Every chunk is ready at once, so a single poll drains the stream.
    let _ = events.collect::<Vec<_>>().now_or_never();
}

/// Decode `data` as a JSON-RPC request body, including its method parameters.
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub fn jsonrpc_request(data: &[u8]) {
    crate::server::decode_request(data);
}
