// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A scripted channel that records what the agent sends, and a tool executor with no tools.

#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::VecDeque;
use std::future::Future;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use zeph_core::channel::{Channel, ChannelError, ChannelMessage};
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

pub struct Capture {
    input: VecDeque<String>,
    output: Arc<Mutex<Vec<String>>>,
}

impl Capture {
    pub fn new(lines: &[&str]) -> (Self, Arc<Mutex<Vec<String>>>) {
        let output = Arc::new(Mutex::new(Vec::new()));
        let channel = Self {
            input: lines.iter().map(|s| (*s).to_owned()).collect(),
            output: Arc::clone(&output),
        };
        (channel, output)
    }

    fn record(&self, text: &str) {
        self.output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(text.to_owned());
    }
}

impl Channel for Capture {
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        Ok(self.input.pop_front().map(|text| ChannelMessage {
            text,
            attachments: vec![],
            is_guest_context: false,
            is_from_bot: false,
            owner_key: None,
        }))
    }
    fn try_recv(&mut self) -> Option<ChannelMessage> {
        None
    }
    /// A local interactive channel: slash commands that require auth are allowed.
    fn supports_exit(&self) -> bool {
        true
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send(&mut self, text: &str) -> Result<(), ChannelError> {
        self.record(text);
        Ok(())
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        self.record(chunk);
        Ok(())
    }
    fn flush_chunks(&mut self) -> impl Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }
}

pub struct NoTools;

impl ToolExecutor for NoTools {
    fn execute(
        &self,
        _response: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

/// Minimal HTTP/1.1 server answering every request with `reply` and recording the request bodies.
/// Unlike `billing_common::FakeClaude` it exposes its address, for providers built from config.
pub struct FakeApi {
    pub uri: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeApi {
    pub fn start(reply: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(&stream, &reply, &log);
            }
        });
        Self { uri, requests }
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(stream: &TcpStream, reply: &Value, log: &Mutex<Vec<Value>>) {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    // Model-list probes are bodiless GETs and are not chat requests.
    if let Ok(request) = serde_json::from_slice(&body) {
        log.lock().unwrap().push(request);
    }
    let reply = reply.to_string();
    let mut out = stream;
    let _ = write!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\
         content-length: {}\r\n\r\n{reply}",
        reply.len()
    );
}
