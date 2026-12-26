// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Agent fixtures billed against a fake Claude server: every billed request costs 1 cent.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::VecDeque;
use std::future::Future;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use zeph_common::money::{Cents, CentsPer1k};
use zeph_core::channel::{Channel, ChannelError, ChannelMessage};
use zeph_core::cost::{CostTracker, DailyBudget, DailyLedger, ModelPricing};
use zeph_llm::any::AnyProvider;
use zeph_llm::claude::ClaudeProvider;

pub const MODEL: &str = "claude-sonnet-5-6";

pub struct Script(VecDeque<String>);

impl Script {
    pub fn new(lines: &[&str]) -> Self {
        Self(lines.iter().map(|s| (*s).to_owned()).collect())
    }

    fn next(&mut self) -> Option<ChannelMessage> {
        self.0.pop_front().map(|text| ChannelMessage {
            text,
            attachments: vec![],
            is_guest_context: false,
            is_from_bot: false,
            owner_key: None,
        })
    }
}

impl Channel for Script {
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        Ok(self.next())
    }
    fn try_recv(&mut self) -> Option<ChannelMessage> {
        None
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send(&mut self, _text: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send_chunk(&mut self, _chunk: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    fn flush_chunks(&mut self) -> impl Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// Minimal HTTP/1.1 server: answers each request with the next scripted body, repeating the last
/// one, and records the request bodies.
pub struct FakeClaude {
    uri: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeClaude {
    pub fn start(replies: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(&stream, &replies, &log);
            }
        });
        Self { uri, requests }
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    pub fn provider(&self) -> AnyProvider {
        AnyProvider::Claude(
            ClaudeProvider::new("k".to_owned(), MODEL.to_owned(), 256)
                .with_base_url(self.uri.clone()),
        )
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "test helper: a failure fails the test"
)]
fn serve(stream: &TcpStream, replies: &[Value], log: &Mutex<Vec<Value>>) {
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
    let index = {
        let mut log = log.lock().unwrap();
        log.push(serde_json::from_slice(&body).unwrap());
        log.len() - 1
    };
    let reply = replies[index.min(replies.len() - 1)].to_string();
    let mut out = stream;
    let _ = write!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\
         content-length: {}\r\n\r\n{reply}",
        reply.len()
    );
}

pub fn reply(content: &Value, stop_reason: &str) -> Value {
    json!({
        "id": "msg_test", "type": "message", "role": "assistant", "model": MODEL,
        "content": content, "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

/// A tracker over `ledger`; a second one over a clone of it observes the agent's spend. The
/// empty id covers the unset model name of a bare `Agent::new`.
pub fn tracker(ledger: &DailyLedger) -> CostTracker {
    let price = ModelPricing {
        prompt_cents_per_1k: CentsPer1k::new(100.0),
        completion_cents_per_1k: CentsPer1k::new(0.0),
        cache_read_cents_per_1k: CentsPer1k::new(0.0),
        cache_write_cents_per_1k: CentsPer1k::new(0.0),
    };
    CostTracker::with_ledger(DailyBudget::Unlimited, ledger.clone())
        .with_pricing("", price.clone())
        .with_pricing(MODEL, price)
}

pub fn cents(requests: usize) -> Cents {
    Cents::new(f64::from(u32::try_from(requests).unwrap()))
}
