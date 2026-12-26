// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Counts what the agent sends to and receives from the model during one run.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};

use zeph_core::runtime_layer::{LayerContext, RuntimeLayer};
use zeph_llm::provider::{ChatResponse, Message, MessagePart, ToolDefinition};

const PATCH_TOOL: &str = "skill_state_patch";
const PATCH_ACCEPTED: &str = "State recorded.";
const CLEARED_MARKER: &str = "absorbed into skill state";

/// Counters of one run, as seen at the provider boundary of the tool loop.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Observed {
    pub(super) requests: u32,
    /// The latest request got a response.
    pub(super) last_request_answered: bool,
    pub(super) responses: u32,
    pub(super) tool_calls: u32,
    pub(super) patches_accepted: u32,
    pub(super) patches_rejected: u32,
    /// Largest number of tool results found cleared in one request.
    pub(super) cleared_results: u32,
    pub(super) patch_tool_offered: bool,
    pub(super) skill_body_seen: bool,
    counted_results_at: Option<usize>,
}

/// Observe-only [`RuntimeLayer`] behind [`Observed`].
#[derive(Debug)]
pub(super) struct Observer {
    /// A line of the skill body that must reach the model.
    marker: String,
    observed: Mutex<Observed>,
}

impl Observer {
    pub(super) fn new(marker: String) -> Self {
        Self {
            marker,
            observed: Mutex::default(),
        }
    }

    pub(super) fn snapshot(&self) -> Observed {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Observed> {
        self.observed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn request(&self, messages: &[Message], tools: &[ToolDefinition]) {
        let mut seen = self.lock();
        seen.requests += 1;
        seen.last_request_answered = false;
        seen.patch_tool_offered |= tools.iter().any(|t| t.name.as_str() == PATCH_TOOL);
        seen.skill_body_seen |= messages.iter().any(|m| m.content.contains(&self.marker));
        let cleared = messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter(|p| {
                matches!(p, MessagePart::ToolResult { content, .. } if content.contains(CLEARED_MARKER))
            })
            .count();
        seen.cleared_results = seen
            .cleared_results
            .max(u32::try_from(cleared).unwrap_or(u32::MAX));
        count_patch_results(&mut seen, messages);
    }
}

/// Classify the patch calls of the latest tool batch once. Call ids repeat between responses, so
/// results are matched only against the assistant message right before them.
fn count_patch_results(seen: &mut Observed, messages: &[Message]) {
    let is_result = |m: &Message| {
        m.parts
            .iter()
            .any(|p| matches!(p, MessagePart::ToolResult { .. }))
    };
    let Some(at) = messages.iter().rposition(is_result) else {
        return;
    };
    if seen.counted_results_at.is_some_and(|counted| at <= counted) {
        return;
    }
    seen.counted_results_at = Some(at);
    let (Some(calls), Some(results)) = (
        at.checked_sub(1).and_then(|i| messages.get(i)),
        messages.get(at),
    ) else {
        return;
    };
    for part in &calls.parts {
        let MessagePart::ToolUse { id, name, .. } = part else {
            continue;
        };
        if name != PATCH_TOOL {
            continue;
        }
        let accepted = results.parts.iter().any(|p| {
            matches!(p, MessagePart::ToolResult { tool_use_id, content, .. }
                if tool_use_id == id && content.contains(PATCH_ACCEPTED))
        });
        if accepted {
            seen.patches_accepted += 1;
        } else {
            seen.patches_rejected += 1;
        }
    }
}

impl RuntimeLayer for Observer {
    fn before_chat<'a>(
        &'a self,
        _ctx: &'a LayerContext<'_>,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
    ) -> Pin<Box<dyn Future<Output = Option<ChatResponse>> + Send + 'a>> {
        self.request(messages, tools);
        Box::pin(std::future::ready(None))
    }

    fn after_chat<'a>(
        &'a self,
        _ctx: &'a LayerContext<'_>,
        response: &'a ChatResponse,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let mut seen = self.lock();
        seen.last_request_answered = true;
        seen.responses += 1;
        if let ChatResponse::ToolUse { content, .. } = response {
            seen.tool_calls += u32::try_from(content.tool_calls().count()).unwrap_or(u32::MAX);
        }
        Box::pin(std::future::ready(()))
    }
}

#[cfg(test)]
mod tests {
    use zeph_llm::provider::Role;

    use super::*;

    fn batch(results: &[(&str, &str, &str)]) -> [Message; 2] {
        let calls = results
            .iter()
            .map(|(id, name, _)| MessagePart::ToolUse {
                id: (*id).into(),
                name: (*name).to_owned(),
                input: serde_json::json!({}),
            })
            .collect();
        let outputs = results
            .iter()
            .map(|(id, _, content)| MessagePart::ToolResult {
                tool_use_id: (*id).into(),
                content: (*content).to_owned(),
                is_error: false,
            })
            .collect();
        [
            Message::from_parts(Role::Assistant, calls),
            Message::from_parts(Role::User, outputs),
        ]
    }

    #[test]
    fn patch_results_are_counted_once_even_when_call_ids_repeat() {
        let observer = Observer::new("marker".into());
        let mut history = batch(&[
            ("call_0", PATCH_TOOL, PATCH_ACCEPTED),
            ("call_1", "bash", PATCH_ACCEPTED),
        ])
        .to_vec();
        observer.request(&history, &[]);
        observer.request(&history, &[]);
        history.extend(batch(&[(
            "call_0",
            PATCH_TOOL,
            "Error: patch rejected (x). State unchanged; send a corrected patch.",
        )]));
        observer.request(&history, &[]);
        let seen = observer.snapshot();
        assert_eq!((seen.patches_accepted, seen.patches_rejected), (1, 1));
        assert_eq!(seen.requests, 3);
        assert!(!seen.skill_body_seen);
    }
}
