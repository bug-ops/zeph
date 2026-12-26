// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7184 and #7185: a secret split across lines is fully redacted for
//! every redaction shape, regardless of how many unanchored token-like lines precede it, and
//! context-anchored shapes (Bearer header, marker-anchored AWS secret) are glued.

#![expect(clippy::expect_used, reason = "fixture failures fail the test")]

use zeph_common::secret_redact::sanitize_upstream_text;

/// One realistic secret shape: text before the secret, the two halves around the line break,
/// text after, and the secret body whose 6-character windows must not survive.
struct Sample {
    shape: &'static str,
    before: &'static str,
    head: &'static str,
    tail: &'static str,
    after: &'static str,
    body: &'static str,
}

const SAMPLES: &[Sample] = &[
    Sample {
        shape: "sk-prefix",
        before: "key ",
        head: "sk-proj-AbCdEfGhIjKl",
        tail: "MnOpQrStUvWxYz0123456789",
        after: " end",
        body: "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
    },
    Sample {
        shape: "ghp-prefix",
        before: "token ",
        head: "ghp_0123456789abcdefghij",
        tail: "klmnopqrstuvwxyzABCDEFGHIJKLMNOP",
        after: " end",
        body: "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOP",
    },
    Sample {
        shape: "github-fine-grained-pat",
        before: "pat ",
        head: "github_pat_11ABCDEFG0aBcDeFgHiJkL_mNoPqRsTuVwXyZ0123",
        tail: "456789aBcDeFgHiJkLmNoPqRsTuVwXyZ01234567",
        after: " end",
        body: "mNoPqRsTuVwXyZ0123456789aBcDeFgHiJkLmNoPqRsTuVwXyZ01234567",
    },
    Sample {
        shape: "github-app-token",
        before: "app ",
        head: "ghs_aB3dE6gH9jK2mN5pQ8sT",
        tail: "1vW4yZ7aB0cD3eF6gH9iJ2kL5mN8",
        after: " end",
        body: "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7aB0cD3eF6gH9iJ2kL5mN8",
    },
    Sample {
        shape: "telegram-bot-token-in-url",
        before: "GET https://api.telegram.org/",
        head: "bot123456789:AAEhBP0av28KJ",
        tail: "GwtnjnABCDEFGHIJKLMNOPqrstuvwxyz01",
        after: "/getMe failed",
        body: "EhBP0av28KJGwtnjnABCDEFGHIJKLMNOPqrstuvwxyz01",
    },
    Sample {
        shape: "aws-sts-access-key-id",
        before: "id ",
        head: "ASIAIOSFOD",
        tail: "NN7EXAMPLE",
        after: " end",
        body: "IOSFODNN7EXAMPLE",
    },
    Sample {
        shape: "bearer-header",
        before: "",
        head: "Authorization: Bearer abcdefghijklmnop",
        tail: "qrstuvwxyz0123456789",
        after: "",
        body: "abcdefghijklmnopqrstuvwxyz0123456789",
    },
    Sample {
        shape: "jwt",
        before: "jwt ",
        head: "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVP",
        tail: "mB92K27uhbUJU1p1rXyZ",
        after: " end",
        body: "dBjftJeZ4CVPmB92K27uhbUJU1p1rXyZ",
    },
    Sample {
        shape: "aws-secret-key-marker",
        before: "",
        head: "aws_secret_access_key = wJalrXUtnFEMIbK7MDENG",
        tail: "bPxRfiCYEXAMPLEKEY1234567",
        after: " end",
        body: "wJalrXUtnFEMIbK7MDENGbPxRfiCYEXAMPLEKEY1234567",
    },
];

fn windows(body: &str) -> impl Iterator<Item = &str> {
    (0..=body.len() - 6).map(move |i| &body[i..i + 6])
}

fn leaks(output: &str, body: &str) -> Option<String> {
    windows(body)
        .find(|w| output.contains(w))
        .map(str::to_owned)
}

fn preamble() -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for i in 0..300 {
        writeln!(out, "{:032x}", i * 7919 + 123_456_789).expect("writing to a String");
    }
    out
}

fn failures(build: impl Fn(&Sample) -> String) -> Vec<String> {
    SAMPLES
        .iter()
        .filter_map(|s| {
            let out = sanitize_upstream_text(&build(s), 1_000_000);
            leaks(&out, s.body).map(|w| format!("{}: leaked {w:?} in {out:?}", s.shape))
        })
        .collect()
}

#[test]
fn test_sanitize_upstream_text_split_secret_redacted_for_every_shape() {
    let bad = failures(|s| format!("{}{}\n{}{}", s.before, s.head, s.tail, s.after));
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn test_sanitize_upstream_text_split_secret_redacted_after_300_unanchored_lines() {
    let pre = preamble();
    let bad = failures(|s| format!("{pre}{}{}\n{}{}", s.before, s.head, s.tail, s.after));
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn test_sanitize_upstream_text_unsplit_secret_redacted_as_before() {
    let bad = failures(|s| format!("{}{}{}{}", s.before, s.head, s.tail, s.after));
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn test_sanitize_upstream_text_issue_7184_repro_redacts_key_tail() {
    let text = format!(
        "{}key sk-proj-AbCdEfGhIjKl\nMnOpQrStUvWxYz0123456789 end",
        preamble()
    );
    let out = sanitize_upstream_text(&text, 1_000_000);
    assert!(!out.contains("MnOpQrStUvWxYz0123456789"), "{out:?}");
}

#[test]
fn test_sanitize_upstream_text_issue_7185_bearer_continuation_is_redacted() {
    let out = sanitize_upstream_text(
        "Authorization: Bearer abcdefghijklmnop\nqrstuvwxyz0123456789",
        1000,
    );
    assert!(!out.contains("qrstuvwxyz0123456789"), "{out:?}");
}

#[test]
fn test_sanitize_upstream_text_unanchored_lines_are_not_consumed_by_glue() {
    let pre = preamble();
    let out = sanitize_upstream_text(&format!("{pre}tail"), 1_000_000);
    assert!(
        out.starts_with(&pre.lines().next().unwrap()[..32]),
        "{out:?}"
    );
    assert!(out.ends_with("tail"), "{out:?}");
}

fn wrap(text: &str, width: usize) -> String {
    text.as_bytes()
        .chunks(width)
        .map(|c| std::str::from_utf8(c).expect("ascii"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn long_key(body_len: usize) -> String {
    let body: String = (0..body_len)
        .map(|i| char::from(b'A' + u8::try_from((i * 7 + i / 26) % 26).expect("below 26")))
        .collect();
    format!("sk-proj-{body}")
}

#[test]
fn test_sanitize_upstream_text_issue_7204_long_wrapped_key_is_fully_redacted() {
    for body_len in [300, 900, 3000] {
        let key = long_key(body_len);
        let text = format!("error: upstream said {}\nend", wrap(&key, 40));
        let out = sanitize_upstream_text(&text, 1_000_000);
        let bad = leaks(&out, &key[key.len() - 40..]);
        assert!(bad.is_none(), "{body_len}: leaked {bad:?} in {out:?}");
        assert!(out.contains("[REDACTED"), "{out:?}");
    }
}

#[test]
fn test_sanitize_upstream_text_issue_7204_many_anchored_keys_each_get_their_own_budget() {
    let keys: Vec<String> = (0..3).map(|i| long_key(800 + i)).collect();
    let text = keys
        .iter()
        .map(|k| wrap(k, 40))
        .collect::<Vec<_>>()
        .join("\nsep\n");
    let out = sanitize_upstream_text(&text, 1_000_000);
    for key in &keys {
        let bad = leaks(&out, &key[key.len() - 40..]);
        assert!(bad.is_none(), "leaked {bad:?} in {out:?}");
    }
}

#[test]
fn test_sanitize_upstream_text_issue_7204_anchor_dense_text_redacts_every_key_within_budget() {
    let text = (0..5_000).fold(String::new(), |mut acc, i| {
        use std::fmt::Write as _;
        writeln!(acc, "sk-proj-{i:06}abcdef\nGHIJKLMNOPQRSTUV").expect("writing to a String");
        acc
    });
    let out = sanitize_upstream_text(&text, usize::MAX);
    assert!(!out.contains("sk-proj-"), "an anchor survived");
    assert!(!out.contains("abcdef"), "a key body survived");
    assert!(out.len() < text.len());
}
