// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-conversation guard over the request prefix the Claude API sees.
//!
//! A conversation that stays append-only keeps its prompt cache and its preserved thinking
//! blocks valid. The guard fingerprints the wire projection of every request (system, tools and
//! each wire message, `cache_control` excluded) and compares it with the fingerprint of the
//! previous successful request of the same conversation. When something before the tail changed,
//! it reports where, so the caller can drop the thinking from that point on instead of sending
//! blocks the API will reject or silently discard.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use anthropic::Nullable;
use anthropic::types::beta::messages::{
    BetaMessageContentParam, BetaMessageParam, BetaTextBlockParam,
};
use parking_lot::Mutex;

use crate::provider::ConversationKey;

use super::cache::cache_control_mut;
use super::request::content_mut;

/// Conversations tracked at once; the oldest is evicted first.
const CAPACITY: usize = 16;

/// Hashes of one request's wire prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WireFingerprint {
    system: u64,
    tools: u64,
    messages: Vec<u64>,
}

/// What changed relative to the previous request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DivergenceReason {
    /// The system blocks differ.
    System,
    /// The tool set differs.
    Tools,
    /// A message before the tail differs.
    Message,
}

impl DivergenceReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Tools => "tools",
            Self::Message => "message",
        }
    }
}

/// First point at which a request no longer extends the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Divergence {
    pub reason: DivergenceReason,
    /// Wire `messages[]` index; 0 for a system or tools change.
    pub wire_index: usize,
}

fn hash_one(value: &impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Feeds serialized JSON into a [`Hasher`] without buffering it.
struct HashWriter<'a, H>(&'a mut H);

impl<H: Hasher> std::io::Write for HashWriter<'_, H> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Hash of the wire JSON of `message`, unknown fields and block variants included.
///
/// `cache_control` is left out, and string content hashes like a single text block: both move
/// with the cache breakpoint and neither changes the prefix the API reads.
#[expect(
    clippy::expect_used,
    reason = "SDK params have string keys only and the writer never fails"
)]
fn hash_message(message: &BetaMessageParam) -> u64 {
    let mut normalized = message.clone();
    if let Some(content) = content_mut(&mut normalized) {
        match content {
            BetaMessageContentParam::Text(text) => {
                let block = BetaTextBlockParam::new(std::mem::take(text));
                *content = BetaMessageContentParam::Blocks(vec![block.into()]);
            }
            BetaMessageContentParam::Blocks(blocks) => {
                for slot in blocks.iter_mut().filter_map(cache_control_mut) {
                    *slot = Nullable::Unset;
                }
            }
            _ => {}
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_writer(HashWriter(&mut hasher), &normalized).expect("wire message serializes");
    hasher.finish()
}

impl WireFingerprint {
    /// Fingerprint the request prefix. `tools` is the hash of the tool definitions
    /// ([`super::cache::tool_cache_key`]).
    #[tracing::instrument(name = "llm.claude.prefix_fingerprint", skip_all, fields(messages = messages.len()))]
    pub(super) fn of(
        system: Option<&[BetaTextBlockParam]>,
        tools: u64,
        messages: &[BetaMessageParam],
    ) -> Self {
        let system_texts: Vec<&str> = system
            .unwrap_or_default()
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        Self {
            system: hash_one(&system_texts),
            tools,
            messages: messages.iter().map(hash_message).collect(),
        }
    }

    /// Where `self` stops extending `previous`, or `None` when it is an extension or a prefix.
    ///
    /// A shorter request whose messages all match (an error pop) is not a divergence.
    pub(super) fn divergence_from(&self, previous: &Self) -> Option<Divergence> {
        if self.system != previous.system {
            return Some(Divergence {
                reason: DivergenceReason::System,
                wire_index: 0,
            });
        }
        if self.tools != previous.tools {
            return Some(Divergence {
                reason: DivergenceReason::Tools,
                wire_index: 0,
            });
        }
        self.messages
            .iter()
            .zip(&previous.messages)
            .position(|(new, old)| new != old)
            .map(|wire_index| Divergence {
                reason: DivergenceReason::Message,
                wire_index,
            })
    }
}

/// Fingerprints of the last successful request per conversation, bounded to [`CAPACITY`].
#[derive(Debug, Default)]
pub(super) struct PrefixGuard {
    entries: Mutex<VecDeque<(ConversationKey, WireFingerprint)>>,
}

impl PrefixGuard {
    /// Fingerprint stored for `key`, if any.
    pub(super) fn previous(&self, key: ConversationKey) -> Option<WireFingerprint> {
        self.entries
            .lock()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, fp)| fp.clone())
    }

    /// Record `fingerprint` as the latest successful request of `key`.
    pub(super) fn store(&self, key: ConversationKey, fingerprint: WireFingerprint) {
        let mut entries = self.entries.lock();
        entries.retain(|(k, _)| *k != key);
        if entries.len() == CAPACITY {
            entries.pop_front();
        }
        entries.push_back((key, fingerprint));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_message(role: &str, text: &str) -> BetaMessageParam {
        match role {
            "assistant" => BetaMessageParam::assistant(text),
            _ => BetaMessageParam::user(text),
        }
    }

    fn fp(system: &str, tools: u64, messages: &[BetaMessageParam]) -> WireFingerprint {
        let blocks = [BetaTextBlockParam::new(system)];
        WireFingerprint::of(Some(&blocks), tools, messages)
    }

    #[test]
    fn extension_and_shrink_are_not_divergence() {
        let a = [text_message("user", "a"), text_message("assistant", "b")];
        let longer = [
            text_message("user", "a"),
            text_message("assistant", "b"),
            text_message("user", "c"),
        ];
        let prev = fp("s", 1, &a);
        assert_eq!(fp("s", 1, &longer).divergence_from(&prev), None);
        assert_eq!(prev.divergence_from(&fp("s", 1, &longer)), None);
    }

    #[test]
    fn changed_message_reports_its_wire_index() {
        let prev = fp(
            "s",
            1,
            &[text_message("user", "a"), text_message("assistant", "b")],
        );
        let now = fp(
            "s",
            1,
            &[text_message("user", "a"), text_message("assistant", "x")],
        );
        assert_eq!(
            now.divergence_from(&prev),
            Some(Divergence {
                reason: DivergenceReason::Message,
                wire_index: 1
            })
        );
    }

    #[test]
    fn system_or_tools_change_diverges_at_zero() {
        let msgs = [text_message("user", "a")];
        let prev = fp("s", 1, &msgs);
        assert_eq!(
            fp("t", 1, &msgs).divergence_from(&prev),
            Some(Divergence {
                reason: DivergenceReason::System,
                wire_index: 0
            })
        );
        assert_eq!(
            fp("s", 2, &msgs).divergence_from(&prev),
            Some(Divergence {
                reason: DivergenceReason::Tools,
                wire_index: 0
            })
        );
    }

    #[test]
    fn cache_control_and_text_shape_do_not_change_the_hash() {
        let plain = text_message("user", "a");
        let marked = BetaTextBlockParam::new("a")
            .cache_control(super::super::cache::build_cache_control(None));
        let block = BetaMessageParam::user(vec![marked]);
        assert_eq!(hash_message(&plain), hash_message(&block));
    }

    #[test]
    fn unknown_fields_and_block_variants_change_the_hash() {
        let parse = |content: serde_json::Value| {
            serde_json::from_value::<BetaMessageParam>(serde_json::json!({
                "role": "user",
                "content": [content]
            }))
            .unwrap()
        };
        let plain = parse(serde_json::json!({"type": "text", "text": "a"}));
        let extra = parse(serde_json::json!({"type": "text", "text": "a", "extra": 1}));
        let unknown = |v: u8| parse(serde_json::json!({"type": "new_kind", "v": v}));
        assert_ne!(hash_message(&plain), hash_message(&extra));
        assert_ne!(hash_message(&unknown(1)), hash_message(&unknown(2)));
    }

    #[test]
    fn store_is_bounded_and_keyed() {
        let guard = PrefixGuard::default();
        let msgs = [text_message("user", "a")];
        for key in 0..40u64 {
            guard.store(ConversationKey(key), fp("s", key, &msgs));
        }
        assert_eq!(guard.len(), CAPACITY);
        assert!(guard.previous(ConversationKey(0)).is_none());
        assert!(guard.previous(ConversationKey(39)).is_some());
        guard.store(ConversationKey(39), fp("s", 99, &msgs));
        assert_eq!(guard.len(), CAPACITY);
        assert_eq!(
            guard.previous(ConversationKey(39)).map(|f| f.tools),
            Some(99)
        );
    }
}
