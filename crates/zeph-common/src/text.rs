// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! String utility functions for Unicode-safe text manipulation.

/// A truncation limit counted in UTF-8 bytes.
///
/// A separate type from [`CharLimit`], so that one cannot be passed where the other is meant.
///
/// ```compile_fail,E0308
/// use zeph_common::text::{CharLimit, truncate_to_bytes};
///
/// truncate_to_bytes("hello", CharLimit::new(3));
/// ```
///
/// # Examples
///
/// ```
/// use zeph_common::text::{ByteLimit, truncate_to_bytes};
///
/// assert_eq!(truncate_to_bytes("h\u{e9}llo", ByteLimit::new(3)), "h\u{e9}");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteLimit(usize);

impl ByteLimit {
    /// Creates a limit of `bytes` bytes; zero is allowed.
    #[must_use]
    pub const fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    /// Returns the limit in bytes, for length checks and size arithmetic.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }
}

/// A truncation limit counted in Unicode scalar values.
///
/// A separate type from [`ByteLimit`], so that one cannot be passed where the other is meant.
///
/// ```compile_fail,E0308
/// use zeph_common::text::{ByteLimit, truncate_to_chars};
///
/// truncate_to_chars("hello", ByteLimit::new(3));
/// ```
///
/// # Examples
///
/// ```
/// use zeph_common::text::{CharLimit, truncate_to_chars};
///
/// assert_eq!(truncate_to_chars("hello", CharLimit::new(2)), "he\u{2026}");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharLimit(usize);

impl CharLimit {
    /// Creates a limit of `chars` characters; zero is allowed.
    #[must_use]
    pub const fn new(chars: usize) -> Self {
        Self(chars)
    }

    /// Returns the limit in characters, for length checks and size arithmetic.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }
}

/// Format a token count as a short human-readable string.
///
/// - `>= 1_000_000` → `"{:.1}M"`
/// - `>= 1_000`     → `"{:.1}k"`
/// - otherwise      → decimal digits
///
/// # Examples
///
/// ```
/// use zeph_common::text::format_tokens;
///
/// assert_eq!(format_tokens(0), "0");
/// assert_eq!(format_tokens(999), "999");
/// assert_eq!(format_tokens(1_500), "1.5k");
/// assert_eq!(format_tokens(2_000_000), "2.0M");
/// ```
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "format_tokens uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
)]
pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Truncate `s` to at most `limit` bytes, preserving UTF-8 char boundaries.
///
/// The owned form of [`truncate_to_bytes_ref`].
///
/// # Examples
///
/// ```
/// use zeph_common::text::{ByteLimit, truncate_to_bytes};
///
/// assert_eq!(truncate_to_bytes("hello", ByteLimit::new(10)), "hello");
/// ```
#[must_use]
pub fn truncate_to_bytes(s: &str, limit: ByteLimit) -> String {
    truncate_to_bytes_ref(s, limit).to_owned()
}

/// Borrow the longest prefix of `s` that fits within `limit` bytes.
///
/// The prefix ends on a UTF-8 char boundary.
///
/// # Examples
///
/// ```
/// use zeph_common::text::{ByteLimit, truncate_to_bytes_ref};
///
/// assert_eq!(truncate_to_bytes_ref("h\u{e9}llo", ByteLimit::new(2)), "h");
/// ```
#[must_use]
#[expect(
    clippy::string_slice,
    reason = "index derived from a boundary API on the same string"
)]
pub fn truncate_to_bytes_ref(s: &str, limit: ByteLimit) -> &str {
    if s.len() <= limit.0 {
        return s;
    }
    &s[..s.floor_char_boundary(limit.0)]
}

/// Rough token count estimate: 1 token ≈ 4 Unicode scalar values.
///
/// Uses `chars().count()` rather than byte length to avoid overestimating for
/// non-ASCII content. This is the canonical fallback used when a BPE tokenizer
/// is unavailable or the input exceeds the tokenizer's size limit.
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count() / 4
}

/// Borrow a prefix of `s` that is at most `limit` Unicode scalar values long.
///
/// Returns a subslice of `s`. No ellipsis is appended.
///
/// # Examples
///
/// ```
/// use zeph_common::text::{CharLimit, truncate_chars};
///
/// assert_eq!(truncate_chars("h\u{e9}llo", CharLimit::new(2)), "h\u{e9}");
/// ```
#[must_use]
#[expect(
    clippy::string_slice,
    reason = "index derived from a boundary API on the same string"
)]
pub fn truncate_chars(s: &str, limit: CharLimit) -> &str {
    if limit.0 == 0 {
        return "";
    }
    match s.char_indices().nth(limit.0) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Truncate a string to at most `limit` Unicode scalar values.
///
/// If the string is longer than `limit` chars, the first `limit` chars are
/// kept and the Unicode ellipsis character `…` (U+2026) is appended. If `limit`
/// is zero, returns an empty string.
#[must_use]
pub fn truncate_to_chars(s: &str, limit: CharLimit) -> String {
    let max_chars = limit.0;
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{truncated}\u{2026}")
    }
}

/// Insert or overwrite fields in a `SKILL.md` frontmatter block.
///
/// `fields` is an ordered list of `(key, value)` pairs. For each key, any existing
/// line `key: ...` in the frontmatter is removed, then all fields are inserted (in
/// the given order) immediately after the `name:` line — or at the end of the
/// frontmatter block if `name:` is absent. Returns `skill_md` unchanged if it does
/// not start with `---` or has no closing `---` delimiter.
///
/// Callers must pass distinct keys — duplicate keys in `fields` are not
/// deduplicated and produce duplicate `key: value` lines in the output.
///
/// # Examples
///
/// ```
/// use zeph_common::text::patch_frontmatter_fields;
///
/// let md = "---\nname: foo\ndescription: Foo.\n---\n\n# Body\n";
/// let patched = patch_frontmatter_fields(md, &[("source", "generator"), ("parent_skill", "bar")]);
/// assert_eq!(
///     patched,
///     "---\nname: foo\nsource: generator\nparent_skill: bar\ndescription: Foo.\n---\n\n# Body\n"
/// );
/// ```
#[must_use]
pub fn patch_frontmatter_fields(skill_md: &str, fields: &[(&str, &str)]) -> String {
    let Some(after_open) = skill_md.strip_prefix("---") else {
        return skill_md.to_string();
    };
    let Some((yaml, rest)) = after_open
        .find("---")
        .and_then(|close_pos| after_open.split_at_checked(close_pos))
    else {
        return skill_md.to_string();
    };

    let mut lines: Vec<String> = yaml
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !fields
                .iter()
                .any(|(key, _)| t.starts_with(&format!("{key}:")))
        })
        .map(str::to_string)
        .collect();

    let insert_after = lines
        .iter()
        .position(|l| l.trim_start().starts_with("name:"))
        .map_or(lines.len(), |p| p + 1);

    for (i, (key, value)) in fields.iter().enumerate() {
        lines.insert(insert_after + i, format!("{key}: {value}"));
    }

    format!(
        "---{}\n---{}",
        lines.join("\n"),
        rest.trim_start_matches("---")
    )
}

/// Escape XML special characters in a string.
///
/// Replaces `&`, `<`, `>`, `"`, and `'` with their XML entity equivalents.
/// Use this when embedding arbitrary text into XML attributes or text nodes to
/// prevent tag injection.
///
/// # Examples
///
/// ```
/// use zeph_common::text::xml_escape;
///
/// assert_eq!(xml_escape("a < b && b > c"), "a &lt; b &amp;&amp; b &gt; c");
/// assert_eq!(xml_escape(r#"say "hi""#), "say &quot;hi&quot;");
/// assert_eq!(xml_escape("it's"), "it&#39;s");
/// ```
#[must_use]
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // truncate_to_bytes tests
    #[test]
    fn bytes_short_unchanged() {
        assert_eq!(truncate_to_bytes("hello", ByteLimit::new(10)), "hello");
    }

    #[test]
    fn bytes_exact_unchanged() {
        assert_eq!(truncate_to_bytes("hello", ByteLimit::new(5)), "hello");
    }

    #[test]
    fn bytes_truncates_at_boundary() {
        let s = "hello world";
        assert_eq!(truncate_to_bytes(s, ByteLimit::new(5)), "hello");
    }

    #[test]
    fn bytes_unicode_boundary() {
        // "é" is 2 bytes in UTF-8
        let s = "héllo";
        assert_eq!(truncate_to_bytes(s, ByteLimit::new(3)), "hé");
    }

    #[test]
    fn bytes_zero_returns_empty() {
        assert_eq!(truncate_to_bytes("hello", ByteLimit::new(0)), "");
    }

    // truncate_to_bytes_ref tests
    #[test]
    fn bytes_ref_short_unchanged() {
        assert_eq!(truncate_to_bytes_ref("hello", ByteLimit::new(10)), "hello");
    }

    #[test]
    fn bytes_ref_truncates_at_boundary() {
        assert_eq!(
            truncate_to_bytes_ref("hello world", ByteLimit::new(5)),
            "hello"
        );
    }

    #[test]
    fn bytes_ref_unicode_boundary() {
        let s = "héllo";
        assert_eq!(truncate_to_bytes_ref(s, ByteLimit::new(2)), "h");
    }

    // truncate_chars tests
    #[test]
    fn chars_short_unchanged() {
        assert_eq!(truncate_chars("hello", CharLimit::new(10)), "hello");
    }

    #[test]
    fn chars_exact_unchanged() {
        assert_eq!(truncate_chars("hello", CharLimit::new(5)), "hello");
    }

    #[test]
    fn chars_truncates_by_char() {
        assert_eq!(truncate_chars("hello world", CharLimit::new(5)), "hello");
    }

    #[test]
    fn chars_zero_returns_empty() {
        assert_eq!(truncate_chars("hello", CharLimit::new(0)), "");
    }

    #[test]
    fn chars_unicode_by_char() {
        let s = "😀😁😂😃😄extra";
        assert_eq!(truncate_chars(s, CharLimit::new(5)), "😀😁😂😃😄");
    }

    // truncate_to_chars tests
    #[test]
    fn to_chars_short_unchanged() {
        assert_eq!(truncate_to_chars("hello", CharLimit::new(10)), "hello");
    }

    #[test]
    fn to_chars_exact_unchanged() {
        assert_eq!(truncate_to_chars("hello", CharLimit::new(5)), "hello");
    }

    #[test]
    fn to_chars_appends_ellipsis() {
        assert_eq!(
            truncate_to_chars("hello world", CharLimit::new(5)),
            "hello\u{2026}"
        );
    }

    #[test]
    fn to_chars_zero_returns_empty() {
        assert_eq!(truncate_to_chars("hello", CharLimit::new(0)), "");
    }

    #[test]
    fn to_chars_unicode() {
        let s = "😀😁😂😃😄extra";
        assert_eq!(
            truncate_to_chars(s, CharLimit::new(5)),
            "😀😁😂😃😄\u{2026}"
        );
    }

    // patch_frontmatter_fields tests
    #[test]
    fn frontmatter_inserts_after_name() {
        let md = "---\nname: foo\ndescription: Foo.\n---\n\n# Body\n";
        let patched = patch_frontmatter_fields(md, &[("source", "generator")]);
        assert!(
            patched.contains("name: foo\nsource: generator\n"),
            "patched: {patched}"
        );
    }

    #[test]
    fn frontmatter_replaces_existing_values() {
        let md = "---\nname: foo\nsource: old\nparent_skill: old-parent\ndescription: Foo.\n---\n\n# Body\n";
        let patched =
            patch_frontmatter_fields(md, &[("source", "new"), ("parent_skill", "new-parent")]);
        assert_eq!(patched.matches("source:").count(), 1);
        assert!(patched.contains("source: new"));
        assert!(patched.contains("parent_skill: new-parent"));
        assert!(!patched.contains("old-parent"));
    }

    #[test]
    fn frontmatter_no_delimiters_unchanged() {
        let md = "# No frontmatter\n\nbody";
        assert_eq!(patch_frontmatter_fields(md, &[("source", "x")]), md);
    }

    #[test]
    fn frontmatter_no_name_line_appends_at_end() {
        let md = "---\ndescription: Foo.\n---\n\n# Body\n";
        let patched = patch_frontmatter_fields(md, &[("source", "generator")]);
        assert!(
            patched.contains("description: Foo.\nsource: generator\n---"),
            "patched: {patched}"
        );
    }

    #[test]
    fn frontmatter_missing_closing_delimiter_unchanged() {
        let md = "---\nname: foo\ndescription: Foo.\n\nbody without closing delimiter";
        assert_eq!(patch_frontmatter_fields(md, &[("source", "x")]), md);
    }

    #[test]
    fn frontmatter_closing_delimiter_preceded_by_newline() {
        // Regression test for #5725: the closing `---` must not be glued to the
        // last frontmatter line.
        let md = "---\nname: foo\ndescription: Foo.\n---\n\n# Body\n";
        let patched =
            patch_frontmatter_fields(md, &[("source", "generator"), ("parent_skill", "bar")]);
        assert!(
            patched.contains("Foo.\n---"),
            "closing delimiter not preceded by newline: {patched}"
        );
        assert!(!patched.contains("Foo.---"), "patched: {patched}");
    }
}
