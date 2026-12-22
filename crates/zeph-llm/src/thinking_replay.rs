// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Outcome of the provider's thinking-block prefix check for one request.

use anthropic::types::beta::messages::{
    BetaInputTransformation, BetaThinkingDroppedInputTransformationReason as Reason,
};

/// Whether the thinking blocks sent in a request survived the provider's prefix check.
///
/// Claude models with preserved thinking bind each thinking block to the conversation prefix it
/// was produced under. With `drop_block`, a mismatching block and everything after it is
/// silently dropped and reported back; callers use that to strip the same thinking from their
/// own history so later requests stay append-only.
///
/// # Examples
///
/// ```
/// use zeph_llm::ThinkingReplay;
///
/// assert_eq!(ThinkingReplay::default(), ThinkingReplay::Intact);
/// let dropped = ThinkingReplay::Dropped { first_message_index: 3 };
/// assert!(matches!(dropped, ThinkingReplay::Dropped { first_message_index: 3 }));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingReplay {
    /// Every thinking block was accepted, or the model does not run the check.
    #[default]
    Intact,
    /// Thinking was dropped starting at this index of the `messages` slice passed to the provider.
    ///
    /// Providers translate the wire `messages[]` position they dropped from back to the index
    /// of the history message that produced it (hidden messages filtered, system messages
    /// hoisted, adjacent same-role messages coalesced), so stripping thinking from this index
    /// onward covers the dropped blocks.
    Dropped {
        /// First history-message index whose thinking was dropped.
        first_message_index: usize,
    },
}

impl ThinkingReplay {
    /// Combine two reports of the same request: the lower dropped index wins.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::ThinkingReplay::{Dropped, Intact};
    ///
    /// assert_eq!(Intact.merge(Intact), Intact);
    /// assert_eq!(
    ///     Intact.merge(Dropped { first_message_index: 4 }),
    ///     Dropped { first_message_index: 4 }
    /// );
    /// assert_eq!(
    ///     Dropped { first_message_index: 7 }.merge(Dropped { first_message_index: 2 }),
    ///     Dropped { first_message_index: 2 }
    /// );
    /// ```
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Intact, o) | (o, Self::Intact) => o,
            (
                Self::Dropped {
                    first_message_index: a,
                },
                Self::Dropped {
                    first_message_index: b,
                },
            ) => Self::Dropped {
                first_message_index: a.min(b),
            },
        }
    }

    /// Rewrite the dropped index with `f`, e.g. to translate a wire position into a history
    /// index. [`Intact`](Self::Intact) is returned unchanged.
    #[must_use]
    pub fn map_index(self, f: impl FnOnce(usize) -> usize) -> Self {
        match self {
            Self::Intact => Self::Intact,
            Self::Dropped {
                first_message_index,
            } => Self::Dropped {
                first_message_index: f(first_message_index),
            },
        }
    }
}

impl ThinkingReplay {
    /// Fold `input_transformations` into the lowest dropped message index.
    ///
    /// A dropped entry whose path cannot be parsed counts as index 0, which strips a superset.
    /// Model and organization mismatches leave the caller's history valid; any other reason
    /// (prefix mismatch, an unknown one) invalidates it.
    pub(crate) fn from_transformations(transformations: &[BetaInputTransformation]) -> Self {
        transformations
            .iter()
            .filter_map(|t| match t {
                BetaInputTransformation::ThinkingDropped(d)
                    if !matches!(
                        d.reason,
                        Reason::ModelBindingMismatch | Reason::OrganizationBindingMismatch
                    ) =>
                {
                    Some(message_index_from_path(&d.path).unwrap_or(0))
                }
                _ => None,
            })
            .min()
            .map_or(Self::Intact, |first_message_index| Self::Dropped {
                first_message_index,
            })
    }
}

/// Parse the message index out of a path such as `messages.3.content.0`.
fn message_index_from_path(path: &str) -> Option<usize> {
    path.strip_prefix("messages.")?
        .split('.')
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::reply::lenient_transformation;

    fn dropped(path: &str, reason: &str) -> BetaInputTransformation {
        lenient_transformation(&serde_json::json!({
            "type": "thinking_dropped", "path": path, "reason": reason
        }))
        .expect("builds")
    }

    fn other(kind: &str) -> BetaInputTransformation {
        let json = serde_json::json!({ "type": kind, "path": "messages.1.content.0", "reason": "prefix_binding_mismatch" });
        let parsed: anthropic::Unvalidated<BetaInputTransformation> =
            json.to_string().parse().expect("parses");
        BetaInputTransformation::try_from(parsed).expect("valid")
    }

    #[test]
    fn empty_is_intact() {
        assert_eq!(
            ThinkingReplay::from_transformations(&[]),
            ThinkingReplay::Intact
        );
    }

    #[test]
    fn lowest_dropped_index_wins() {
        let t = [
            dropped("messages.7.content.0", "prefix_binding_mismatch"),
            dropped("messages.3.content.0", "prefix_binding_mismatch"),
        ];
        assert_eq!(
            ThinkingReplay::from_transformations(&t),
            ThinkingReplay::Dropped {
                first_message_index: 3
            }
        );
    }

    #[test]
    fn allowed_and_unknown_entries_are_ignored() {
        let t = [other("thinking_mismatch_allowed"), other("something_new")];
        assert_eq!(
            ThinkingReplay::from_transformations(&t),
            ThinkingReplay::Intact
        );
    }

    #[test]
    fn only_prefix_mismatch_and_unknown_reasons_invalidate_history() {
        for (reason, expected) in [
            ("prefix_binding_mismatch", true),
            ("brand_new_reason", true),
            ("model_binding_mismatch", false),
            ("organization_binding_mismatch", false),
        ] {
            let t = [dropped("messages.2.content.0", reason)];
            let replay = ThinkingReplay::from_transformations(&t);
            assert_eq!(
                matches!(replay, ThinkingReplay::Dropped { .. }),
                expected,
                "{reason}"
            );
        }
    }

    #[test]
    fn unparseable_path_strips_everything() {
        let t = [dropped("weird", "prefix_binding_mismatch")];
        assert_eq!(
            ThinkingReplay::from_transformations(&t),
            ThinkingReplay::Dropped {
                first_message_index: 0
            }
        );
    }
}
