// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! JSON CLI channel: emits JSONL events to stdout, reads prompts from stdin.
//!
//! Used when `--json` is active. All log output is forced to stderr before
//! this channel is constructed, so stdout carries clean JSONL only.
//!
//! # Double-emission prevention
//!
//! `JsonEventLayer` (in `zeph-core`) is the canonical emitter for `tool_call`,
//! `tool_result`, and `cost` events. The corresponding channel methods
//! (`send_tool_start`, `send_tool_output`, `send_usage`) are intentionally no-ops here.

use std::io::{BufRead, BufReader, IsTerminal};
use std::sync::Arc;

use zeph_common::money::Cents;
use zeph_core::channel::{
    Channel, ChannelError, ChannelMessage, ElicitationRequest, ElicitationResponse, StatusText,
    StopHint, TokenUsage, ToolOutputEvent, ToolStartEvent,
};
use zeph_core::json_event_sink::{JsonEvent, JsonEventSink};

/// CLI channel that emits structured JSON events to stdout.
///
/// Construct via [`JsonCliChannel::new`] and wrap in `AnyChannel::JsonCli`.
/// All assistive output goes through the shared [`JsonEventSink`]; only stdin
/// reading is internal to this channel.
#[derive(Debug)]
pub struct JsonCliChannel {
    sink: Arc<JsonEventSink>,
    /// Buffered stdin lines. `None` when stdin is a TTY (reads line-by-line).
    rx: tokio::sync::mpsc::Receiver<Option<String>>,
    /// Whether the caller should auto-approve confirmation prompts.
    auto: bool,
    /// True iff at least one `ResponseChunk` has been emitted since the last
    /// `ResponseEnd`. `ResponseEnd` must never be emitted when this is `false`.
    /// Both `send()` and `send_chunk()` set this to `true`; `flush_chunks()` resets it to `false`.
    pending_chunks: bool,
    /// Set by `try_recv()` when an exit/quit line is drained. Once set, `recv()`
    /// returns `Ok(None)` immediately instead of waiting on stdin, so an exit
    /// command discarded mid-drain still ends the session.
    exit_requested: bool,
    /// Last queue depth emitted as a `queue: N` status; the agent reports the count after
    /// every command, so unchanged values are suppressed to keep the JSONL stream quiet.
    last_queue_count: usize,
}

impl JsonCliChannel {
    /// Create a new channel.
    ///
    /// `auto` mirrors the `-y` / `--auto` flag: when `true`, `confirm()` always
    /// returns `true` without reading from stdin.
    #[must_use]
    pub fn new(sink: Arc<JsonEventSink>, auto: bool) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let is_tty = std::io::stdin().is_terminal();

        // Spawn a blocking reader thread so `recv` is cancel-safe.
        // TTY and piped stdin use the same line-by-line reader; no prompt is
        // printed in JSON mode.
        let _ = is_tty; // reserved for future TTY-specific behaviour
        std::thread::spawn(move || {
            let reader = BufReader::new(std::io::stdin().lock());
            for line in reader.lines() {
                if let Ok(l) = line {
                    if tx.blocking_send(Some(l)).is_err() {
                        break;
                    }
                } else {
                    let _ = tx.blocking_send(None);
                    break;
                }
            }
            // Signal EOF
            let _ = tx.blocking_send(None);
        });

        Self {
            sink,
            rx,
            auto,
            pending_chunks: false,
            exit_requested: false,
            last_queue_count: 0,
        }
    }
}

impl Channel for JsonCliChannel {
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        if self.exit_requested {
            return Ok(None);
        }
        loop {
            match self.rx.recv().await {
                Some(Some(line)) => {
                    let trimmed = line.trim();
                    match trimmed {
                        "" => continue,
                        "exit" | "quit" | "/exit" | "/quit" => return Ok(None),
                        _ => {}
                    }
                    let text = trimmed.to_owned();
                    self.sink.emit(&JsonEvent::Query {
                        text: &text,
                        queue_len: 0,
                    });
                    return Ok(Some(ChannelMessage {
                        text,
                        attachments: Vec::new(),
                        is_guest_context: false,
                        is_from_bot: false,
                        owner_key: None,
                    }));
                }
                Some(None) | None => return Ok(None), // EOF
            }
        }
    }

    fn try_recv(&mut self) -> Option<ChannelMessage> {
        if self.exit_requested {
            return None;
        }
        match self.rx.try_recv() {
            Ok(Some(line)) => {
                let trimmed = line.trim().to_owned();
                match trimmed.as_str() {
                    "" => None,
                    "exit" | "quit" | "/exit" | "/quit" => {
                        self.exit_requested = true;
                        None
                    }
                    _ => {
                        self.sink.emit(&JsonEvent::Query {
                            text: &trimmed,
                            queue_len: 0,
                        });
                        Some(ChannelMessage {
                            text: trimmed,
                            attachments: Vec::new(),
                            is_guest_context: false,
                            is_from_bot: false,
                            owner_key: None,
                        })
                    }
                }
            }
            _ => None,
        }
    }

    fn supports_exit(&self) -> bool {
        true
    }

    fn delivers_between_turns(&self) -> bool {
        false
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send(&mut self, text: &str) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::ResponseChunk { text });
        self.pending_chunks = true;
        Ok(())
    }

    /// No-op: `--json` output is a machine-readable JSONL contract downstream consumers parse
    /// programmatically. The resume banner (spec-068 §13.5) is a human-facing presentation
    /// nicety and must not leak into it as an unsolicited `ResponseChunk`, same as it is
    /// excluded from the process-startup path via `is_cli` in `src/runner.rs`.
    fn send_resume_banner(
        &mut self,
        _text: &str,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::ResponseChunk { text: chunk });
        self.pending_chunks = true;
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn flush_chunks(&mut self) -> Result<(), ChannelError> {
        if self.pending_chunks {
            self.sink.emit(&JsonEvent::ResponseEnd);
            self.pending_chunks = false;
        }
        Ok(())
    }

    fn send_typing(
        &mut self,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        // No typing indicator in JSON mode.
        std::future::ready(Ok(()))
    }

    async fn confirm(&mut self, prompt: &str) -> Result<bool, ChannelError> {
        if self.auto {
            return Ok(true);
        }
        // Emit a status event and read one y/n line from the channel.
        self.sink.emit(&JsonEvent::Status {
            message: &format!("{prompt} (y/n)"),
        });
        match self.rx.recv().await {
            Some(Some(line)) => Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes")),
            _ => Ok(false),
        }
    }

    fn elicit(
        &mut self,
        _request: ElicitationRequest,
    ) -> impl std::future::Future<Output = Result<ElicitationResponse, ChannelError>> + Send {
        // Elicitation is not supported in JSON mode; decline quietly to avoid log spam.
        std::future::ready(Ok(ElicitationResponse::Declined))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send_notice(&mut self, text: &str) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::Status { message: text });
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send_status(&mut self, text: &StatusText) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::Status {
            message: text.as_str(),
        });
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn clear_status(&mut self) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::Status { message: "" });
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send_queue_count(&mut self, count: usize) -> Result<(), ChannelError> {
        if count == self.last_queue_count {
            return Ok(());
        }
        self.last_queue_count = count;
        self.sink.emit(&JsonEvent::Status {
            message: &format!("queue: {count}"),
        });
        Ok(())
    }

    /// No-op: `JsonEventLayer` emits `tool_result` from its `after_tool` hook.
    /// Double-emission would corrupt the JSONL stream.
    fn send_tool_output(
        &mut self,
        _event: ToolOutputEvent,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }

    fn send_thinking_chunk(
        &mut self,
        chunk: &str,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        self.sink.emit(&JsonEvent::ThinkingChunk { text: chunk });
        std::future::ready(Ok(()))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The implemented trait requires an async method even though this implementation completes immediately."
    )]
    async fn send_stop_hint(&mut self, hint: StopHint) -> Result<(), ChannelError> {
        self.sink.emit(&JsonEvent::Status {
            message: &format!("stop_hint: {hint:?}"),
        });
        Ok(())
    }

    /// Emits one `cost` event per LLM call: that call's token counts and the
    /// session-cumulative estimated cost (`cost_cents` is already cumulative).
    fn send_usage(
        &mut self,
        usage: TokenUsage,
        _context_window: u64,
        cost_cents: Cents,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        self.sink.emit(&JsonEvent::Cost {
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_read_tokens: usage.cache_read,
            cost: cost_cents,
        });
        std::future::ready(Ok(()))
    }

    /// No-op: `JsonEventLayer` emits `tool_call` from its `before_tool` hook.
    fn send_tool_start(
        &mut self,
        _event: ToolStartEvent,
    ) -> impl std::future::Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use zeph_core::json_event_sink::JsonEventSink;

    use super::*;

    struct BufWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for BufWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Returns a `(sink, read_output)` pair. `read_output()` returns captured JSONL lines.
    fn make_test_sink() -> (Arc<JsonEventSink>, impl Fn() -> Vec<String>) {
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let buf_read = Arc::clone(&buf);

        let sink = Arc::new(JsonEventSink::with_writer(BufWriter(buf)));
        let read = move || {
            let data = buf_read.lock().unwrap();
            String::from_utf8(data.clone())
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        (sink, read)
    }

    fn event_field<'a>(line: &'a str, key: &str) -> &'a str {
        // minimal parse: find `"key":"value"` in the JSONL line
        let needle = format!("\"{key}\":\"");
        line.find(&needle).map_or("", |i| {
            let rest = &line[i + needle.len()..];
            &rest[..rest.find('"').unwrap_or(rest.len())]
        })
    }

    #[tokio::test]
    async fn send_usage_emits_cost_event_per_call_with_cumulative_usd() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        let usage = |input, output, cache_read| TokenUsage {
            input,
            output,
            cache_write: 0,
            cache_read,
        };
        ch.send_usage(usage(100, 20, 7), 8000, Cents::new(50.0))
            .await
            .unwrap();
        ch.send_usage(usage(40, 10, 0), 8000, Cents::new(75.0))
            .await
            .unwrap();
        let lines = read();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(first["event"], "cost");
        assert_eq!(first["input_tokens"], 100);
        assert_eq!(first["output_tokens"], 20);
        assert_eq!(first["cache_read_tokens"], 7);
        assert_eq!(first["estimated_usd"], 0.5);
        assert_eq!(second["input_tokens"], 40);
        assert_eq!(second["estimated_usd"], 0.75);
    }

    #[tokio::test]
    async fn flush_chunks_is_noop_without_chunks() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.flush_chunks().await.unwrap();
        assert!(
            read().is_empty(),
            "flush_chunks must not emit when no chunks were sent"
        );
    }

    #[tokio::test]
    async fn flush_chunks_emits_end_after_chunk() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_chunk("hello").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        assert_eq!(lines.len(), 2);
        assert_eq!(event_field(&lines[0], "event"), "response_chunk");
        assert_eq!(event_field(&lines[1], "event"), "response_end");
    }

    // Regression test for review finding M-N1 (spec-068 §13.2, #6420): the resume banner is a
    // human-facing presentation nicety and must not leak into the machine-readable JSONL
    // stream as an unsolicited `response_chunk`, the same way the process-startup path already
    // excludes JsonCli via `is_cli` (`src/runner.rs`). Both the S1
    // (`Agent::load_history`) and AC-23 (`Agent::load_and_resume_conversation`) banner call
    // sites reach the channel through `Channel::send_resume_banner`, so this exercises the
    // override directly rather than one specific caller.
    #[tokio::test]
    async fn send_resume_banner_is_noop_for_json_cli() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_resume_banner("\u{21bb} Resuming session — 34 messages, 12 turns.")
            .await
            .unwrap();
        ch.flush_chunks().await.unwrap();
        assert!(
            read().is_empty(),
            "send_resume_banner must not emit any JSONL event for --json output"
        );
    }

    #[tokio::test]
    async fn send_sets_pending_and_flush_emits_end() {
        // send() only emits ResponseChunk; flush_chunks() is the sole emitter of ResponseEnd.
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_chunk("a").await.unwrap();
        ch.send("b").await.unwrap();
        // No ResponseEnd yet — pending_chunks is still true after send()
        assert!(
            !read()
                .iter()
                .any(|l| event_field(l, "event") == "response_end"),
            "send() must not emit ResponseEnd"
        );
        ch.flush_chunks().await.unwrap();
        let lines = read();
        assert_eq!(
            lines
                .iter()
                .filter(|l| event_field(l, "event") == "response_end")
                .count(),
            1,
            "flush_chunks must emit exactly one ResponseEnd; got: {lines:?}"
        );
    }

    #[tokio::test]
    async fn send_after_send_chunk_then_flush_emits_single_end() {
        // send_chunk("a") + send("b") + flush => chunk(a), chunk(b), response_end.
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_chunk("a").await.unwrap();
        ch.send("b").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        assert_eq!(
            lines.len(),
            3,
            "expected chunk(a), chunk(b), response_end; got: {lines:?}"
        );
        assert_eq!(event_field(&lines[0], "event"), "response_chunk");
        assert_eq!(event_field(&lines[1], "event"), "response_chunk");
        assert_eq!(event_field(&lines[2], "event"), "response_end");
    }

    #[tokio::test]
    async fn two_sequential_sends_with_flush_emit_two_ends() {
        // Each send+flush pair emits exactly one ResponseEnd.
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send("first").await.unwrap();
        ch.flush_chunks().await.unwrap();
        ch.send("second").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        // chunk, end, chunk, end
        assert_eq!(lines.len(), 4);
        assert_eq!(event_field(&lines[1], "event"), "response_end");
        assert_eq!(event_field(&lines[3], "event"), "response_end");
    }

    #[tokio::test]
    async fn send_status_ok() {
        let (sink, _read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        assert!(
            ch.send_status(&StatusText::new("working…").unwrap())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn clear_status_keeps_empty_status_wire_line() {
        let (sink, read) = make_test_sink();
        let mut ch = crate::any::AnyChannel::JsonCli(JsonCliChannel::new(Arc::clone(&sink), false));
        ch.clear_status().await.unwrap();
        let lines = read();
        assert_eq!(lines.len(), 1);
        assert_eq!(event_field(&lines[0], "event"), "status");
        assert!(lines[0].contains("\"message\":\"\""), "{}", lines[0]);
    }

    #[tokio::test]
    async fn send_notice_emits_status_not_response_chunk() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_notice("Saved to memory — source: x (y)")
            .await
            .unwrap();
        let lines = read();
        assert_eq!(lines.len(), 1);
        assert_eq!(event_field(&lines[0], "event"), "status");
        assert!(!lines.iter().any(|l| l.contains("response_chunk")));
    }

    #[tokio::test]
    async fn send_thinking_chunk_emits_thinking_event_without_response_end() {
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_thinking_chunk("let me add").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(event_field(&lines[0], "event"), "thinking_chunk");
        assert_eq!(event_field(&lines[0], "text"), "let me add");
    }

    #[tokio::test]
    async fn no_ops_do_not_error() {
        use zeph_core::channel::{ToolOutputEvent, ToolStartEvent};
        let (sink, _read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        assert!(ch.send_typing().await.is_ok());
        assert!(
            ch.send_tool_start(ToolStartEvent {
                tool_name: "shell".into(),
                tool_call_id: zeph_common::ToolExecutionId::new("x").unwrap(),
                params: None,
                parent_tool_use_id: None,
                started_at: std::time::Instant::now(),
                speculative: false,
                sandbox_profile: None,
                is_mcp: false,
            })
            .await
            .is_ok()
        );
        assert!(
            ch.send_tool_output(ToolOutputEvent {
                tool_name: "shell".into(),
                display: "ok".into(),
                diff: None,
                filter_stats: None,
                kept_lines: None,
                locations: None,
                tool_call_id: zeph_common::ToolExecutionId::new("x").unwrap(),
                status: zeph_core::ToolStatus::Success,
                terminal_id: None,
                parent_tool_use_id: None,
                raw_response: None,
                started_at: None,
            })
            .await
            .is_ok()
        );
        assert!(
            ch.send_usage(
                TokenUsage {
                    input: 100,
                    output: 50,
                    ..TokenUsage::default()
                },
                200_000,
                Cents::ZERO,
            )
            .await
            .is_ok()
        );
        assert!(ch.send_stop_hint(StopHint::MaxTokens).await.is_ok());
    }

    #[test]
    fn does_not_deliver_between_turns() {
        let (sink, _) = make_test_sink();
        let ch = JsonCliChannel::new(sink, false);
        assert!(!ch.delivers_between_turns());
    }

    #[test]
    fn supports_exit_is_true() {
        let (sink, _) = make_test_sink();
        let ch = JsonCliChannel::new(sink, false);
        assert!(ch.supports_exit());
    }

    #[tokio::test]
    async fn send_then_marker_chunk_then_flush_emits_single_end() {
        // Regression for #3243: send() + send_chunk(marker) + flush_chunks() must emit exactly
        // one response_end. Previously send() emitted ResponseEnd, then flush_chunks() emitted
        // a second one when MARCH self-check appended a flag_marker chunk.
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send("The answer is 42.").await.unwrap();
        ch.send_chunk(" [flag]").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        let end_count = lines
            .iter()
            .filter(|l| event_field(l, "event") == "response_end")
            .count();
        assert_eq!(
            end_count, 1,
            "expected exactly one response_end; got {end_count} in: {lines:?}"
        );
    }

    #[tokio::test]
    async fn flag_marker_appended_via_send_chunk_has_single_end() {
        // Simulates: streaming response + self-check appends flag marker, then single flush.
        let (sink, read) = make_test_sink();
        let mut ch = JsonCliChannel::new(Arc::clone(&sink), false);
        ch.send_chunk("The answer is 42.").await.unwrap();
        ch.send_chunk(" [verify]").await.unwrap();
        ch.flush_chunks().await.unwrap();
        let lines = read();
        assert_eq!(lines.len(), 3, "expected 2 chunks + 1 end; got: {lines:?}");
        assert_eq!(event_field(&lines[0], "event"), "response_chunk");
        assert_eq!(event_field(&lines[1], "event"), "response_chunk");
        assert_eq!(event_field(&lines[2], "event"), "response_end");
    }

    #[test]
    fn try_recv_returns_none_when_no_input() {
        let (sink, _) = make_test_sink();
        let mut ch = JsonCliChannel::new(sink, false);
        assert!(ch.try_recv().is_none());
    }

    /// Constructs a channel with a directly-controlled sender, bypassing the
    /// background stdin-reading thread spawned by `new()`.
    fn make_test_channel(
        sink: Arc<JsonEventSink>,
    ) -> (JsonCliChannel, tokio::sync::mpsc::Sender<Option<String>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let ch = JsonCliChannel {
            sink,
            rx,
            auto: false,
            pending_chunks: false,
            exit_requested: false,
            last_queue_count: 0,
        };
        (ch, tx)
    }

    #[tokio::test]
    async fn send_queue_count_emits_only_on_change() {
        let (sink, read) = make_test_sink();
        let (mut ch, _tx) = make_test_channel(sink);

        ch.send_queue_count(0).await.unwrap();
        ch.send_queue_count(0).await.unwrap();
        assert!(read().is_empty(), "unchanged count must not emit");

        ch.send_queue_count(2).await.unwrap();
        ch.send_queue_count(2).await.unwrap();
        assert_eq!(read().len(), 1, "a changed count emits exactly once");
    }

    #[tokio::test]
    async fn try_recv_exit_is_discarded_not_returned_as_message() {
        // Regression for #5657: an exit/quit line drained via try_recv() must never
        // surface as a ChannelMessage that could be merged into pending queue content.
        let (sink, _read) = make_test_sink();
        let (mut ch, tx) = make_test_channel(sink);
        tx.send(Some("hello".to_owned())).await.unwrap();
        tx.send(Some("/exit".to_owned())).await.unwrap();

        let first = ch.try_recv();
        assert_eq!(first.map(|m| m.text), Some("hello".to_owned()));

        assert!(
            ch.try_recv().is_none(),
            "exit string must not be returned as a ChannelMessage"
        );
    }

    #[tokio::test]
    async fn recv_ends_session_after_try_recv_saw_exit() {
        // Once try_recv() has drained an exit/quit line, the next recv() must end the
        // session immediately (Ok(None)) rather than waiting on or returning further
        // buffered stdin lines.
        let (sink, _read) = make_test_sink();
        let (mut ch, tx) = make_test_channel(sink);
        tx.send(Some("/exit".to_owned())).await.unwrap();
        tx.send(Some("should never be read".to_owned()))
            .await
            .unwrap();

        assert!(ch.try_recv().is_none());
        let result = ch.recv().await.unwrap();
        assert!(
            result.is_none(),
            "recv() must end the session once exit_requested is set"
        );
    }

    #[tokio::test]
    async fn try_recv_recognizes_all_exit_synonyms() {
        for word in ["exit", "quit", "/exit", "/quit"] {
            let (sink, _read) = make_test_sink();
            let (mut ch, tx) = make_test_channel(sink);
            tx.send(Some(word.to_owned())).await.unwrap();
            assert!(
                ch.try_recv().is_none(),
                "{word:?} must be recognized as an exit synonym"
            );
            assert!(ch.exit_requested, "{word:?} must set exit_requested");
        }
    }

    #[tokio::test]
    async fn try_recv_recognizes_exit_synonyms_with_surrounding_whitespace() {
        // recv() matches on `line.trim()`; try_recv() must trim identically so the
        // two entry points never disagree on what counts as an exit line.
        for word in [" /exit", "/exit ", "  quit  ", "\texit\n"] {
            let (sink, _read) = make_test_sink();
            let (mut ch, tx) = make_test_channel(sink);
            tx.send(Some(word.to_owned())).await.unwrap();
            assert!(
                ch.try_recv().is_none(),
                "{word:?} must be recognized as an exit synonym after trimming"
            );
            assert!(ch.exit_requested, "{word:?} must set exit_requested");
        }
    }

    #[tokio::test]
    async fn try_recv_after_exit_requested_does_not_leak_buffered_content() {
        // Regression for #5657: once try_recv() has seen an exit line, a *further*
        // try_recv() call (not just recv()) must not surface any buffered lines
        // that arrived after the exit command.
        let (sink, _read) = make_test_sink();
        let (mut ch, tx) = make_test_channel(sink);
        tx.send(Some("/exit".to_owned())).await.unwrap();
        tx.send(Some("should never leak".to_owned())).await.unwrap();

        assert!(ch.try_recv().is_none(), "exit line must not be returned");
        assert!(
            ch.try_recv().is_none(),
            "a second try_recv() after exit_requested must not return buffered content"
        );
    }
}
