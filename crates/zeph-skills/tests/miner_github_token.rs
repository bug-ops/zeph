// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7249: the miner reads the GitHub token from a byte stream (stdin)
//! through `GithubToken::read_from`, which validates and normalizes it.
//!
//! Assumed API: `GithubToken::expose(&self) -> &str`, `GithubTokenError::{Empty, TooLong,
//! InvalidUtf8, ControlChar, Io}`, `MAX_TOKEN_BYTES == 4096`.

use std::io::{self, Read};

use zeph_skills::miner::{GithubToken, GithubTokenError, MAX_TOKEN_BYTES};

fn read(bytes: &[u8]) -> Result<GithubToken, GithubTokenError> {
    GithubToken::read_from(bytes)
}

fn read_ok(bytes: &[u8]) -> String {
    match read(bytes) {
        Ok(t) => t.expose().to_owned(),
        Err(e) => panic!("expected a token, got {e}"),
    }
}

fn read_err(bytes: &[u8]) -> GithubTokenError {
    match read(bytes) {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

#[test]
fn test_read_from_strips_one_trailing_lf() {
    assert_eq!(read_ok(b"abc\n"), "abc");
}

#[test]
fn test_read_from_strips_one_trailing_crlf() {
    assert_eq!(read_ok(b"abc\r\n"), "abc");
}

#[test]
fn test_read_from_accepts_token_without_line_ending() {
    assert_eq!(read_ok(b"ghp_abc123"), "ghp_abc123");
}

#[test]
fn test_read_from_accepts_exactly_max_bytes() {
    let token = "a".repeat(MAX_TOKEN_BYTES);
    assert_eq!(read_ok(token.as_bytes()), token);
}

#[test]
fn test_read_from_empty_input_is_empty() {
    assert!(matches!(read_err(b""), GithubTokenError::Empty));
}

#[test]
fn test_read_from_only_line_ending_is_empty() {
    assert!(matches!(read_err(b"\n"), GithubTokenError::Empty));
    assert!(matches!(read_err(b"\r\n"), GithubTokenError::Empty));
}

#[test]
fn test_read_from_over_max_bytes_is_too_long() {
    let token = "a".repeat(MAX_TOKEN_BYTES + 1);
    assert!(matches!(
        read_err(token.as_bytes()),
        GithubTokenError::TooLong
    ));
}

#[test]
fn test_read_from_endless_stream_is_too_long_without_reading_it_all() {
    struct Endless;
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b'a');
            Ok(buf.len())
        }
    }
    assert!(matches!(
        GithubToken::read_from(Endless),
        Err(GithubTokenError::TooLong)
    ));
}

#[test]
fn test_read_from_invalid_utf8_is_rejected() {
    assert!(matches!(
        read_err(&[b'a', 0xFF, b'b']),
        GithubTokenError::InvalidUtf8
    ));
}

#[test]
fn test_read_from_interior_newline_is_control_char() {
    assert!(matches!(read_err(b"a\nb"), GithubTokenError::ControlChar));
}

#[test]
fn test_read_from_second_trailing_newline_is_control_char() {
    assert!(matches!(
        read_err(b"abc\n\n"),
        GithubTokenError::ControlChar
    ));
}

#[test]
fn test_read_from_tab_and_nul_are_control_chars() {
    assert!(matches!(read_err(b"a\tb"), GithubTokenError::ControlChar));
    assert!(matches!(read_err(b"a\0b"), GithubTokenError::ControlChar));
}

#[test]
fn test_read_from_io_failure_is_io_error() {
    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("boom"))
        }
    }
    assert!(matches!(
        GithubToken::read_from(Failing),
        Err(GithubTokenError::Io(_))
    ));
}
