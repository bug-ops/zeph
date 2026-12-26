// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PII filter: regex-based scrubber for email, phone, SSN, credit card numbers, and (opt-in)
//! a capitalized-word-sequence personal-name heuristic.
//!
//! Applied to tool outputs before they enter LLM context and before debug dumps are written.
//! Configured under `[security.pii_filter]` in the agent config file.
//!
//! # Core types
//!
//! - [`PiiFilter`] — stateless scrubber; construct from [`PiiFilterConfig`].
//! - [`PiiSpan`] — byte-offset span of a detected PII entity.
//! - [`build_char_to_byte_map`] — helper to convert NER character offsets to byte offsets.
//! - [`merge_spans`] — merge overlapping spans before redaction.
//! - [`redact_spans`] — redact a sorted, non-overlapping span list in one pass.
//!
//! # Quick Start
//!
//! ```rust
//! use zeph_sanitizer::pii::PiiFilter;
//! use zeph_config::PiiFilterConfig;
//!
//! let filter = PiiFilter::new(PiiFilterConfig { enabled: true, ..Default::default() });
//! let scrubbed = filter.scrub("contact user@example.com for details");
//! assert!(scrubbed.contains("[PII:email]"));
//! assert!(!scrubbed.contains("user@example.com"));
//! ```

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};

pub use zeph_config::{CustomPiiPattern, PiiFilterConfig};

// ---------------------------------------------------------------------------
// Built-in patterns
// ---------------------------------------------------------------------------

/// Email: tightened to reduce false positives on code patterns.
///
/// - TLD restricted to 2-6 alpha chars
/// - Local part minimum 2 chars, restricted to `[a-zA-Z0-9._%+-]`
/// - Domain labels must be purely alphabetic (rejects `@v2.config`, `@2host.io`,
///   `@office365.com`). This is intentionally strict: the PII filter prefers
///   false negatives over false positives on tool output content.
/// - Rejects `@localhost` (no dot in domain)
///
/// Known limitation: purely-alphabetic code-style patterns such as
/// `decorator@factory.method` are not rejected because they are
/// indistinguishable from a real hostname without a TLD allowlist.
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
pub(crate) static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-zA-Z0-9._%+\-]{2,}@(?:[a-zA-Z]+\.)+[a-zA-Z]{2,6}").expect("valid EMAIL_RE")
});

/// US phone numbers, optional country code.
///
/// At least one delimiter (a closing parenthesis after the area code, or a separator
/// between digit groups) is required somewhere in the number. A bare, undelimited run of
/// 10 digits (e.g. a Unix epoch timestamp such as `1783259155`, a PID, or a byte count)
/// satisfies `\d{3}\d{3}\d{4}` and is indistinguishable from a real phone number without
/// this requirement — this was the root cause of ordinary numeric tool output being
/// misredacted as `[PII:phone]` (#5702). The three alternatives below each force a
/// delimiter in a different position so that `555-123-4567`, `(555) 123-4567`, and
/// `555.123.4567` all still match.
///
/// `\b` cannot match immediately before a leading `(` (both are non-word-adjacent-to-space,
/// so no boundary exists there); as with the pre-existing `+` handling below, the opening
/// parenthesis is therefore left unredacted and the match starts at the digits, using the
/// closing `)` as the delimiter signal instead — consistent with the already-documented
/// behavior that a leading `+` is left in the clear (see `scrubs_us_phone_with_country_code`).
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
static PHONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(\+?1[-.\s]?)?(?:\d{3}\)[-.\s]?\d{3}[-.\s]?\d{4}|\d{3}[-.\s]\d{3}[-.\s]?\d{4}|\d{3}[-.\s]?\d{3}[-.\s]\d{4})\b",
    )
    .expect("valid PHONE_RE")
});

/// US Social Security Number (NNN-NN-NNNN).
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
pub(crate) static SSN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{3}-\d{2}-\d{4}\b").expect("valid SSN_RE"));

/// Credit card number: 16 digits in groups of 4 (space or dash separated, or bare).
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
static CREDIT_CARD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{4}[-\s]?){3}\d{4}\b").expect("valid CREDIT_CARD_RE"));

// ---------------------------------------------------------------------------
// UUID exemption (#7462)
// ---------------------------------------------------------------------------

/// Canonical RFC 9562 UUID (version 1-8, variant `10xx`).
///
/// Deliberately narrower than any 8-4-4-4-12 hex run, so that the exemption from the numeric
/// detectors stays as small as possible.
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}",
    )
    .expect("valid UUID_RE")
});

/// Overwrite every delimited UUID with the same number of `x` bytes.
///
/// Byte offsets and word boundaries at the UUID edges are unchanged, so spans found in the
/// result apply to `text`. Searching a masked copy, rather than discarding matches that overlap
/// a UUID, also keeps a match that starts in UUID digits from consuming the head of the real
/// number that follows.
fn mask_uuids(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut masked: Option<String> = None;
    for m in UUID_RE.find_iter(text) {
        let glued = [m.start().checked_sub(1), Some(m.end())]
            .into_iter()
            .flatten()
            .any(|i| bytes.get(i).is_some_and(u8::is_ascii_alphanumeric));
        if !glued {
            masked
                .get_or_insert_with(|| text.to_owned())
                .replace_range(m.range(), &"x".repeat(m.len()));
        }
    }
    masked.map_or(Cow::Borrowed(text), Cow::Owned)
}

// ---------------------------------------------------------------------------
// Name heuristic (#5530): compensating control for weak NER-model recall on
// free-text personal names.
// ---------------------------------------------------------------------------

/// Titlecase word, ASCII-only (English-language scope; accented and non-Latin names such as
/// `José` or Cyrillic/CJK names are not matched — a known, accepted limitation of this
/// heuristic, not a bug). Two shapes are matched:
///
/// - `[A-Z][a-z]+(?:['-][A-Z][a-z]*)*` — a leading capital followed by one or more lowercase
///   letters (e.g. `John`, `Smith`), optionally extended by apostrophe/hyphen-joined compound
///   segments (e.g. `Smith-Jones`) so a hyphenated surname is captured as a single token instead
///   of splitting into two separate matches that would otherwise leave the second half
///   unredacted (#5530 review S3).
/// - `[A-Z]'[A-Z][a-z]+(?:['-][A-Z][a-z]*)*` — a single leading capital immediately followed by
///   an apostrophe and a second capitalized segment (e.g. `O'Brien`, `D'Angelo`), for surnames
///   with no lowercase letters before the apostrophe. This branch carries the same
///   apostrophe/hyphen compound-continuation group as the primary branch, so a surname that is
///   both apostrophe-prefixed and hyphenated (e.g. `O'Brien-Doyle`) is captured as a single
///   token instead of splitting at the hyphen and leaking the second half in the clear (#5530
///   review S3, compound case).
///
/// Anchored on word boundaries so it never matches inside a larger mixed-case token (e.g.
/// `iPhone`, `McDonald`) and never matches ALL-CAPS acronyms (e.g. `API`, `URL`) or bare single
/// letters, since both branches require at least one lowercase letter in the token.
#[expect(
    clippy::expect_used,
    reason = "constant pattern, compiled by the tests"
)]
static CAPITALIZED_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Z](?:[a-z]+(?:['-][A-Z][a-z]*)*|'[A-Z][a-z]+(?:['-][A-Z][a-z]*)*)\b")
        .expect("valid CAPITALIZED_WORD_RE")
});

/// Common capitalized words that are not personal names: sentence-initial function
/// words, calendar terms, and common acronyms/abbreviations that happen to be
/// Titlecase. Matched case-sensitively against the exact token text.
static NAME_STOPLIST: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "The",
        "This",
        "That",
        "These",
        "Those",
        "There",
        "Here",
        "It",
        "A",
        "An",
        "If",
        "When",
        "While",
        "After",
        "Before",
        "Since",
        "Because",
        "Although",
        "However",
        "Therefore",
        "Moreover",
        "Furthermore",
        "Meanwhile",
        "Otherwise",
        "Please",
        "Note",
        "Warning",
        "Error",
        "Example",
        "Yes",
        "No",
        "Ok",
        "Okay",
        "Thanks",
        "Hello",
        "Hi",
        "Dear",
        "Sincerely",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ]
    .into_iter()
    .collect()
});

/// Detect personal-name-shaped spans: runs of 2+ consecutive Titlecase tokens (separated by
/// exactly one space, nothing else) that are not stoplisted.
///
/// Sentence-initial non-name capitalization (e.g. `"The quick brown fox"`) is excluded purely
/// via [`NAME_STOPLIST`] membership of the leading word, not by position — an earlier revision
/// unconditionally dropped the leading token of any sentence-initial run, which silently
/// defeated the heuristic for the extremely common `"<FirstName> <LastName> is/does ..."`
/// sentence shape (e.g. `"John Smith is the CEO."` redacted nothing, since "John" is not
/// stoplisted; #5530 review S2). Relying solely on the stoplist preserves the false-positive
/// avoidance for real non-name sentence starters without that false-negative.
///
/// Single first names alone (e.g. `"Reach out to Marcus"`) are never flagged — this heuristic
/// only fires on 2+-token runs, by design (mitigates, does not eliminate, the underlying
/// NER-recall gap on free-text names).
///
/// This is an additive, non-ML compensating control for the confirmed weak spot in the
/// NER PII model's free-text name recall (#5530) — it runs independently of any NER
/// backend and unions its spans in the same way `EMAIL`/`PHONE`/`SSN`/`CREDIT_CARD` spans do.
fn detect_name_spans(text: &str) -> Vec<PiiSpan> {
    let matches: Vec<regex::Match<'_>> = CAPITALIZED_WORD_RE
        .find_iter(text)
        .filter(|m| !NAME_STOPLIST.contains(m.as_str()))
        .collect();

    matches
        .chunk_by(|left, right| text.get(left.end()..right.start()) == Some(" "))
        .filter_map(|run| match run {
            [first, .., last] => Some(PiiSpan {
                label: "name".to_owned(),
                start: first.start(),
                end: last.end(),
            }),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Internal pattern record
// ---------------------------------------------------------------------------

/// Which view of the text a built-in detector searches.
#[derive(Clone, Copy)]
enum SearchScope {
    WholeText,
    /// Digit-run detectors: a UUID group is never a phone, SSN or card number.
    OutsideUuids,
}

#[derive(Clone)]
struct PiiPattern {
    regex: Regex,
    label: &'static str,
    scope: SearchScope,
}

impl PiiPattern {
    fn find_spans(&self, text: &str) -> Vec<PiiSpan> {
        let haystack = match self.scope {
            SearchScope::WholeText => Cow::Borrowed(text),
            SearchScope::OutsideUuids => mask_uuids(text),
        };
        self.regex
            .find_iter(&haystack)
            .map(|m| PiiSpan {
                label: self.label.to_owned(),
                start: m.start(),
                end: m.end(),
            })
            .collect()
    }
}

#[derive(Clone)]
struct CustomPiiPatternCompiled {
    regex: Regex,
    replacement: String,
}

// ---------------------------------------------------------------------------
// PiiSpan
// ---------------------------------------------------------------------------

/// A detected PII span with byte offsets into the original text.
///
/// **Offsets are always byte offsets** (not character offsets). This differs from
/// `NerSpan` which uses character offsets from the `HuggingFace` tokenizers library.
/// Convert NER character offsets to byte offsets with [`build_char_to_byte_map`]
/// before creating a `PiiSpan` from an `NerSpan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiiSpan {
    /// Entity label (e.g. `"email"`, `"phone"`, `"PERSON"`).
    pub label: String,
    /// Byte offset of the first byte of the span in the original text.
    pub start: usize,
    /// Byte offset one past the last byte of the span (exclusive).
    pub end: usize,
}

/// Build a mapping from character index to byte index for `text` (O(n)).
///
/// The returned `Vec` has length `text.chars().count() + 1`. Index `i` gives the byte
/// offset of the `i`-th character. The sentinel at index `chars().count()` equals
/// `text.len()`, which is the correct byte offset for a span ending at the last character.
///
/// Use this to convert NER character offsets (from `NerSpan::start`/`end`) to byte
/// offsets suitable for `PiiSpan` and string slicing.
#[must_use]
pub fn build_char_to_byte_map(text: &str) -> Vec<usize> {
    let mut map: Vec<usize> = text.char_indices().map(|(bi, _)| bi).collect();
    map.push(text.len()); // sentinel
    map
}

/// Merge overlapping or adjacent spans into the minimal covering set.
///
/// Input is sorted by `start` (ascending), then `end` (descending) so that contained spans
/// are consumed before the outer span is closed. When spans overlap (`start < other.end`),
/// they are merged into a single span covering the union. The label of the first (leftmost)
/// span in each merged group is kept.
#[must_use]
pub fn merge_spans(mut spans: Vec<PiiSpan>) -> Vec<PiiSpan> {
    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut merged: Vec<PiiSpan> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut() {
            // `start < last.end` handles proper overlap; `start == last.end` is adjacent.
            // Both cases merge per M1 recommendation (use `<` not `<=` for near-duplicates).
            if span.start < last.end {
                last.end = last.end.max(span.end);
                continue;
            }
        }
        merged.push(span);
    }
    merged
}

/// Redact `spans` from `text` in a single pass, replacing each with `[PII:<label>]`.
///
/// `spans` must be sorted by `start` offset (ascending) and non-overlapping (use
/// [`merge_spans`] first). Offsets should align to UTF-8 character boundaries; a span that does
/// not is widened to the nearest enclosing boundaries (and clamped to the text) so the covered
/// text is still redacted rather than leaked.
#[must_use]
pub fn redact_spans(text: &str, spans: &[PiiSpan]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut last_end = 0usize;
    for span in spans {
        let (start, end) = widen_to_char_boundaries(text, span.start, span.end);
        if start > last_end {
            result.push_str(text.get(last_end..start).unwrap_or_default());
        }
        result.push('[');
        result.push_str("PII:");
        result.push_str(&span.label);
        result.push(']');
        last_end = last_end.max(end);
    }
    result.push_str(text.get(last_end..).unwrap_or_default());
    result
}

/// Clamp `start..end` to `text` and widen it outwards to char boundaries (start floored, end
/// ceiled), so a security filter redacts at least the range it was asked to and never panics.
///
/// Logs at `warn` when the range had to change.
pub(crate) fn widen_to_char_boundaries(text: &str, start: usize, end: usize) -> (usize, usize) {
    let widened_start = text.floor_char_boundary(start.min(text.len()));
    let widened_end = text
        .ceil_char_boundary(end.min(text.len()))
        .max(widened_start);
    if (widened_start, widened_end) != (start, end) {
        tracing::warn!(
            start,
            end,
            widened_start,
            widened_end,
            "redaction range was off a char boundary or out of range; widened"
        );
    }
    (widened_start, widened_end)
}

// ---------------------------------------------------------------------------
// PiiFilter
// ---------------------------------------------------------------------------

/// Stateless PII filter. Construct once from [`PiiFilterConfig`] and store on the agent.
///
/// When disabled, all methods are no-ops that return the input unchanged.
///
/// `Clone` is cheap: compiled `Regex` values are internally `Arc`-backed, so cloning only
/// bumps reference counts. This lets callers hand an independent handle to a sub-agent's
/// debug-dump sink without sharing mutable state (#6407).
#[derive(Clone)]
pub struct PiiFilter {
    enabled: bool,
    /// Built-in patterns selected by config flags.
    builtin: Vec<PiiPattern>,
    /// User-defined patterns from `custom_patterns`.
    custom: Vec<CustomPiiPatternCompiled>,
    /// Whether the capitalized-word-sequence name heuristic (#5530) is active.
    filter_names: bool,
}

impl PiiFilter {
    /// Construct a new filter from the given configuration.
    ///
    /// Custom pattern compilation errors are logged as warnings; invalid patterns are
    /// skipped so the filter continues with the remaining valid patterns.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_sanitizer::pii::PiiFilter;
    /// use zeph_config::PiiFilterConfig;
    ///
    /// let filter = PiiFilter::new(PiiFilterConfig { enabled: true, ..Default::default() });
    /// assert!(filter.is_enabled());
    /// ```
    #[must_use]
    pub fn new(config: PiiFilterConfig) -> Self {
        let mut builtin = Vec::new();
        if config.filter_email {
            builtin.push(PiiPattern {
                regex: EMAIL_RE.clone(),
                label: "email",
                scope: SearchScope::WholeText,
            });
        }
        if config.filter_phone {
            builtin.push(PiiPattern {
                regex: PHONE_RE.clone(),
                label: "phone",
                scope: SearchScope::OutsideUuids,
            });
        }
        if config.filter_ssn {
            builtin.push(PiiPattern {
                regex: SSN_RE.clone(),
                label: "ssn",
                scope: SearchScope::OutsideUuids,
            });
        }
        if config.filter_credit_card {
            builtin.push(PiiPattern {
                regex: CREDIT_CARD_RE.clone(),
                label: "credit_card",
                scope: SearchScope::OutsideUuids,
            });
        }

        let mut custom = Vec::new();
        for p in config.custom_patterns {
            match RegexBuilder::new(&p.pattern)
                .size_limit(1_000_000)
                .dfa_size_limit(1_000_000)
                .build()
            {
                Ok(regex) => custom.push(CustomPiiPatternCompiled {
                    regex,
                    replacement: p.replacement,
                }),
                Err(e) => {
                    tracing::warn!(name = %p.name, error = %e, "PII filter: skipping invalid custom pattern");
                }
            }
        }

        Self {
            enabled: config.enabled,
            builtin,
            custom,
            filter_names: config.filter_names,
        }
    }

    /// Returns `true` when no active detector (builtin, custom, or name heuristic) is
    /// configured — the shared early-return condition for `detect_spans`/`scrub`/`has_pii`.
    fn has_no_active_detectors(&self) -> bool {
        self.builtin.is_empty() && self.custom.is_empty() && !self.filter_names
    }

    /// Detect PII spans in `text` and return their byte offsets without replacing.
    ///
    /// Returns an empty `Vec` when the filter is disabled or no patterns are active.
    /// Offsets are byte offsets (same unit as `regex::Match::start()`/`end()`).
    #[must_use]
    pub fn detect_spans(&self, text: &str) -> Vec<PiiSpan> {
        if !self.enabled || self.has_no_active_detectors() {
            return vec![];
        }
        let mut spans = Vec::new();
        if self.filter_names {
            spans.extend(detect_name_spans(text));
        }
        for p in &self.builtin {
            spans.extend(p.find_spans(text));
        }
        for p in &self.custom {
            let label = p
                .replacement
                .trim_matches(|c| c == '[' || c == ']')
                .strip_prefix("PII:")
                .unwrap_or("pii")
                .to_owned();
            for m in p.regex.find_iter(text) {
                spans.push(PiiSpan {
                    label: label.clone(),
                    start: m.start(),
                    end: m.end(),
                });
            }
        }
        spans
    }

    /// Scrub PII from `text`.
    ///
    /// Returns `Cow::Borrowed` when no PII is found (zero-alloc fast path).
    /// Each match is replaced with a category label such as `[PII:email]`.
    ///
    /// The phone, SSN and credit card detectors ignore RFC 9562 UUIDs, whose all-digit groups
    /// would otherwise be redacted and leave identifiers unusable. Email, name and custom
    /// patterns search the whole text.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_sanitizer::pii::PiiFilter;
    /// use zeph_config::PiiFilterConfig;
    ///
    /// let filter = PiiFilter::new(PiiFilterConfig { enabled: true, ..Default::default() });
    /// let text = "ID: 89929753-1063-4147-8d73-c2744befb664 card 4111-1111-1111-1111";
    /// assert_eq!(
    ///     filter.scrub(text),
    ///     "ID: 89929753-1063-4147-8d73-c2744befb664 card [PII:credit_card]"
    /// );
    /// ```
    ///
    /// When the filter is disabled, always returns `Cow::Borrowed(text)`.
    #[must_use]
    pub fn scrub<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !self.enabled || self.has_no_active_detectors() {
            return Cow::Borrowed(text);
        }

        let mut result: Option<String> = None;

        if self.filter_names {
            let name_spans = detect_name_spans(text);
            if !name_spans.is_empty() {
                result = Some(redact_spans(text, &merge_spans(name_spans)));
            }
        }

        for p in &self.builtin {
            let current: &str = result.as_deref().unwrap_or(text);
            let spans = p.find_spans(current);
            if !spans.is_empty() {
                result = Some(redact_spans(current, &spans));
            }
        }

        for p in &self.custom {
            let current: &str = result.as_deref().unwrap_or(text);
            let replaced = p.regex.replace_all(current, p.replacement.as_str());
            if let Cow::Owned(s) = replaced {
                result = Some(s);
            }
        }

        match result {
            Some(s) => Cow::Owned(s),
            None => Cow::Borrowed(text),
        }
    }

    /// Check whether `text` contains any PII without performing replacement.
    ///
    /// Returns `false` when the filter is disabled.
    #[must_use]
    pub fn has_pii(&self, text: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.builtin.iter().any(|p| !p.find_spans(text).is_empty())
            || self.custom.iter().any(|p| p.regex.is_match(text))
            || (self.filter_names && !detect_name_spans(text).is_empty())
    }

    /// Returns `true` if the filter is enabled and has at least one active pattern.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled && !self.has_no_active_detectors()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn filter_all() -> PiiFilter {
        // filter_names defaults to false (opt-in, #5530 review S1) — explicitly enable it here
        // so "all" actually means all detector categories for the tests that use this helper.
        PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_names: true,
            ..PiiFilterConfig::default()
        })
    }

    fn filter_disabled() -> PiiFilter {
        // `enabled` now defaults to true (#6263) — construct an explicitly-disabled config to
        // exercise the no-op fast path, rather than relying on `PiiFilterConfig::default()`.
        PiiFilter::new(PiiFilterConfig {
            enabled: false,
            ..PiiFilterConfig::default()
        })
    }

    // --- disabled fast-path ---

    #[test]
    fn disabled_returns_borrowed() {
        let f = filter_disabled();
        let text = "email: user@example.com";
        let result = f.scrub(text);
        assert_matches!(result, Cow::Borrowed(_));
        assert_eq!(result, text);
    }

    #[test]
    fn disabled_has_pii_false() {
        let f = filter_disabled();
        assert!(!f.has_pii("user@example.com"));
    }

    // --- email ---

    #[test]
    fn scrubs_email() {
        let f = filter_all();
        let result = f.scrub("contact us at user@example.com please");
        assert_eq!(result, "contact us at [PII:email] please");
    }

    #[test]
    fn scrubs_tagged_email() {
        let f = filter_all();
        let result = f.scrub("user+tag@sub.domain.org is the address");
        assert_eq!(result, "[PII:email] is the address");
    }

    #[test]
    fn does_not_match_at_localhost() {
        let f = filter_all();
        let text = "user@localhost should not match";
        let result = f.scrub(text);
        assert_eq!(result, text, "user@localhost must not be matched");
    }

    #[test]
    fn does_not_match_versioned_domain() {
        let f = filter_all();
        // @v2.config — domain label 'v2' starts with a digit, not a letter.
        let text = "template@v2.config should not match";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "v2.config must not be detected as email domain"
        );
    }

    #[test]
    fn does_not_match_db_at_localhost() {
        let f = filter_all();
        let text = "connect to db@localhost:5432";
        let result = f.scrub(text);
        // @localhost has no dot in the domain part, so the pattern won't match
        assert!(
            !result.contains("[PII:email]"),
            "localhost must not be detected as email: {result}"
        );
    }

    #[test]
    fn does_not_match_short_local() {
        let f = filter_all();
        // single-char local part (a@b.co) — local part must be 2+ chars
        let text = "a@b.co";
        let result = f.scrub(text);
        assert_eq!(result, text, "single-char local part must not match");
    }

    // --- phone ---

    #[test]
    fn scrubs_us_phone() {
        let f = filter_all();
        let result = f.scrub("call 555-867-5309 for info");
        assert_eq!(result, "call [PII:phone] for info");
    }

    #[test]
    fn scrubs_us_phone_with_country_code() {
        let f = filter_all();
        let result = f.scrub("call +1-800-555-1234 now");
        // The regex uses \b which won't anchor before '+', so '+' is left behind.
        assert_eq!(result, "call +[PII:phone] now");
    }

    #[test]
    fn scrubs_phone_with_parens() {
        let f = filter_all();
        let result = f.scrub("call (555) 123-4567 now");
        // The regex uses \b which won't anchor before '(', so '(' is left behind —
        // same documented leak behavior as the leading '+' in scrubs_us_phone_with_country_code.
        assert_eq!(result, "call ([PII:phone] now");
    }

    #[test]
    fn scrubs_phone_with_dots() {
        let f = filter_all();
        let result = f.scrub("call 555.123.4567 now");
        assert_eq!(result, "call [PII:phone] now");
    }

    #[test]
    fn scrubs_phone_with_country_code_and_spaces() {
        let f = filter_all();
        let result = f.scrub("call +1 555 123 4567 now");
        assert_eq!(result, "call +[PII:phone] now");
    }

    // --- phone false positive: bare digit runs (#5702) ---

    #[test]
    fn does_not_scrub_bare_epoch_timestamp_as_phone() {
        let f = filter_all();
        // Unix epoch seconds — a bare 10-digit run with no delimiters must not be
        // misclassified as a phone number (#5702 root cause).
        let text = "timestamp 1783259155.445901000 recorded";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "bare undelimited 10-digit run must not be detected as phone: {result}"
        );
    }

    #[test]
    fn does_not_scrub_bare_digit_run_without_country_code_as_phone() {
        let f = filter_all();
        let text = "pid 5551234567 exited";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "bare undelimited digit run must not be detected as phone: {result}"
        );
    }

    // --- SSN ---

    #[test]
    fn scrubs_ssn() {
        let f = filter_all();
        let result = f.scrub("SSN: 123-45-6789 on file");
        assert_eq!(result, "SSN: [PII:ssn] on file");
    }

    // --- credit card ---

    #[test]
    fn scrubs_credit_card() {
        let f = filter_all();
        let result = f.scrub("card: 4111 1111 1111 1111 expired");
        assert_eq!(result, "card: [PII:credit_card] expired");
    }

    #[test]
    fn scrubs_credit_card_dashes() {
        let f = filter_all();
        let result = f.scrub("card 4111-1111-1111-1111");
        assert_eq!(result, "card [PII:credit_card]");
    }

    // --- no PII ---

    #[test]
    fn no_pii_returns_borrowed() {
        let f = filter_all();
        let text = "no sensitive data here";
        let result = f.scrub(text);
        assert_matches!(result, Cow::Borrowed(_));
    }

    // --- has_pii ---

    #[test]
    fn has_pii_detects_email() {
        let f = filter_all();
        assert!(f.has_pii("reach user@example.com"));
        assert!(!f.has_pii("no pii here"));
    }

    // --- custom patterns ---

    #[test]
    fn custom_pattern_scrubs() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![CustomPiiPattern {
                name: "employee_id".to_owned(),
                pattern: r"EMP-\d{6}".to_owned(),
                replacement: "[PII:employee_id]".to_owned(),
            }],
        });
        let result = f.scrub("ID: EMP-123456 assigned");
        assert_eq!(result, "ID: [PII:employee_id] assigned");
    }

    #[test]
    fn invalid_custom_pattern_skipped() {
        // Should not panic — invalid regex is logged and skipped.
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            custom_patterns: vec![CustomPiiPattern {
                name: "bad".to_owned(),
                pattern: r"[invalid(".to_owned(),
                replacement: "[PII:bad]".to_owned(),
            }],
            ..PiiFilterConfig::default()
        });
        // Filter still works with built-in patterns
        let result = f.scrub("user@example.com");
        assert_eq!(result, "[PII:email]");
    }

    // --- empty input ---

    #[test]
    fn empty_input_returns_borrowed() {
        let f = filter_all();
        let result = f.scrub("");
        assert_matches!(result, Cow::Borrowed(_));
        assert_eq!(result, "");
    }

    // --- multiple PII types in one string ---

    #[test]
    fn scrubs_multiple_pii_types() {
        let f = filter_all();
        let input = "Email: user@example.com, SSN: 123-45-6789";
        let result = f.scrub(input);
        assert!(
            result.contains("[PII:email]"),
            "email must be scrubbed: {result}"
        );
        assert!(
            result.contains("[PII:ssn]"),
            "SSN must be scrubbed: {result}"
        );
        assert!(
            !result.contains("user@example.com"),
            "raw email must not remain"
        );
        assert!(!result.contains("123-45-6789"), "raw SSN must not remain");
    }

    // --- unicode text without PII ---

    #[test]
    fn unicode_no_pii_returns_borrowed() {
        let f = filter_all();
        let text = "Привет мир, no PII here — €100";
        let result = f.scrub(text);
        assert_matches!(
            result,
            Cow::Borrowed(_),
            "unicode text without PII must be Borrowed"
        );
    }

    // --- is_enabled ---

    #[test]
    fn is_enabled_true_when_enabled_with_patterns() {
        let f = filter_all();
        assert!(f.is_enabled());
    }

    #[test]
    fn is_enabled_false_when_disabled() {
        let f = filter_disabled();
        assert!(!f.is_enabled());
    }

    #[test]
    fn is_enabled_false_when_all_builtin_off_and_no_custom() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![],
        });
        assert!(!f.is_enabled());
    }

    // --- selective category disable ---

    #[test]
    fn selective_email_only() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: true,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![],
        });
        let result = f.scrub("user@example.com and 555-867-5309");
        assert!(result.contains("[PII:email]"), "email scrubbed");
        assert!(
            result.contains("555-867-5309"),
            "phone must NOT be scrubbed when disabled"
        );
    }

    // --- has_pii with custom pattern ---

    #[test]
    fn has_pii_detects_custom_pattern() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![CustomPiiPattern {
                name: "token".to_owned(),
                pattern: r"TOKEN-\d+".to_owned(),
                replacement: "[PII:token]".to_owned(),
            }],
        });
        assert!(f.has_pii("auth TOKEN-42 used"));
        assert!(!f.has_pii("no token here"));
    }

    // --- credit card bare (no separators) ---

    #[test]
    fn scrubs_credit_card_bare() {
        let f = filter_all();
        let result = f.scrub("card 4111111111111111 end");
        assert!(
            result.contains("[PII:credit_card]"),
            "bare 16-digit CC must be scrubbed: {result}"
        );
    }

    // --- UUID exemption (#7462) ---

    const DIGIT_HEAVY_UUID: &str = "89929753-1063-4147-8d73-c2744befb664";
    const DIGIT_TAIL_UUID: &str = "c2744bef-aaaa-4bbb-8ccc-123456789012";

    #[test]
    fn uuid_with_digit_groups_is_not_redacted() {
        let f = filter_all();
        for uuid in [
            DIGIT_HEAVY_UUID,
            DIGIT_TAIL_UUID,
            "12345678-1234-4123-8123-123456789012",
        ] {
            for text in [
                format!("ID: {uuid} saved"),
                uuid.to_owned(),
                format!("overflow_{uuid}.txt"),
            ] {
                assert_matches!(f.scrub(&text), Cow::Borrowed(_), "{text}");
                assert_eq!(f.detect_spans(&text), vec![], "{text}");
                assert!(!f.has_pii(&text), "{text}");
            }
        }
    }

    #[test]
    fn pii_next_to_uuid_is_still_redacted() {
        let f = filter_all();
        let secrets = [
            ("4111-1111-1111-1111", "credit_card"),
            ("4111 1111 1111 1111", "credit_card"),
            ("4111111111111111", "credit_card"),
            ("555-867-5309", "phone"),
            ("123-45-6789", "ssn"),
        ];
        for uuid in [DIGIT_HEAVY_UUID, DIGIT_TAIL_UUID] {
            for (secret, label) in secrets {
                for separator in [" ", "-", ", ", ":", "\n"] {
                    let marker = format!("[PII:{label}]");
                    for (text, expected) in [
                        (
                            format!("{uuid}{separator}{secret}"),
                            format!("{uuid}{separator}{marker}"),
                        ),
                        (
                            format!("{secret}{separator}{uuid}"),
                            format!("{marker}{separator}{uuid}"),
                        ),
                    ] {
                        assert_eq!(f.scrub(&text), expected, "{text}");
                        let spans = merge_spans(f.detect_spans(&text));
                        assert_eq!(redact_spans(&text, &spans), expected, "{text}");
                        assert!(f.has_pii(&text), "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn uuid_look_alikes_get_no_exemption() {
        let f = filter_all();
        for text in [
            // version and variant digits are not those of RFC 9562
            "41111111-1111-1111-1111-111111111111",
            // glued to further alphanumerics
            "a12345678-1234-4123-8123-123456789012",
            "12345678-1234-4123-8123-123456789012a",
        ] {
            assert!(f.has_pii(text), "{text}");
            assert!(f.scrub(text).contains("[PII:credit_card]"), "{text}");
        }
    }

    #[test]
    fn custom_pattern_still_matches_inside_uuid() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            custom_patterns: vec![CustomPiiPattern {
                name: "tenant".to_owned(),
                pattern: "c2744befb664".to_owned(),
                replacement: "[PII:tenant]".to_owned(),
            }],
            ..PiiFilterConfig::default()
        });
        assert_eq!(
            f.scrub(DIGIT_HEAVY_UUID),
            "89929753-1063-4147-8d73-[PII:tenant]"
        );
    }

    // --- detect_spans ---

    #[test]
    fn detect_spans_returns_byte_offsets() {
        let f = filter_all();
        let text = "email: user@example.com here";
        let spans = f.detect_spans(text);
        assert!(!spans.is_empty(), "must detect email span");
        let email_span = spans.iter().find(|s| s.label == "email").unwrap();
        assert_eq!(&text[email_span.start..email_span.end], "user@example.com");
    }

    #[test]
    fn detect_spans_disabled_returns_empty() {
        let f = filter_disabled();
        assert_eq!(f.detect_spans("user@example.com").len(), 0);
    }

    // --- build_char_to_byte_map ---

    #[test]
    fn char_to_byte_ascii_identity() {
        let text = "hello";
        let map = build_char_to_byte_map(text);
        assert_eq!(map, vec![0, 1, 2, 3, 4, 5]); // 5 chars + sentinel
    }

    #[test]
    fn char_to_byte_unicode_multibyte() {
        // "é" = U+00E9 = 2 bytes in UTF-8
        let text = "aéb";
        let map = build_char_to_byte_map(text);
        // a=byte 0, é=byte 1 (2-byte char), b=byte 3, sentinel=byte 4
        assert_eq!(map[0], 0); // 'a'
        assert_eq!(map[1], 1); // 'é'
        assert_eq!(map[2], 3); // 'b'
        assert_eq!(map[3], 4); // sentinel = text.len()
    }

    #[test]
    fn char_to_byte_end_sentinel_equals_len() {
        let text = "hello мир";
        let map = build_char_to_byte_map(text);
        assert_eq!(*map.last().unwrap(), text.len());
    }

    // --- merge_spans ---

    #[test]
    fn merge_non_overlapping() {
        let spans = vec![
            PiiSpan {
                label: "a".into(),
                start: 0,
                end: 3,
            },
            PiiSpan {
                label: "b".into(),
                start: 5,
                end: 9,
            },
        ];
        let result = merge_spans(spans);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].start, 0);
        assert_eq!(result[1].start, 5);
    }

    #[test]
    fn merge_overlapping() {
        let spans = vec![
            PiiSpan {
                label: "a".into(),
                start: 0,
                end: 5,
            },
            PiiSpan {
                label: "b".into(),
                start: 3,
                end: 8,
            },
        ];
        let result = merge_spans(spans);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start, 0);
        assert_eq!(result[0].end, 8);
        assert_eq!(result[0].label, "a"); // first label wins
    }

    #[test]
    fn merge_adjacent_do_not_merge() {
        // Adjacent spans (end == start of next) are NOT merged — only proper overlaps merge.
        // M1: use `start < last.end` not `<=`, so touching spans stay separate.
        let spans = vec![
            PiiSpan {
                label: "a".into(),
                start: 0,
                end: 5,
            },
            PiiSpan {
                label: "b".into(),
                start: 5,
                end: 9,
            },
        ];
        let result = merge_spans(spans);
        assert_eq!(result.len(), 2, "adjacent spans must NOT merge");
    }

    #[test]
    fn merge_contained() {
        // Inner span fully inside outer: outer wins.
        let spans = vec![
            PiiSpan {
                label: "outer".into(),
                start: 0,
                end: 10,
            },
            PiiSpan {
                label: "inner".into(),
                start: 2,
                end: 6,
            },
        ];
        let result = merge_spans(spans);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start, 0);
        assert_eq!(result[0].end, 10);
    }

    #[test]
    fn merge_empty_returns_empty() {
        assert_eq!(merge_spans(vec![]).len(), 0);
    }

    // --- redact_spans ---

    #[test]
    fn redact_single_span() {
        let text = "call 555-867-5309 please";
        let spans = vec![PiiSpan {
            label: "phone".into(),
            start: 5,
            end: 17,
        }];
        let result = redact_spans(text, &spans);
        assert_eq!(result, "call [PII:phone] please");
    }

    #[test]
    fn redact_multiple_spans() {
        let text = "john@example.com and 555-000-0000";
        let spans = vec![
            PiiSpan {
                label: "email".into(),
                start: 0,
                end: 16,
            },
            PiiSpan {
                label: "phone".into(),
                start: 21,
                end: 33,
            },
        ];
        let result = redact_spans(text, &spans);
        assert_eq!(result, "[PII:email] and [PII:phone]");
    }

    #[test]
    fn redact_widens_span_off_a_char_boundary_instead_of_leaking() {
        // 'é' spans bytes 1..3: start 2 widens to 1, so the whole 'él' is redacted.
        let text = "héllo world";
        let spans = vec![
            PiiSpan {
                label: "x".into(),
                start: 2,
                end: 4,
            },
            PiiSpan {
                label: "w".into(),
                start: 7,
                end: 12,
            },
        ];
        let result = redact_spans(text, &spans);
        assert_eq!(result, "h[PII:x]lo [PII:w]");
    }

    #[test]
    fn redact_clamps_out_of_range_span_end() {
        let spans = vec![PiiSpan {
            label: "x".into(),
            start: 3,
            end: 999,
        }];
        assert_eq!(redact_spans("abcdef", &spans), "abc[PII:x]");
    }

    #[test]
    fn redact_empty_spans_returns_input() {
        let text = "no pii here";
        let result = redact_spans(text, &[]);
        assert_eq!(result, text);
    }

    #[test]
    fn redact_preserves_surrounding_text() {
        let text = "prefix SECRET suffix";
        let spans = vec![PiiSpan {
            label: "tok".into(),
            start: 7,
            end: 13,
        }];
        let result = redact_spans(text, &spans);
        assert_eq!(result, "prefix [PII:tok] suffix");
    }

    // --- SSN false positive: dates should not match ---

    #[test]
    fn does_not_scrub_date_as_ssn() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_ssn: true,
            filter_email: false,
            filter_phone: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![],
        });
        // A date like 12-01-2024 has the form DDD-DD-DDDD but \b\d{3}-\d{2}-\d{4}\b
        // matches exactly 3-2-4 digits. "12-01-2024" is 2-2-4, so it must NOT match.
        let text = "date 12-01-2024 passed";
        let result = f.scrub(text);
        assert_eq!(result, text, "date DD-MM-YYYY must not be detected as SSN");
    }

    // --- name heuristic (#5530): compensating control for weak NER free-text name recall ---

    #[test]
    fn scrubs_name_not_at_sentence_start() {
        // Regression test for #5530: the NER model alone yields no confident span for
        // "John Smith" here (see `real_model_free_text_names_yield_no_confident_span` in ner.rs).
        // This heuristic is a separate, additive layer that does not depend on any NER backend.
        let f = filter_all();
        let text = "Contact John Smith at john@example.com for details.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "name must be scrubbed: {result}"
        );
        assert!(
            !result.contains("John Smith"),
            "raw name must not remain: {result}"
        );
        assert!(
            result.contains("[PII:email]"),
            "email must also be scrubbed: {result}"
        );
    }

    #[test]
    fn detect_name_spans_standalone_without_other_detectors() {
        // Exercises the heuristic directly, with every other detector (including any NER
        // backend, which PiiFilter never depends on) disabled — proves it works standalone.
        // "Reach"/"out"/"to" break the run before "John" (lowercase words in between), so the
        // detected span is exactly "John Smith", not the whole sentence-initial phrase.
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: true,
            custom_patterns: vec![],
        });
        let text = "Reach out to John Smith at john@example.com for details.";
        let spans = f.detect_spans(text);
        let name_span = spans
            .iter()
            .find(|s| s.label == "name")
            .expect("name span must be detected");
        assert_eq!(&text[name_span.start..name_span.end], "John Smith");
    }

    #[test]
    fn scrubs_sentence_initial_full_name() {
        // Regression test for #5530 review S2: an earlier revision unconditionally dropped the
        // leading token of any sentence-initial run, which silently left a name entirely
        // unredacted when the name itself opened the sentence — one of the most common name
        // mention shapes in chat/tool output. "John" is not stoplisted, so it must stay in the
        // run and the full name must be redacted.
        let f = filter_all();
        let text = "John Smith is the CEO.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "sentence-initial full name must be scrubbed: {result}"
        );
        assert!(!result.contains("John Smith"), "raw name must not remain");
        assert!(
            !result.contains("John "),
            "first name fragment must not remain"
        );
    }

    #[test]
    fn scrubs_apostrophe_surname_without_leaking_fragment() {
        // Regression test for #5530 review S3: the old regex ended a token at an internal
        // apostrophe when the next character was uppercase (`O'` then a separate `Brien` token
        // with no space between them), so the run broke and "Brien" leaked in the clear right
        // next to the redaction marker. The whole surname must now stay inside one token.
        let f = filter_all();
        let text = "Please contact Mary O'Brien now.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "apostrophe surname must be scrubbed: {result}"
        );
        assert!(!result.contains("O'Brien"), "raw name must not remain");
        assert!(
            !result.contains("Brien"),
            "surname fragment must not leak: {result}"
        );
    }

    #[test]
    fn scrubs_hyphenated_surname_without_leaking_fragment() {
        // Regression test for #5530 review S3, hyphen variant: the old regex broke the run at
        // the hyphen ("Smith-" then a separate "Jones" token), leaking "Jones".
        let f = filter_all();
        let text = "Loop in John Smith-Jones on this thread.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "hyphenated surname must be scrubbed: {result}"
        );
        assert!(!result.contains("Smith-Jones"), "raw name must not remain");
        assert!(
            !result.contains("Jones"),
            "surname fragment must not leak: {result}"
        );
    }

    #[test]
    fn scrubs_compound_apostrophe_hyphen_surname_without_leaking_fragment() {
        // Regression test for #5530 review S3 (round 2): the apostrophe-initial branch of
        // CAPITALIZED_WORD_RE lacked the compound-continuation group that the plain branch had,
        // so a surname that is both apostrophe-prefixed and hyphenated ("O'Brien-Doyle") matched
        // only as far as "O'Brien", leaking "-Doyle" unredacted right next to the marker.
        let f = filter_all();
        let text = "Mary O'Brien-Doyle is the CEO.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "compound apostrophe/hyphen surname must be scrubbed: {result}"
        );
        assert!(
            !result.contains("O'Brien-Doyle"),
            "raw name must not remain"
        );
        assert!(
            !result.contains("Brien"),
            "surname fragment must not leak: {result}"
        );
        assert!(
            !result.contains("Doyle"),
            "surname fragment must not leak: {result}"
        );
        assert!(
            !result.contains("-Doyle"),
            "surname fragment must not leak: {result}"
        );
    }

    #[test]
    fn filter_names_defaults_to_false() {
        // #5530 review S1: the heuristic also flags common two-word technical/product terms
        // (e.g. "Docker Compose", "Pull Request") as candidate names, so it must be opt-in
        // rather than default-on for every existing `pii_filter.enabled = true` deployment.
        assert!(!PiiFilterConfig::default().filter_names);
    }

    #[test]
    fn flags_two_consecutive_capitalized_words_mid_sentence() {
        let f = filter_all();
        let text = "Please loop in Sarah Connor on this thread.";
        let result = f.scrub(text);
        assert!(
            result.contains("[PII:name]"),
            "mid-sentence name run must be scrubbed: {result}"
        );
        assert!(!result.contains("Sarah Connor"));
    }

    #[test]
    fn does_not_flag_sentence_initial_capitalization() {
        let f = filter_all();
        let text = "The quick brown fox jumps.";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "ordinary sentence-initial capitalization must not be flagged"
        );
    }

    #[test]
    fn does_not_flag_single_capitalized_word() {
        let f = filter_all();
        let text = "We use Docker for deployment.";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "a lone capitalized word must not trigger the heuristic"
        );
    }

    #[test]
    fn does_not_flag_all_caps_acronym_run() {
        let f = filter_all();
        let text = "Send the request via HTTP API now.";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "ALL-CAPS acronyms must not be flagged as names"
        );
    }

    #[test]
    fn does_not_flag_stoplisted_calendar_words() {
        let f = filter_all();
        let text = "Please review this on Monday in January.";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "stoplisted capitalized words must not be flagged"
        );
    }

    #[test]
    fn name_heuristic_disabled_by_config() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: false,
            custom_patterns: vec![],
        });
        let text = "Please loop in Sarah Connor on this thread.";
        let result = f.scrub(text);
        assert_eq!(
            result, text,
            "filter_names = false must leave names untouched"
        );
    }

    #[test]
    fn is_enabled_true_when_only_names_active() {
        let f = PiiFilter::new(PiiFilterConfig {
            enabled: true,
            filter_email: false,
            filter_phone: false,
            filter_ssn: false,
            filter_credit_card: false,
            filter_names: true,
            custom_patterns: vec![],
        });
        assert!(f.is_enabled());
    }
}
