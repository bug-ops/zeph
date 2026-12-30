// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Size-capped reads of [`reqwest::Response`] bodies.
//!
//! A remote endpoint is untrusted: without a cap, a hostile or compromised server can stream
//! gigabytes inside the request timeout. [`read_capped`] and [`read_prefix`] abort as soon as the
//! declared length or the bytes received so far cross the [`BodyLimit`], so memory use is bounded
//! by the limit and not by what the peer chooses to send.
//!
//! Requires the `http` feature.
//!
//! # Examples
//!
//! ```
//! use zeph_common::http::BodyLimit;
//!
//! let limit = BodyLimit::new(4096).expect("non-zero");
//! assert_eq!(limit.get(), 4096);
//! assert!(BodyLimit::new(0).is_none());
//! ```

use std::future::ready;
use std::num::NonZeroUsize;

use bytes::Bytes;
use futures::StreamExt as _;
use futures_core::Stream;

const UTF8_BOM: &[u8] = "\u{feff}".as_bytes();

/// Removes every byte order mark at the start of a byte stream, even one split across chunks.
///
/// Must sit before `eventsource_stream`'s `.eventsource()`, which panics on a leading byte order
/// mark (RUSTSEC-2026-0733). Errors pass through unchanged.
///
/// # Examples
///
/// ```
/// use futures::StreamExt as _;
/// use zeph_common::http::strip_leading_bom;
///
/// # futures::executor::block_on(async {
/// let chunks = futures::stream::iter([Ok::<_, ()>(&b"\xEF\xBB"[..]), Ok(b"\xBFdata")]);
/// let out: Vec<_> = strip_leading_bom(chunks).collect().await;
/// assert_eq!(out, [Ok("data".into())]);
/// # });
/// ```
pub fn strip_leading_bom<S, B, E>(stream: S) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    // `Some` holds the bytes of a possibly incomplete byte order mark; `None` once past the start.
    stream
        .scan(Some(Vec::new()), |head: &mut Option<Vec<u8>>, item| {
            let out = item.map(|chunk| {
                let Some(pending) = head else {
                    return Some(Bytes::copy_from_slice(chunk.as_ref()));
                };
                pending.extend_from_slice(chunk.as_ref());
                while pending.starts_with(UTF8_BOM) {
                    pending.drain(..UTF8_BOM.len());
                }
                if UTF8_BOM.starts_with(pending) {
                    return None;
                }
                head.take().map(Bytes::from)
            });
            ready(Some(out.transpose()))
        })
        .filter_map(ready)
}

/// Maximum number of bytes accepted for one response body.
///
/// Zero is unrepresentable: a limit that rejects every body is a configuration bug, not a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyLimit(NonZeroUsize);

impl BodyLimit {
    /// Builds a limit from a byte count, or `None` when it is zero.
    #[must_use]
    pub const fn new(bytes: usize) -> Option<Self> {
        match NonZeroUsize::new(bytes) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Builds a limit from a compile-time constant byte count.
    ///
    /// In a `const` context a zero value fails the build instead of panicking at runtime.
    ///
    /// # Panics
    ///
    /// Panics when `bytes` is zero.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_common::http::BodyLimit;
    ///
    /// const LIMIT: BodyLimit = BodyLimit::from_const(4096);
    /// assert_eq!(LIMIT.get(), 4096);
    /// ```
    #[must_use]
    pub const fn from_const(bytes: usize) -> Self {
        match Self::new(bytes) {
            Some(limit) => limit,
            None => panic!("body limit must be non-zero"),
        }
    }

    /// Wraps an already validated non-zero byte count.
    #[must_use]
    pub const fn from_non_zero(bytes: NonZeroUsize) -> Self {
        Self(bytes)
    }

    /// The limit in bytes.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0.get()
    }
}

/// Failure of a capped body read.
#[derive(Debug, thiserror::Error)]
pub enum BodyReadError {
    /// The declared `Content-Length` or the received bytes exceeded the limit.
    #[error("response body exceeded the {limit}-byte limit")]
    TooLarge {
        /// The cap that was exceeded, in bytes.
        limit: usize,
    },
    /// The transport failed while reading the body.
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),
}

/// Reads the whole body of `resp`, failing as soon as it exceeds `limit`.
///
/// A declared `Content-Length` above the limit is rejected before any body byte is read;
/// otherwise chunks are accumulated and the read aborts at the first chunk that crosses the limit.
///
/// # Errors
///
/// [`BodyReadError::TooLarge`] when the limit is exceeded, [`BodyReadError::Transport`] on
/// transport errors.
#[tracing::instrument(name = "common.http.read_capped", skip_all, fields(limit = limit.get()), err)]
pub async fn read_capped(
    mut resp: reqwest::Response,
    limit: BodyLimit,
) -> Result<Vec<u8>, BodyReadError> {
    let max = limit.get();
    let declared = resp.content_length();
    if declared.is_some_and(|len| usize::try_from(len).map_or(true, |len| len > max)) {
        return Err(BodyReadError::TooLarge { limit: max });
    }
    let capacity = declared.map_or(0, |len| usize::try_from(len).map_or(0, |len| len.min(max)));
    let mut body = Vec::with_capacity(capacity);
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(BodyReadError::TooLarge { limit: max });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads at most `limit` bytes of `resp` for diagnostics; never fails.
///
/// Transport errors and an over-long body both just end the read, so the result is the best-effort
/// prefix received so far.
#[tracing::instrument(name = "common.http.read_prefix", skip_all, fields(limit = limit.get()))]
pub async fn read_prefix(mut resp: reqwest::Response, limit: BodyLimit) -> Vec<u8> {
    let max = limit.get();
    let mut body = Vec::new();
    while body.len() < max {
        match resp.chunk().await {
            Ok(Some(mut chunk)) => {
                chunk.truncate(max - body.len());
                body.extend_from_slice(&chunk);
            }
            Ok(None) | Err(_) => break,
        }
    }
    body
}

/// Proxy routing decided from the process environment, mirroring hyper-util `Builder::from_env`.
///
/// Holds only accepted values: a value that does not parse, lacks an authority or names an
/// unsupported scheme is dropped, as hyper-util does.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct EnvProxyPlan {
    /// Proxy URL for `http://` destinations.
    pub http: Option<String>,
    /// Proxy URL for `https://` destinations.
    pub https: Option<String>,
    /// Raw `NO_PROXY` list; `None` when unset or empty.
    pub no: Option<String>,
}

/// Replaces the `user:password@` part of a proxy URL, with or without a scheme, by `***@`.
fn redact_proxy_credentials(url: &str) -> String {
    let (prefix, rest) = url
        .split_once("://")
        .map_or(("", url), |(scheme, rest)| (scheme, rest));
    let scheme_part = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}://")
    };
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme_part}***@{host}{tail}"),
        None => url.to_owned(),
    }
}

impl std::fmt::Debug for EnvProxyPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |url: &Option<String>| url.as_deref().map(redact_proxy_credentials);
        f.debug_struct("EnvProxyPlan")
            .field("http", &redact(&self.http))
            .field("https", &redact(&self.https))
            .field("no", &self.no)
            .finish()
    }
}

/// First variable of `names` that is set wins, even when its value is empty (hyper-util
/// `get_first_env`), so an empty `HTTPS_PROXY` hides `https_proxy`.
fn first_set(lookup: &impl Fn(&str) -> Option<String>, names: [&str; 2]) -> String {
    names.into_iter().find_map(lookup).unwrap_or_default()
}

/// A proxy value hyper-util would accept: it parses as a URI with an authority and has no scheme
/// or one of http, https, socks4, socks4a, socks5, socks5h.
fn accepted_proxy(value: &str) -> Option<String> {
    let uri = value.parse::<http::Uri>().ok()?;
    uri.authority()?;
    let scheme_ok = uri.scheme().is_none_or(|s| {
        matches!(
            s.as_str(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        )
    });
    scheme_ok.then(|| value.to_owned())
}

/// Computes the [`EnvProxyPlan`] from an environment lookup function.
///
/// Routing equals hyper-util 0.1.22 `Builder::from_env().build()` for the same lookup, and the
/// operating-system proxy settings are never consulted. A set `REQUEST_METHOD` (CGI) yields an
/// empty plan, so an attacker-controlled `HTTP_PROXY` header variable is ignored. `lookup` must
/// report a set variable even when its value is not valid UTF-8.
///
/// # Examples
///
/// ```
/// use zeph_common::http::env_proxy_plan;
///
/// let plan = env_proxy_plan(|k| (k == "ALL_PROXY").then(|| "http://proxy:3128".to_owned()));
/// assert_eq!(plan.https.as_deref(), Some("http://proxy:3128"));
/// ```
#[must_use]
pub fn env_proxy_plan(lookup: impl Fn(&str) -> Option<String>) -> EnvProxyPlan {
    if lookup("REQUEST_METHOD").is_some() {
        return EnvProxyPlan::default();
    }
    let all = accepted_proxy(&first_set(&lookup, ["ALL_PROXY", "all_proxy"]));
    let http =
        accepted_proxy(&first_set(&lookup, ["HTTP_PROXY", "http_proxy"])).or_else(|| all.clone());
    let https = accepted_proxy(&first_set(&lookup, ["HTTPS_PROXY", "https_proxy"])).or(all);
    let no = Some(first_set(&lookup, ["NO_PROXY", "no_proxy"])).filter(|v| !v.is_empty());
    EnvProxyPlan { http, https, no }
}

/// Proxies for the process environment, empty when none apply.
///
/// An invalid value that reqwest rejects is skipped with a warning.
///
/// # Examples
///
/// ```
/// // Empty unless a proxy variable is set in the environment.
/// let proxies = zeph_common::http::env_proxies();
/// let _client = proxies
///     .into_iter()
///     .fold(reqwest::Client::builder().no_proxy(), reqwest::ClientBuilder::proxy)
///     .build()
///     .unwrap();
/// ```
#[must_use]
pub fn env_proxies() -> Vec<reqwest::Proxy> {
    let plan =
        env_proxy_plan(|name| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()));
    let no_proxy = || plan.no.as_deref().and_then(reqwest::NoProxy::from_string);
    [
        plan.http.as_deref().map(reqwest::Proxy::http),
        plan.https.as_deref().map(reqwest::Proxy::https),
    ]
    .into_iter()
    .flatten()
    .filter_map(|built| match built {
        Ok(proxy) => Some(proxy.no_proxy(no_proxy())),
        Err(e) => {
            tracing::warn!(error = %e, "ignoring invalid proxy from the environment");
            None
        }
    })
    .collect()
}

/// Builds a client that takes proxies from the environment variables only.
///
/// `reqwest` additionally reads the operating-system proxy settings by default, which can route a
/// pinned or LLM-facing client through an unexpected proxy. This drops those and keeps the
/// environment variables, with the same routing as hyper-util.
///
/// # Examples
///
/// ```
/// use zeph_common::http::EnvProxyOnly as _;
///
/// let client = reqwest::Client::builder().env_proxies_only().build().unwrap();
/// # drop(client);
/// ```
pub trait EnvProxyOnly {
    /// Replaces the default proxy discovery with [`env_proxies`].
    #[must_use]
    fn env_proxies_only(self) -> Self;
}

impl EnvProxyOnly for reqwest::ClientBuilder {
    fn env_proxies_only(self) -> Self {
        env_proxies()
            .into_iter()
            .fold(self.no_proxy(), reqwest::ClientBuilder::proxy)
    }
}

#[cfg(test)]
mod tests {
    async fn stripped(chunks: &[&[u8]]) -> Vec<u8> {
        let stream = futures::stream::iter(chunks.iter().map(Ok::<_, ()>));
        super::strip_leading_bom(stream)
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await
            .concat()
    }

    #[tokio::test]
    async fn strip_leading_bom_handles_any_chunk_split() {
        let body = "\u{feff}\u{feff}data: \u{feff}\n\n".as_bytes();
        let expected = "data: \u{feff}\n\n".as_bytes();
        for split in 0..=body.len() {
            let (a, b) = body.split_at(split);
            assert_eq!(stripped(&[a, b]).await, expected, "split at {split}");
        }
    }

    #[tokio::test]
    async fn strip_leading_bom_keeps_other_bytes() {
        assert_eq!(stripped(&[b"\xEF", b"\xBB\xBE"]).await, b"\xEF\xBB\xBE");
        assert_eq!(stripped(&[b"", b"data"]).await, b"data");
    }

    #[tokio::test]
    async fn strip_leading_bom_passes_errors_through() {
        let stream = futures::stream::iter([Ok::<&[u8], u8>(b"\xEF"), Err(7)]);
        let out: Vec<_> = super::strip_leading_bom(stream).collect().await;
        assert_eq!(out, [Err(7)]);
    }

    #[test]
    fn env_proxy_plan_debug_redacts_credentials() {
        let plan = super::EnvProxyPlan {
            http: Some("http://alice:s3cret@proxy.example:8080".into()),
            https: Some("https://proxy.example:8443/path".into()),
            no: Some("localhost".into()),
        };
        let debug = format!("{plan:?}");
        assert!(
            !debug.contains("s3cret") && !debug.contains("alice"),
            "{debug}"
        );
        assert!(debug.contains("***@proxy.example:8080"), "{debug}");
        assert!(debug.contains("https://proxy.example:8443/path"), "{debug}");
    }

    #[test]
    fn scheme_less_proxy_credentials_are_redacted() {
        for (raw, expected) in [
            ("user:pw@host:3128", "***@host:3128"),
            ("user:pw@host:3128/path", "***@host:3128/path"),
            ("host:3128", "host:3128"),
            ("socks5://u:p@h:1080", "socks5://***@h:1080"),
        ] {
            assert_eq!(super::redact_proxy_credentials(raw), expected);
        }
        let plan = super::EnvProxyPlan {
            http: Some("user:pw@host:3128".into()),
            https: None,
            no: None,
        };
        assert!(!format!("{plan:?}").contains("pw"));
    }

    use std::assert_matches;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    const LIMIT: usize = 1024;
    const CHUNKED_HEAD: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

    fn serve(head: &'static str, chunks: Vec<Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf);
            sock.write_all(head.as_bytes()).unwrap();
            for chunk in chunks {
                if sock.write_all(&chunk).is_err() {
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        format!("http://{addr}/")
    }

    fn chunked(sizes: &[usize]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &n in sizes {
            out.push(format!("{n:x}\r\n").into_bytes());
            out.push(vec![b'a'; n]);
            out.push(b"\r\n".to_vec());
        }
        out.push(b"0\r\n\r\n".to_vec());
        out
    }

    fn limit() -> BodyLimit {
        BodyLimit::new(LIMIT).unwrap()
    }

    #[test]
    fn zero_limit_is_unrepresentable() {
        assert!(BodyLimit::new(0).is_none());
    }

    #[tokio::test]
    async fn chunked_over_limit_is_rejected_mid_stream() {
        let url = serve(CHUNKED_HEAD, chunked(&[600, 600, 600]));
        let resp = reqwest::get(&url).await.unwrap();
        let err = read_capped(resp, limit()).await.unwrap_err();
        assert_matches!(err, BodyReadError::TooLarge { limit: LIMIT });
    }

    #[tokio::test]
    async fn content_length_over_limit_is_rejected_before_reading_body() {
        // Declares 1 MiB but sends no body byte: only the header check can reject it.
        let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n", vec![]);
        let resp = reqwest::get(&url).await.unwrap();
        let err = read_capped(resp, limit()).await.unwrap_err();
        assert_matches!(err, BodyReadError::TooLarge { limit: LIMIT });
    }

    #[tokio::test]
    async fn body_at_limit_is_accepted() {
        let url = serve(CHUNKED_HEAD, chunked(&[LIMIT / 2, LIMIT / 2]));
        let resp = reqwest::get(&url).await.unwrap();
        let body = read_capped(resp, limit()).await.unwrap();
        assert_eq!(body.len(), LIMIT);
    }

    #[tokio::test]
    async fn prefix_is_truncated_to_limit() {
        let url = serve(CHUNKED_HEAD, chunked(&[600, 600]));
        let resp = reqwest::get(&url).await.unwrap();
        let body = read_prefix(resp, limit()).await;
        assert_eq!(body.len(), LIMIT);
    }

    fn plan_of(pairs: &[(&str, &str)]) -> EnvProxyPlan {
        env_proxy_plan(|k| {
            pairs
                .iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    #[test]
    fn env_proxy_plan_cgi_request_method_drops_every_proxy() {
        let p = plan_of(&[
            ("REQUEST_METHOD", "GET"),
            ("HTTP_PROXY", "http://evil:1"),
            ("ALL_PROXY", "http://evil:2"),
            ("NO_PROXY", "x"),
        ]);
        assert_eq!(p, EnvProxyPlan::default());
    }

    #[test]
    fn env_proxy_plan_set_empty_variable_shadows_the_lower_case_one() {
        let p = plan_of(&[("HTTPS_PROXY", ""), ("https_proxy", "http://low:1")]);
        assert_eq!(p.https, None);
    }

    #[test]
    fn env_proxy_plan_rejects_unsupported_scheme_and_missing_authority() {
        for bad in ["ftp://p:1", "ws://p:1", "/just/a/path", "not a uri"] {
            assert_eq!(plan_of(&[("HTTP_PROXY", bad)]).http, None, "{bad}");
        }
    }

    #[test]
    fn env_proxy_plan_accepts_socks_and_scheme_less_values() {
        for ok in [
            "socks4://p:1",
            "socks4a://p:1",
            "socks5://p:1",
            "socks5h://u:pw@p:1",
            "p:3128",
            "https://p:1",
        ] {
            assert_eq!(plan_of(&[("HTTPS_PROXY", ok)]).https.as_deref(), Some(ok));
        }
    }

    #[test]
    fn env_proxy_plan_rejected_specific_value_falls_back_to_all_proxy() {
        let p = plan_of(&[("HTTP_PROXY", "ftp://p:1"), ("ALL_PROXY", "http://all:1")]);
        assert_eq!(p.http.as_deref(), Some("http://all:1"));
    }

    #[test]
    fn env_proxy_plan_empty_no_proxy_is_none() {
        assert_eq!(plan_of(&[("NO_PROXY", "")]).no, None);
    }
}
