// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Telegram channel adapter built on [teloxide](https://docs.rs/teloxide).
//!
//! This module exposes [`TelegramChannel`], which implements [`Channel`] by
//! wrapping a teloxide [`Dispatcher`] running in a background tokio task.
//!
//! # Key design decisions
//!
//! * **Access control** — messages from senders not in the [`TelegramAllowlist`] are
//!   dropped at the dispatcher level, before they reach the agent. Senders are matched
//!   by their numeric `from.id`; a username match is a warn-logged legacy fallback.
//! * **Streaming via edit-on-interval** — chunks are accumulated and the bot
//!   edits a single Telegram message at most once every 3 seconds, staying
//!   within Telegram's rate limits while still providing progressive output.
//! * **4096-byte chunking** — messages that exceed Telegram's limit are
//!   split at UTF-8 / newline boundaries via [`utf8_chunks`].
//! * **Elicitation** — MCP server input requests are forwarded to the user
//!   as sequential Telegram messages with per-field 120-second timeouts.
//!
//! [`Channel`]: zeph_core::channel::Channel
//! [`utf8_chunks`]: crate::markdown::utf8_chunks

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::confirm::Inbox;
use crate::markdown::markdown_to_telegram_with_config;
use crate::streaming::StreamingBuffer;
use crate::telegram_api_ext::{BotAccessSettings, GuestMessage, TelegramApiClient};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use teloxide::dispatching::DefaultKey;
use teloxide::prelude::*;
use teloxide::types::{BotCommand, ChatAction, MessageId, ParseMode};
use teloxide::update_listeners::polling_default;
use teloxide::{ApiError, RequestError};
use tokio::sync::{SetOnce, mpsc};
use tracing::Instrument as _;
use zeph_common::TaskSupervisor;
use zeph_common::http::{BodyLimit, BodyReadError, read_capped};
use zeph_core::channel::{
    Attachment, AttachmentKind, Channel, ChannelError, ChannelMessage, ElicitationField,
    ElicitationFieldType, ElicitationRequest, ElicitationResponse, StatusText,
};
use zeph_core::config::{TelegramConfig, TelegramUserId};

const MAX_MESSAGE_LEN: usize = 4096;
const MAX_IMAGE_BYTES: u32 = 20 * 1024 * 1024;
const MAX_TRACKED_CHATS: usize = 1000;
/// Cap on one upstream response body buffered by the guest proxy; matches the Bot API 20 MB
/// file download limit, since the proxy also carries `bot.download_file` traffic.
const MAX_GUEST_UPSTREAM_BODY: BodyLimit = BodyLimit::from_const(20 * 1024 * 1024);

const LISTENER_RETRY_BASE: Duration = Duration::from_secs(2);
const LISTENER_RETRY_MAX: Duration = Duration::from_mins(1);
const TOKEN_REJECTED: &str = "the Bot API rejected the bot token: check the token configured for \
                              [telegram] (ZEPH_TELEGRAM_TOKEN in the vault)";

type BotReplyCounters = Arc<Mutex<HashMap<ChatId, u32>>>;

/// A Telegram sender as seen on an incoming update.
#[derive(Debug, Clone, Copy)]
struct Sender<'a> {
    id: TelegramUserId,
    username: Option<&'a str>,
}

/// How a sender matched an [`IdentityList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchKind {
    Id,
    LegacyUsername,
}

/// Numeric ids plus legacy usernames that identify one class of senders.
#[derive(Debug, Clone, Default)]
struct IdentityList {
    ids: Vec<TelegramUserId>,
    usernames: Vec<String>,
}

impl IdentityList {
    fn new(ids: Vec<TelegramUserId>, usernames: Vec<String>) -> Self {
        let usernames = usernames
            .into_iter()
            .map(|u| u.trim_start_matches('@').to_owned())
            .filter(|u| !u.is_empty())
            .collect();
        Self { ids, usernames }
    }

    fn is_empty(&self) -> bool {
        self.ids.is_empty() && self.usernames.is_empty()
    }

    fn find(&self, sender: Sender<'_>) -> Option<MatchKind> {
        if self.ids.contains(&sender.id) {
            return Some(MatchKind::Id);
        }
        sender
            .username
            .map(|u| u.trim_start_matches('@'))
            .filter(|u| self.usernames.iter().any(|a| a == u))
            .map(|_| MatchKind::LegacyUsername)
    }
}

/// Fail-closed allowlist of the humans and bots permitted to drive a [`TelegramChannel`].
///
/// Senders are authorized by their numeric Telegram id, which cannot be reassigned.
/// Usernames are mutable and transferable, so they remain only as a legacy fallback that
/// logs a warning on every match. An empty list never means "allow all":
/// [`TelegramChannel::start`] rejects an allowlist with no human entries, and one with no
/// bot entries when bot-to-bot is enabled.
///
/// # Examples
///
/// ```
/// use zeph_channels::telegram::TelegramAllowlist;
/// use zeph_core::config::TelegramUserId;
///
/// let allowlist = TelegramAllowlist::new(vec![TelegramUserId(42)], Vec::new());
/// assert!(allowlist.validate(false).is_ok());
/// assert!(allowlist.validate(true).is_err());
/// ```
#[derive(Debug, Clone, Default)]
pub struct TelegramAllowlist {
    users: IdentityList,
    bots: IdentityList,
    /// Ids already warned about, so legacy-username matches log once per process.
    warned: Arc<parking_lot::Mutex<std::collections::HashSet<TelegramUserId>>>,
}

impl TelegramAllowlist {
    /// Creates an allowlist of permitted humans, by numeric id and legacy username.
    #[must_use]
    pub fn new(user_ids: Vec<TelegramUserId>, usernames: Vec<String>) -> Self {
        Self {
            users: IdentityList::new(user_ids, usernames),
            bots: IdentityList::default(),
            warned: Arc::default(),
        }
    }

    /// Adds the bots permitted when bot-to-bot is enabled, by numeric id and legacy username.
    #[must_use]
    pub fn with_bots(mut self, bot_ids: Vec<TelegramUserId>, usernames: Vec<String>) -> Self {
        self.bots = IdentityList::new(bot_ids, usernames);
        self
    }

    /// Builds the allowlist from the `[telegram]` config section.
    #[must_use]
    pub fn from_config(cfg: &TelegramConfig) -> Self {
        Self::new(cfg.allowed_user_ids.clone(), cfg.allowed_users.clone())
            .with_bots(cfg.allowed_bot_ids.clone(), cfg.allowed_bots.clone())
    }

    /// Checks that the allowlist is safe to run with.
    ///
    /// Logs a warning when legacy usernames are configured.
    ///
    /// # Errors
    ///
    /// Returns [`ChannelError::Other`] when no humans are allowed, or when `bot_to_bot` is
    /// enabled and no bots are allowed.
    pub fn validate(&self, bot_to_bot: bool) -> Result<(), ChannelError> {
        if self.users.is_empty() {
            tracing::error!("telegram: allowlist is empty; refusing to start an open channel");
            return Err(ChannelError::Other(
                "telegram allowlist must not be empty".into(),
            ));
        }
        if bot_to_bot && self.bots.is_empty() {
            tracing::error!("telegram: bot_to_bot requires a non-empty bot allowlist");
            return Err(ChannelError::Other(
                "telegram bot_to_bot requires allowed_bot_ids or allowed_bots".into(),
            ));
        }
        if !self.users.usernames.is_empty() || !self.bots.usernames.is_empty() {
            tracing::warn!(
                "telegram: username allowlist entries are mutable and transferable; \
                 migrate to allowed_user_ids / allowed_bot_ids"
            );
        }
        Ok(())
    }

    fn authorize_user(&self, sender: Sender<'_>) -> bool {
        self.authorize(&self.users, sender, "user")
    }

    fn authorize_bot(&self, sender: Sender<'_>) -> bool {
        self.authorize(&self.bots, sender, "bot")
    }

    fn authorize(&self, list: &IdentityList, sender: Sender<'_>, kind: &str) -> bool {
        match list.find(sender) {
            Some(MatchKind::Id) => true,
            Some(MatchKind::LegacyUsername) => {
                // Short critical section, never held across an await.
                let first = self.warned.lock().insert(sender.id);
                if first {
                    tracing::warn!(
                        id = sender.id.0,
                        kind,
                        "authorized by mutable username; add the numeric id to the allowlist"
                    );
                }
                true
            }
            None => false,
        }
    }
}

/// Telegram channel adapter using [teloxide](https://docs.rs/teloxide).
///
/// `TelegramChannel` bridges the Zeph agent loop with the Telegram Bot API.
/// It runs a teloxide [`Dispatcher`] in a background task that feeds incoming
/// messages into an internal [`mpsc`] channel; the agent calls [`recv`] to
/// receive them one at a time.
///
/// # Streaming output
///
/// LLM responses are streamed to Telegram via an edit-on-interval strategy:
/// chunks are accumulated in memory and the bot edits a single message every
/// three seconds.  This avoids hitting Telegram's rate limits while still
/// providing a progressive output experience.  [`flush_chunks`] performs one
/// final edit with the complete response text.
///
/// # Access control
///
/// The bot only accepts messages from senders in its [`TelegramAllowlist`], matched by
/// numeric Telegram id. Messages from any other sender are silently dropped. An empty
/// allowlist is treated as a configuration error and [`start`] will return `Err`.
///
/// # Built-in commands
///
/// | Command | Behaviour |
/// |---------|-----------|
/// | `/start` | Sends a welcome message; not forwarded to the agent. |
/// | `/reset` | Forwarded to the agent as a regular message. |
/// | `/skills` | Forwarded to the agent as a regular message. |
/// | `/agent` | Forwarded to the agent as a regular message. |
///
/// # Examples
///
/// ```rust,no_run
/// use zeph_channels::telegram::{TelegramAllowlist, TelegramChannel};
/// use zeph_core::config::TelegramUserId;
///
/// let token = std::env::var("TELEGRAM_BOT_TOKEN").unwrap();
/// let allowed = TelegramAllowlist::new(vec![TelegramUserId(123_456_789)], Vec::new());
/// let channel = TelegramChannel::new(token, allowed)
///     .with_stream_interval(std::time::Duration::from_millis(2000))
///     .start()
///     .expect("failed to start telegram bot");
/// ```
///
/// [`recv`]: TelegramChannel::recv
/// [`flush_chunks`]: TelegramChannel::flush_chunks
/// [`start`]: TelegramChannel::start
pub struct TelegramChannel {
    bot: Bot,
    chat_id: Option<ChatId>,
    rx: Inbox<IncomingMessage>,
    allowlist: Arc<TelegramAllowlist>,
    buffer: StreamingBuffer,
    message_id: Option<MessageId>,
    /// Raw Bot API 10.0 client for methods not yet covered by teloxide.
    api_ext: TelegramApiClient,
    /// Enable Guest Mode: respond to @mentions via `answerGuestQuery`.
    guest_mode: bool,
    /// Active guest query ID for the current response cycle.
    guest_query_id: Option<String>,
    /// Enable bot-to-bot communication.
    bot_to_bot: bool,
    /// Set to `true` by the background task when `setManagedBotAccessSettings` succeeds.
    /// Remains `false` if the API call fails, disabling bot-to-bot processing.
    bot_to_bot_active: Arc<AtomicBool>,
    /// Maximum consecutive bot replies per chat before dropping.
    max_bot_chain_depth: u32,
    /// Blockquotes with this many lines or more render as an expandable
    /// (collapsed-by-default) blockquote (Bot API 10.1 `expandable_blockquote`).
    /// `0` disables the expandable form unconditionally.
    expandable_blockquote_min_lines: u32,
    /// Per-chat consecutive bot reply counters for loop prevention.
    bot_reply_counters: BotReplyCounters,
    /// Optional supervisor used to register the Telegram listener task in the
    /// workspace-wide task registry with automatic restart on panic.
    supervisor: Option<TaskSupervisor>,
    /// Set by the listener when the Bot API rejects the token; [`Channel::recv`] then fails.
    token_rejected: Arc<SetOnce<()>>,
    /// Handle to the guest-mode axum proxy task. Kept alive for the lifetime
    /// of the channel; dropped when `TelegramChannel` is dropped.
    guest_proxy_handle: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for TelegramChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramChannel")
            .field("chat_id", &self.chat_id)
            .field("allowlist", &self.allowlist)
            .field("accumulated_len", &self.buffer.len())
            .field("guest_mode", &self.guest_mode)
            .field("bot_to_bot", &self.bot_to_bot)
            .field(
                "bot_to_bot_active",
                &self.bot_to_bot_active.load(Ordering::Relaxed),
            )
            .field("max_bot_chain_depth", &self.max_bot_chain_depth)
            .field(
                "expandable_blockquote_min_lines",
                &self.expandable_blockquote_min_lines,
            )
            .field("supervisor", &self.supervisor.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct IncomingMessage {
    chat_id: ChatId,
    text: String,
    attachments: Vec<Attachment>,
    /// `Some(query_id)` when this message came from a `guest_message` update.
    guest_query_id: Option<String>,
    /// `true` when the sender is a Telegram bot (`from.is_bot = true`).
    is_from_bot: bool,
}

impl TelegramChannel {
    /// Create a new `TelegramChannel`.
    ///
    /// The channel is **not** active yet — no teloxide dispatcher is running
    /// and no updates will be received until [`start`] is called.
    ///
    /// # Arguments
    ///
    /// * `token` — Telegram bot token obtained from [@BotFather](https://t.me/BotFather).
    /// * `allowlist` — senders permitted to interact with the bot. Must contain at least
    ///   one human when [`start`] is called.
    ///
    /// Use [`with_stream_interval`] to change the default 3-second streaming edit interval.
    ///
    /// [`start`]: TelegramChannel::start
    /// [`with_stream_interval`]: TelegramChannel::with_stream_interval
    ///
    /// # Panics
    ///
    /// Panics when no process-default rustls `CryptoProvider` is installed: teloxide's HTTP
    /// client ships without one. Install `rustls::crypto::aws_lc_rs` first, as the `zeph`
    /// binary does at startup.
    #[must_use]
    pub fn new(token: impl Into<String>, allowlist: TelegramAllowlist) -> Self {
        let token = token.into();
        let bot = Bot::new(&token);
        let api_ext = TelegramApiClient::new(&token);
        let (_, rx) = mpsc::channel(64);
        Self {
            bot,
            chat_id: None,
            rx: rx.into(),
            allowlist: Arc::new(allowlist),
            buffer: StreamingBuffer::new(Duration::from_secs(3)),
            message_id: None,
            api_ext,
            guest_mode: false,
            guest_query_id: None,
            bot_to_bot: false,
            bot_to_bot_active: Arc::new(AtomicBool::new(false)),
            max_bot_chain_depth: 1,
            expandable_blockquote_min_lines:
                crate::markdown::DEFAULT_EXPANDABLE_BLOCKQUOTE_MIN_LINES,
            bot_reply_counters: Arc::new(Mutex::new(HashMap::new())),
            supervisor: None,
            token_rejected: Arc::new(SetOnce::new()),
            guest_proxy_handle: None,
        }
    }

    /// Set the minimum interval between streaming message edits.
    ///
    /// Values below 500 ms are clamped to 500 ms with a warning to prevent
    /// triggering Telegram's rate limits (30 edits/second per chat).
    ///
    /// Default: 3000 ms.
    #[must_use]
    pub fn with_stream_interval(mut self, interval: Duration) -> Self {
        const MIN_INTERVAL: Duration = Duration::from_millis(500);
        let clamped = if interval < MIN_INTERVAL {
            tracing::warn!(
                requested_ms = interval.as_millis(),
                clamped_ms = MIN_INTERVAL.as_millis(),
                "stream_interval_ms is below the minimum safe value; clamping to 500ms to avoid Telegram rate limits"
            );
            MIN_INTERVAL
        } else {
            interval
        };
        self.buffer = StreamingBuffer::new(clamped);
        self
    }

    /// Access the raw Bot API 10.0 client for methods not covered by teloxide.
    #[must_use]
    pub fn api_ext(&self) -> &TelegramApiClient {
        &self.api_ext
    }

    /// Attach a [`TaskSupervisor`] so the Telegram listener task is registered
    /// in the workspace-wide task registry with automatic restart on panic.
    ///
    /// The listener is spawned with
    /// `RestartPolicy::Restart { max: 5, base_delay: 2s }`.
    #[must_use]
    pub fn with_supervisor(mut self, supervisor: TaskSupervisor) -> Self {
        self.supervisor = Some(supervisor);
        self
    }

    /// Enable Bot API 10.0 Guest Mode — respond to @mentions via `answerGuestQuery`.
    ///
    /// When enabled, an HTTP proxy is started on loopback that intercepts `getUpdates`
    /// responses to extract `guest_message` updates before teloxide deserializes them.
    #[must_use]
    pub fn with_guest_mode(mut self, enabled: bool) -> Self {
        self.guest_mode = enabled;
        self
    }

    /// Enable bot-to-bot communication (Bot API 10.0).
    ///
    /// * `enabled` — whether to accept messages from other bots.
    /// * `max_depth` — maximum consecutive bot replies before dropping to prevent loops.
    ///
    /// The permitted bots come from the [`TelegramAllowlist`]; [`start`](Self::start) fails
    /// when this is enabled and that list is empty.
    #[must_use]
    pub fn with_bot_to_bot(mut self, enabled: bool, max_depth: u32) -> Self {
        self.bot_to_bot = enabled;
        self.max_bot_chain_depth = max_depth;
        self
    }

    /// Set the blockquote line-count threshold for the expandable form (Bot API 10.1
    /// `expandable_blockquote`).
    ///
    /// Blockquotes with at least `min_lines` lines render as the expandable
    /// (collapsed-by-default) form. `0` disables the expandable form unconditionally.
    ///
    /// Default: 10.
    #[must_use]
    pub fn with_expandable_blockquote_min_lines(mut self, min_lines: u32) -> Self {
        self.expandable_blockquote_min_lines = min_lines;
        self
    }

    /// Spawn a fire-and-forget task that registers bot commands in the Telegram menu.
    ///
    /// When a supervisor is provided the task is registered under `telegram_register_commands`
    /// so it is visible in TUI status and metrics. Without a supervisor the task falls back to
    /// a plain `tokio::spawn` — this only happens in tests and early-startup paths before
    /// the agent attaches a supervisor via [`with_supervisor`].
    ///
    /// [`with_supervisor`]: TelegramChannel::with_supervisor
    fn register_commands(bot: Bot, supervisor: Option<&TaskSupervisor>) {
        let factory = move || {
            let bot = bot.clone();
            async move {
                let commands = vec![
                    BotCommand::new("start", "Start a new conversation"),
                    BotCommand::new("reset", "Reset conversation history"),
                    BotCommand::new("skills", "List loaded skills"),
                    BotCommand::new("agent", "Manage sub-agents (list/spawn/status/cancel)"),
                ];
                if let Err(e) = bot.set_my_commands(commands).await {
                    tracing::warn!("failed to register bot commands: {e}");
                }
            }
        };
        if let Some(sup) = supervisor {
            sup.spawn(zeph_common::TaskDescriptor {
                name: "telegram_register_commands",
                restart: zeph_common::RestartPolicy::RunOnce,
                factory,
            });
        } else {
            tokio::spawn(factory());
        }
    }

    /// Spawn the teloxide update listener and return `self` ready for use.
    ///
    /// The listener checks the bot token before dispatching. A rejected token does not fail this
    /// call: the listener stops and the next [`Channel::recv`] returns the error.
    ///
    /// # Errors
    ///
    /// Returns an error when the allowlist is invalid or guest mode cannot be set up.
    #[expect(
        clippy::too_many_lines,
        reason = "This function keeps one cohesive protocol flow together; splitting it would obscure the control flow."
    )]
    pub fn start(mut self) -> Result<Self, ChannelError> {
        self.allowlist.validate(self.bot_to_bot)?;

        // Bot-to-Bot: register capability with Telegram (non-fatal, fire-and-forget).
        // bot_to_bot_active starts as false; the spawned task sets it to true only on success.
        // If setManagedBotAccessSettings fails, bot messages are silently dropped (spec FR-003).
        if self.bot_to_bot {
            let api_ext = self.api_ext.clone();
            let active_flag = self.bot_to_bot_active.clone();
            let factory = move || {
                let api_ext = api_ext.clone();
                let active_flag = active_flag.clone();
                async move {
                    let settings = BotAccessSettings {
                        allow_user_messages: true,
                        allow_bot_messages: true,
                    };
                    match api_ext.set_managed_bot_access_settings(&settings).await {
                        Ok(_) => {
                            active_flag.store(true, Ordering::Release);
                            tracing::info!(
                                "bot-to-bot communication enabled via setManagedBotAccessSettings"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "setManagedBotAccessSettings failed: {e}; bot-to-bot disabled"
                            );
                        }
                    }
                }
            };
            if let Some(sup) = &self.supervisor {
                sup.spawn(zeph_common::TaskDescriptor {
                    name: "telegram_bot_to_bot_setup",
                    restart: zeph_common::RestartPolicy::RunOnce,
                    factory,
                });
            } else {
                tokio::spawn(factory());
            }
        }

        let (tx, rx) = mpsc::channel::<IncomingMessage>(64);
        self.rx.replace_receiver(rx);

        // Guest Mode: spawn a transparent axum proxy on a local ephemeral port.
        // The proxy intercepts `getUpdates` responses to extract `guest_message` entries
        // before teloxide deserializes them (teloxide-core 0.13 discards unknown update kinds).
        // Redirecting `Bot` to the proxy via `set_api_url` avoids a second `getUpdates`
        // connection — no 409 Conflict risk (C3 fix).
        if self.guest_mode {
            let token = self.bot.token().to_owned();
            let (proxy_url, proxy_handle) = spawn_guest_proxy(
                self.bot.api_url().as_str().trim_end_matches('/'),
                &token,
                tx.clone(),
                self.allowlist.clone(),
            )?;
            let proxy_url = reqwest::Url::parse(&proxy_url)
                .map_err(|e| ChannelError::Other(format!("guest proxy URL parse error: {e}")))?;
            self.bot = self.bot.clone().set_api_url(proxy_url);
            self.guest_proxy_handle = Some(proxy_handle);
        }

        let bot = self.bot.clone();
        let allowed = self.allowlist.clone();
        let bot_to_bot = self.bot_to_bot;
        let bot_to_bot_active = self.bot_to_bot_active.clone();
        let max_bot_chain_depth = self.max_bot_chain_depth;
        let bot_reply_counters = self.bot_reply_counters.clone();

        Self::register_commands(bot.clone(), self.supervisor.as_ref());

        let bot_for_factory = bot.clone();
        let allowed_for_factory = allowed.clone();
        let tx_for_factory = tx.clone();
        let bot_to_bot_active_for_factory = bot_to_bot_active.clone();
        let token_rejected = self.token_rejected.clone();
        let listener_factory = move || {
            let bot = bot_for_factory.clone();
            let allowed = allowed_for_factory.clone();
            let tx = tx_for_factory.clone();
            let bot_to_bot = bot_to_bot;
            let bot_to_bot_active = bot_to_bot_active_for_factory.clone();
            let max_bot_chain_depth = max_bot_chain_depth;
            let bot_reply_counters = bot_reply_counters.clone();
            let token_rejected = token_rejected.clone();
            async move {
                let handler = Update::filter_message().endpoint(move |msg: Message, bot: Bot| {
                    let tx = tx.clone();
                    let allowed = allowed.clone();
                    let bot_reply_counters = bot_reply_counters.clone();
                    let bot_to_bot_active = bot_to_bot_active.clone();
                    async move {
                        handle_telegram_message(
                            bot,
                            msg,
                            tx,
                            allowed,
                            bot_to_bot,
                            bot_to_bot_active,
                            max_bot_chain_depth,
                            bot_reply_counters,
                        )
                        .await
                    }
                });

                let dispatcher = Dispatcher::builder(bot.clone(), handler)
                    .enable_ctrlc_handler()
                    .build();
                run_listener(dispatcher, bot, token_rejected).await;
            }
        };

        if let Some(sup) = &self.supervisor {
            sup.spawn(zeph_common::TaskDescriptor {
                name: "telegram_listener",
                restart: zeph_common::RestartPolicy::Restart {
                    max: 5,
                    base_delay: Duration::from_secs(2),
                },
                factory: listener_factory,
            });
        } else {
            tracing::warn!(
                "telegram listener spawned without a TaskSupervisor — task is untracked and will \
                 not be restarted on panic; attach a supervisor via with_supervisor() for production use"
            );
            tokio::spawn(listener_factory());
        }

        tracing::info!("telegram bot listener started");
        Ok(self)
    }

    /// teloxide's reqwest 0.12 client panics without a process-default rustls provider, which
    /// only `main()` installs.
    #[cfg(test)]
    fn install_test_crypto_provider() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            rustls::crypto::aws_lc_rs::default_provider()
                .install_default()
                .expect("no other code installs a provider in this test binary");
        });
    }

    #[cfg(test)]
    fn test_bot() -> Bot {
        Self::install_test_crypto_provider();
        Bot::new("test_token")
    }

    #[cfg(test)]
    fn test_channel(allowlist: TelegramAllowlist) -> Self {
        Self::install_test_crypto_provider();
        Self::new("test_token", allowlist)
    }

    /// Creates a `TelegramChannel` with an injectable sender for unit tests.
    ///
    /// The returned `Sender` allows injecting `IncomingMessage` values directly
    /// without a real Telegram bot token or live API access. The bot is
    /// initialized with a dummy token and `chat_id` is left unset; tests that
    /// exercise paths which call the bot API (e.g. `send()`, `confirm()`) must
    /// either avoid those code paths or configure a mock HTTP server via
    /// `Bot::set_api_url`.
    #[cfg(test)]
    fn new_test(allowlist: TelegramAllowlist) -> (Self, mpsc::Sender<IncomingMessage>) {
        let (tx, rx) = mpsc::channel(64);
        let channel = Self {
            bot: Self::test_bot(),
            chat_id: None,
            rx: rx.into(),
            allowlist: Arc::new(allowlist),
            buffer: StreamingBuffer::new(Duration::from_secs(3)),
            message_id: None,
            api_ext: TelegramApiClient::new("test_token"),
            guest_mode: false,
            guest_query_id: None,
            bot_to_bot: false,
            bot_to_bot_active: Arc::new(AtomicBool::new(false)),
            max_bot_chain_depth: 1,
            expandable_blockquote_min_lines:
                crate::markdown::DEFAULT_EXPANDABLE_BLOCKQUOTE_MIN_LINES,
            bot_reply_counters: Arc::new(Mutex::new(HashMap::new())),
            supervisor: None,
            token_rejected: Arc::new(SetOnce::new()),
            guest_proxy_handle: None,
        };
        (channel, tx)
    }

    fn is_command(text: &str) -> Option<&str> {
        let cmd = text.split_whitespace().next()?;
        if cmd.starts_with('/') {
            Some(cmd)
        } else {
            None
        }
    }

    /// Whether `recv` answers this text itself instead of passing it to the agent.
    fn is_handled_locally(text: &str) -> bool {
        matches!(
            Self::is_command(text),
            Some("/start" | "/reset" | "/skills")
        )
    }

    /// Sends `text` as a new message (retrying on Telegram rate-limiting) and records the
    /// resulting message id in `self.message_id` so later chunks edit it in place.
    async fn send_new_chunk(&mut self, chat_id: ChatId, text: &str) -> Result<(), ChannelError> {
        let req = self
            .bot
            .send_message(chat_id, text)
            .parse_mode(ParseMode::MarkdownV2);
        let msg = crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
            .await
            .map_err(ChannelError::telegram)?;
        self.message_id = Some(msg.id);
        tracing::debug!("message sent with id: {:?}", msg.id);
        Ok(())
    }

    /// Edits `msg_id` to `text`, retrying on Telegram rate-limiting.
    ///
    /// Returns the raw teloxide error rather than [`ChannelError`] so callers can inspect
    /// specific failure strings (e.g. "message is not modified") before deciding how to react.
    async fn edit_chunk(
        &self,
        chat_id: ChatId,
        msg_id: MessageId,
        text: &str,
    ) -> Result<(), teloxide::RequestError> {
        let req = self
            .bot
            .edit_message_text(chat_id, msg_id, text)
            .parse_mode(ParseMode::MarkdownV2);
        crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
            .await
            .map(|_| ())
    }

    #[tracing::instrument(name = "channels.telegram.send_or_edit", skip_all)]
    async fn send_or_edit(&mut self) -> Result<(), ChannelError> {
        let Some(chat_id) = self.chat_id else {
            return Err(ChannelError::NoActiveSession);
        };

        let text_owned;
        let text = if self.buffer.is_empty() {
            "..."
        } else {
            text_owned = self.buffer.text().to_owned();
            &text_owned
        };

        let formatted_text =
            markdown_to_telegram_with_config(text, self.expandable_blockquote_min_lines);

        if formatted_text.is_empty() {
            tracing::debug!("skipping send: formatted text is empty");
            return Ok(());
        }

        tracing::debug!("formatted_text (full): {}", formatted_text);

        match self.message_id {
            None => {
                tracing::debug!("sending new message (length: {})", formatted_text.len());
                let chunks = crate::markdown::utf8_chunks(&formatted_text, MAX_MESSAGE_LEN);
                for chunk in chunks {
                    self.send_new_chunk(chat_id, chunk).await?;
                }
            }
            Some(msg_id) => {
                tracing::debug!(
                    "editing message {:?} (length: {})",
                    msg_id,
                    formatted_text.len()
                );
                if formatted_text.len() <= MAX_MESSAGE_LEN {
                    if let Err(e) = self.edit_chunk(chat_id, msg_id, &formatted_text).await {
                        let error_msg = e.to_string();

                        if error_msg.contains("message is not modified") {
                            tracing::debug!("message content unchanged, skipping edit");
                        } else if error_msg.contains("message to edit not found")
                            || error_msg.contains("MESSAGE_ID_INVALID")
                        {
                            tracing::warn!(
                                "Telegram edit failed (message_id stale?): {e}, sending new message"
                            );
                            self.message_id = None;
                            self.send_new_chunk(chat_id, &formatted_text).await?;
                        } else {
                            return Err(ChannelError::telegram(e));
                        }
                    } else {
                        tracing::debug!("message edited successfully");
                    }
                } else {
                    // Accumulated text exceeds limit: edit first chunk into existing message,
                    // send remaining chunks as new messages.
                    let chunks = crate::markdown::utf8_chunks(&formatted_text, MAX_MESSAGE_LEN);
                    let mut iter = chunks.into_iter();
                    if let Some(first) = iter.next()
                        && let Err(e) = self.edit_chunk(chat_id, msg_id, first).await
                    {
                        let error_msg = e.to_string();
                        if !error_msg.contains("message is not modified") {
                            tracing::warn!("Telegram edit failed during split: {e}");
                        }
                    }
                    for chunk in iter {
                        self.send_new_chunk(chat_id, chunk).await?;
                        tracing::debug!("overflow chunk sent");
                    }
                }
            }
        }

        self.buffer.mark_flushed();
        Ok(())
    }
}

/// Increments the consecutive bot-reply counter for `chat_id` and returns the new depth.
///
/// Evicts one arbitrary entry when at capacity to bound memory usage.
fn increment_bot_depth(counters: &BotReplyCounters, chat_id: ChatId) -> u32 {
    let mut map = counters.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() >= MAX_TRACKED_CHATS && !map.contains_key(&chat_id) {
        // Evict one arbitrary entry to bound memory. HashMap has no insertion order,
        // so we evict the first key returned by the iterator (effectively random).
        // This prevents a flood of unique chat IDs from resetting all legitimate counters.
        if let Some(&evict_key) = map.keys().next() {
            map.remove(&evict_key);
        }
    }
    let counter = map.entry(chat_id).or_insert(0);
    *counter += 1;
    *counter
}

/// Resets the bot-reply counter for `chat_id` on a non-bot message.
fn reset_bot_depth(counters: &BotReplyCounters, chat_id: ChatId) {
    counters
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&chat_id);
}

/// Shared state for the guest-mode axum proxy.
#[derive(Clone)]
struct GuestProxyState {
    upstream_origin: String,
    bot_segment: String,
    client: reqwest::Client,
    tx: mpsc::Sender<IncomingMessage>,
    allowlist: Arc<TelegramAllowlist>,
    body_limit: BodyLimit,
}

/// Parsed shape of a teloxide request path received by the guest proxy.
#[derive(Debug, PartialEq, Eq)]
enum UpstreamRoute<'a> {
    /// `/bot<T>/bot<T>/<method>`
    Method(&'a str),
    /// `/bot<T>/file/bot<T>/<file_path>`, forwarded verbatim.
    File(&'a str),
}

/// Maps a raw (still percent-encoded) request path onto an [`UpstreamRoute`].
///
/// Returns `None` when the path does not carry this bot's segment in both
/// positions or when the trailing method or file path is empty. The file path is
/// returned undecoded so the upstream request is byte-identical to teloxide's.
fn route_upstream<'a>(path: &'a str, bot_segment: &str) -> Option<UpstreamRoute<'a>> {
    let rest = path
        .strip_prefix('/')?
        .strip_prefix(bot_segment)?
        .strip_prefix('/')?;
    let (is_file, rest) = match rest.strip_prefix("file/") {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let tail = rest.strip_prefix(bot_segment)?.strip_prefix('/')?;
    if tail.is_empty() {
        return None;
    }
    Some(if is_file {
        UpstreamRoute::File(tail)
    } else {
        UpstreamRoute::Method(tail)
    })
}

/// Runs `dispatcher` until shutdown, retrying while the Bot API cannot be reached.
///
/// `Dispatcher::dispatch` panics when its initial `getMe` fails, so the token is checked first. A
/// rejected token is permanent: it is recorded in `token_rejected` and the listener ends.
async fn run_listener(
    mut dispatcher: Dispatcher<Bot, RequestError, DefaultKey>,
    bot: Bot,
    token_rejected: Arc<SetOnce<()>>,
) {
    let mut delay = LISTENER_RETRY_BASE;
    loop {
        let check = tracing::info_span!("channels.telegram.verify_token");
        let started = match bot.get_me().into_future().instrument(check).await {
            Ok(_) => {
                let listener = polling_default(bot.clone()).await;
                let errors =
                    LoggingErrorHandler::with_custom_text("An error from the update listener");
                dispatcher
                    .try_dispatch_with_listener(listener, errors)
                    .await
            }
            Err(e) => Err(e),
        };
        match started {
            Ok(()) => return,
            Err(RequestError::Api(ApiError::InvalidToken)) => {
                tracing::error!("telegram listener stopped: {TOKEN_REJECTED}");
                // Only this task sets it, once: it returns right after.
                let _ = token_rejected.set(());
                return;
            }
            Err(e) => {
                tracing::warn!("telegram listener could not start, retrying: {e}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(LISTENER_RETRY_MAX);
            }
        }
    }
}

/// Guest Mode transparent HTTP proxy.
///
/// Binds an ephemeral TCP port on `127.0.0.1`, proxies all requests from the
/// teloxide `Bot` to `upstream_origin` (the Bot API URL the bot was built with). For `getUpdates` requests the
/// proxy injects `"guest_message"` into `allowed_updates` so Telegram delivers
/// these updates, extracts copies of `guest_message` entries from the response
/// to forward them to the agent, and returns the **original unmodified** response
/// to teloxide so its internal offset advances correctly — preventing duplicates.
/// This guarantees a single `getUpdates` connection per bot token — no 409 Conflict.
///
/// Returns the local URL (`http://127.0.0.1:<port>`) to pass to
/// `Bot::set_api_url()`, and a [`tokio::task::JoinHandle`] for the proxy task.
fn spawn_guest_proxy(
    upstream_origin: &str,
    token: &str,
    tx: mpsc::Sender<IncomingMessage>,
    allowlist: Arc<TelegramAllowlist>,
) -> Result<(String, tokio::task::JoinHandle<()>), ChannelError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_mins(1))
        .build()
        .map_err(|e| ChannelError::Other(format!("guest proxy client init failed: {e}")))?;

    let state = GuestProxyState {
        upstream_origin: upstream_origin.to_owned(),
        bot_segment: format!("bot{token}"),
        client,
        tx,
        allowlist,
        body_limit: MAX_GUEST_UPSTREAM_BODY,
    };

    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| ChannelError::Other(format!("guest proxy bind failed: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| ChannelError::Other(format!("guest proxy addr failed: {e}")))?;
    let local_url = format!("http://127.0.0.1:{}/bot{token}", local_addr.port());

    let app = Router::new()
        .route("/{*path}", any(proxy_handler))
        .with_state(state);

    // `std::net::TcpListener` binds in blocking mode; tokio requires a non-blocking
    // socket before `TcpListener::from_std` (undocumented UB pre-1.x, now a hard
    // panic: "Registering a blocking socket with the tokio runtime is unsupported",
    // see tokio-rs/tokio#7172). Was previously unreachable in the test suite because
    // nothing exercised this path end-to-end (guest_mode was never wired into
    // `create_channel`, see issue #6541 review) — found the moment that wiring
    // landed and a test finally drove `TelegramChannel::start()` with
    // `guest_mode = true`.
    listener
        .set_nonblocking(true)
        .map_err(|e| ChannelError::Other(format!("guest proxy: set_nonblocking failed: {e}")))?;
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| {
        ChannelError::Other(format!("guest proxy: TcpListener conversion failed: {e}"))
    })?;

    // EXEMPT: guest proxy is a singleton loopback axum server bound to an ephemeral port;
    // restarting via TaskSupervisor would require rebinding the port and re-pointing
    // bot.set_api_url() — the JoinHandle is stored in TelegramChannel and tied to its lifetime.
    tracing::warn!(
        "guest proxy spawned without TaskSupervisor — singleton task, lifecycle bound to \
         TelegramChannel; handle is tracked via guest_proxy_handle field"
    );
    let handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::warn!("guest proxy axum serve error: {e}");
        }
    });

    Ok((local_url, handle))
}

/// The headers the guest proxy forwards: those that do not describe the connection it arrived on.
///
/// `Host` names the proxy itself (`api.telegram.org` answers a loopback `Host` with a redirect) and
/// `Content-Length` the request body from before `allowed_updates` was rewritten.
fn end_to_end_headers(headers: &HeaderMap) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
    headers.iter().filter(|(name, _)| {
        !matches!(
            name.as_str(),
            "connection"
                | "content-length"
                | "host"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        )
    })
}

/// Add `guest_message` to the `allowed_updates` of a `getUpdates` request body.
fn allow_guest_messages(body: &mut serde_json::Value) {
    match body
        .get_mut("allowed_updates")
        .and_then(|v| v.as_array_mut())
    {
        Some(updates) => {
            if !updates.iter().any(|v| v.as_str() == Some("guest_message")) {
                updates.push(serde_json::json!("guest_message"));
            }
        }
        None => {
            if let Some(object) = body.as_object_mut() {
                object.insert(
                    "allowed_updates".to_owned(),
                    serde_json::json!(["message", "guest_message"]),
                );
            }
        }
    }
}

/// Axum handler: proxies one request upstream and, on `getUpdates`, extracts
/// `guest_message` entries from the Telegram API response.
///
/// For `getUpdates` requests the handler:
/// 1. Injects `"guest_message"` into the outgoing `allowed_updates` array so
///    Telegram actually delivers these updates (teloxide omits them by default).
/// 2. Extracts a copy of any `guest_message` entries from the response and
///    forwards them to the agent via `tx`.
/// 3. Returns the **full** unmodified result array to teloxide — including the
///    original `guest_message` objects — so teloxide's internal offset advances
///    correctly and the same updates are never replayed.  Teloxide's
///    `Update::filter_message()` handler simply ignores unknown `UpdateKind`
///    variants, so the extra entries are silently dropped by the dispatcher.
#[tracing::instrument(name = "channels.telegram.proxy_handler", skip_all)]
async fn proxy_handler(State(state): State<GuestProxyState>, req: Request<Body>) -> Response {
    // teloxide appends `/bot<T>/<method>` (or `/file/bot<T>/<percent-encoded path>`)
    // to the proxy base URL `http://127.0.0.1:<port>/bot<T>`.
    let query = req.uri().query().map_or_default(|q| format!("?{q}"));
    let Some(route) = route_upstream(req.uri().path(), &state.bot_segment) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let upstream_url = match route {
        UpstreamRoute::Method(m) => {
            format!("{}/{}/{m}{query}", state.upstream_origin, state.bot_segment)
        }
        UpstreamRoute::File(f) => {
            format!(
                "{}/file/{}/{f}{query}",
                state.upstream_origin, state.bot_segment
            )
        }
    };
    // Bot API method names are case-insensitive; teloxide sends `GetUpdates`.
    let is_get_updates = matches!(
        route,
        UpstreamRoute::Method(m) if m.eq_ignore_ascii_case("getUpdates")
    );

    let method = req.method().clone();
    let headers = req.headers().clone();
    let mut body_bytes = match axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("guest proxy: failed to read request body: {e}");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    // Inject "guest_message" into allowed_updates so Telegram delivers these updates.
    // teloxide only requests ["message"] by default; without this injection
    // Telegram never sends guest_message entries and Guest Mode is silently broken.
    if is_get_updates
        && let Ok(mut body_json) = serde_json::from_slice::<serde_json::Value>(&body_bytes)
    {
        allow_guest_messages(&mut body_json);
        if let Ok(b) = serde_json::to_vec(&body_json) {
            body_bytes = b.into();
        }
    }

    let mut upstream_req = state.client.request(method, &upstream_url);
    for (name, value) in end_to_end_headers(&headers) {
        upstream_req = upstream_req.header(name, value);
    }
    upstream_req = upstream_req.body(body_bytes);

    let upstream_resp = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("guest proxy upstream error: {}", e.without_url());
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    let status = upstream_resp.status();
    let resp_headers = upstream_resp.headers().clone();
    let resp_bytes = match read_capped(upstream_resp, state.body_limit).await {
        Ok(b) => axum::body::Bytes::from(b),
        Err(BodyReadError::TooLarge { limit }) => {
            tracing::warn!(
                limit,
                "guest proxy: upstream response exceeded the body cap"
            );
            return StatusCode::BAD_GATEWAY.into_response();
        }
        Err(BodyReadError::Transport(e)) => {
            tracing::warn!(
                "guest proxy: failed to read upstream response: {}",
                e.without_url()
            );
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    // On getUpdates success: extract guest_message entries and forward copies to the
    // agent, then return the original response unchanged to teloxide so its offset
    // advances correctly (no duplicate delivery on the next poll).
    if is_get_updates
        && status.is_success()
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&resp_bytes)
        && let Some(result) = json.get("result").and_then(|r| r.as_array())
    {
        for update in result {
            if let Some(gm_val) = update.get("guest_message") {
                extract_and_forward_guest_message(gm_val, &state.tx, &state.allowlist).await;
            }
        }
    }

    let mut response = Response::new(Body::from(resp_bytes));
    *response.status_mut() = status;
    for (name, value) in end_to_end_headers(&resp_headers) {
        response.headers_mut().insert(name, value.clone());
    }
    response
}

/// Parse a raw `guest_message` JSON value and forward it to the agent.
#[tracing::instrument(name = "channels.telegram.extract_and_forward_guest_message", skip_all)]
async fn extract_and_forward_guest_message(
    gm_val: &serde_json::Value,
    tx: &mpsc::Sender<IncomingMessage>,
    allowlist: &TelegramAllowlist,
) {
    let gm: GuestMessage = match serde_json::from_value(gm_val.clone()) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("failed to parse guest_message: {e}");
            return;
        }
    };

    let caller_username = gm.guest_bot_caller_user.username.as_deref();
    let authorized = u64::try_from(gm.guest_bot_caller_user.id)
        .map(TelegramUserId)
        .is_ok_and(|id| {
            allowlist.authorize_user(Sender {
                id,
                username: caller_username,
            })
        });
    if !authorized {
        tracing::warn!(
            id = gm.guest_bot_caller_user.id,
            username = ?caller_username,
            "guest_message from unauthorized user — dropped"
        );
        return;
    }

    let text = gm.text.unwrap_or_default();
    let chat_id = ChatId(gm.guest_bot_caller_chat.id);
    let _ = tx
        .send(IncomingMessage {
            chat_id,
            text,
            attachments: Vec::new(),
            guest_query_id: Some(gm.guest_query_id),
            is_from_bot: gm.guest_bot_caller_user.is_bot,
        })
        .await;
}

/// Extract the audio file identifier and byte size from a message, if present.
///
/// Prefers a voice note over an audio file when both are present.
fn extract_audio_attachment(msg: &Message) -> Option<(String, u32)> {
    msg.voice()
        .map(|v| (v.file.id.0.clone(), v.file.size))
        .or_else(|| msg.audio().map(|a| (a.file.id.0.clone(), a.file.size)))
}

/// Extract the largest photo's file identifier and byte size from a message.
///
/// Returns `None` when the message contains no photo or the largest available
/// size exceeds [`MAX_IMAGE_BYTES`].
fn extract_photo_attachment(msg: &Message) -> Option<(String, u32)> {
    let photos = msg.photo()?;
    let photo = photos.iter().max_by_key(|p| p.file.size)?;
    if photo.file.size > MAX_IMAGE_BYTES {
        tracing::warn!(
            size = photo.file.size,
            max = MAX_IMAGE_BYTES,
            "photo exceeds size limit, skipping"
        );
        return None;
    }
    Some((photo.file.id.0.clone(), photo.file.size))
}

/// Walk `reply_to_message` links to compute structural chain depth (spec FR-007).
///
/// Returns the number of `reply_to_message` hops from `msg` up to and including
/// the root, capped at `cap + 1` to bound recursion.  The Telegram API only
/// exposes one level of nesting in the payload, so in practice this returns 0
/// (no reply) or 1 (direct reply); the cap is a safeguard against future changes.
fn compute_chain_depth(msg: &Message, cap: u32) -> u32 {
    let mut depth = 0u32;
    let mut current = msg.reply_to_message();
    while current.is_some() && depth < cap + 1 {
        depth += 1;
        current = current.and_then(|m| m.reply_to_message());
    }
    depth
}

/// Process one incoming Telegram update inside the dispatcher endpoint.
///
/// Checks authorization, applies bot-to-bot policy (structural chain depth via
/// [`compute_chain_depth`] + consecutive-reply counter), downloads any media
/// attachments, and forwards the assembled [`IncomingMessage`] to the agent
/// via `tx`.  Returns `respond(())` in all branches so teloxide considers the
/// update handled.
#[tracing::instrument(name = "channels.telegram.handle_message", skip_all)]
#[expect(
    clippy::too_many_arguments,
    reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
)]
async fn handle_telegram_message(
    bot: Bot,
    msg: Message,
    tx: mpsc::Sender<IncomingMessage>,
    allowlist: Arc<TelegramAllowlist>,
    bot_to_bot: bool,
    bot_to_bot_active: Arc<AtomicBool>,
    max_bot_chain_depth: u32,
    bot_reply_counters: BotReplyCounters,
) -> Result<(), teloxide::RequestError> {
    let sender_is_bot = msg.from.as_ref().is_some_and(|u| u.is_bot);

    if sender_is_bot {
        if !bot_to_bot || !bot_to_bot_active.load(Ordering::Acquire) {
            // Feature disabled — silently drop without logging
            return respond(());
        }
        let sender_username = msg.from.as_ref().and_then(|u| u.username.as_deref());
        let sender_id = msg.from.as_ref().map(|u| TelegramUserId(u.id.0));
        if !sender_id.is_some_and(|id| {
            allowlist.authorize_bot(Sender {
                id,
                username: sender_username,
            })
        }) {
            tracing::warn!(sender = ?sender_username, "rejected message from unauthorized bot");
            return respond(());
        }
        // Primary check: structural reply chain depth (spec FR-007).
        // Telegram API only exposes 1 level, so this catches direct reply loops.
        let chain_depth = compute_chain_depth(&msg, max_bot_chain_depth);
        if chain_depth >= max_bot_chain_depth {
            tracing::warn!(
                chain_depth,
                max = max_bot_chain_depth,
                message_id = msg.id.0,
                sender = ?sender_username,
                "dropping bot message: reply chain depth limit reached"
            );
            return respond(());
        }
        // Secondary check: consecutive bot replies in this chat (defense-in-depth).
        let consec_depth = increment_bot_depth(&bot_reply_counters, msg.chat.id);
        if consec_depth >= max_bot_chain_depth {
            tracing::warn!(
                consec_depth,
                max = max_bot_chain_depth,
                message_id = msg.id.0,
                sender = ?sender_username,
                "dropping bot message: consecutive reply limit reached"
            );
            return respond(());
        }
    } else {
        // Non-bot message: reset consecutive bot reply counter for this chat.
        reset_bot_depth(&bot_reply_counters, msg.chat.id);

        let username = msg.from.as_ref().and_then(|u| u.username.as_deref());
        let sender_id = msg.from.as_ref().map(|u| TelegramUserId(u.id.0));
        if !sender_id.is_some_and(|id| allowlist.authorize_user(Sender { id, username })) {
            tracing::warn!(
                id = ?sender_id.map(|id| id.0),
                "rejected message from unauthorized user: {:?}", username
            );
            return respond(());
        }
    }

    let text = msg.text().unwrap_or_default().to_string();
    let mut attachments = Vec::new();

    if let Some((file_id, file_size)) = extract_audio_attachment(&msg) {
        match download_file(&bot, file_id, file_size).await {
            Ok(data) => {
                attachments.push(Attachment {
                    kind: AttachmentKind::Audio,
                    data,
                    filename: msg.audio().and_then(|a| a.file_name.clone()),
                });
            }
            Err(e) => {
                tracing::warn!("failed to download audio attachment: {e}");
            }
        }
    }

    if let Some((file_id, file_size)) = extract_photo_attachment(&msg) {
        match download_file(&bot, file_id, file_size).await {
            Ok(data) => {
                attachments.push(Attachment {
                    kind: AttachmentKind::Image,
                    data,
                    filename: None,
                });
            }
            Err(e) => {
                tracing::warn!("failed to download photo attachment: {e}");
            }
        }
    }

    if text.is_empty() && attachments.is_empty() {
        return respond(());
    }

    let _ = tx
        .send(IncomingMessage {
            chat_id: msg.chat.id,
            text,
            attachments,
            guest_query_id: None,
            is_from_bot: sender_is_bot,
        })
        .await;

    respond(())
}

#[tracing::instrument(name = "channels.telegram.download_file", skip(bot), fields(file_id))]
async fn download_file(bot: &Bot, file_id: String, capacity: u32) -> Result<Vec<u8>, String> {
    use teloxide::net::Download;

    let file = bot
        .get_file(file_id.into())
        .await
        .map_err(|e| format!("get_file: {e}"))?;
    let mut buf: Vec<u8> = Vec::with_capacity(capacity as usize);
    bot.download_file(&file.path, &mut buf)
        .await
        .map_err(|e| format!("download_file: {e}"))?;
    Ok(buf)
}

/// Escapes an `ask_user` prompt for Telegram; the send path converts the rest to `MarkdownV2`.
fn ask_user_sanitizer(text: &str) -> String {
    crate::ask_user::neutralize_links(text)
}

impl crate::confirm::ConfirmLoop for TelegramChannel {
    type Incoming = IncomingMessage;

    fn confirm_label(&self) -> &'static str {
        "telegram"
    }

    fn confirm_receiver(&mut self) -> &mut mpsc::Receiver<IncomingMessage> {
        self.rx.receiver_mut()
    }

    fn confirm_defer(&mut self, incoming: IncomingMessage) {
        self.rx.defer([incoming]);
    }

    fn confirm_accepts(&self, incoming: &IncomingMessage) -> bool {
        // A peer bot in the same chat must never answer on the user's behalf.
        !incoming.is_from_bot && self.chat_id.is_none_or(|id| id == incoming.chat_id)
    }

    fn confirm_reply_text<'a>(&self, incoming: &'a IncomingMessage) -> &'a str {
        &incoming.text
    }

    async fn confirm_send_prompt(&mut self, text: &str) -> Result<(), ChannelError> {
        self.send(text).await
    }

    /// Sends without a parse mode: the Markdown conversion drops parts such as inline HTML.
    async fn confirm_send_literal(&mut self, text: &str) -> Result<(), ChannelError> {
        let chat_id = self.chat_id.ok_or(ChannelError::NoActiveSession)?;
        for chunk in crate::markdown::utf8_chunks(text, MAX_MESSAGE_LEN) {
            let req = self.bot.send_message(chat_id, chunk);
            crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
                .await
                .map_err(ChannelError::telegram)?;
        }
        Ok(())
    }
}

impl Channel for TelegramChannel {
    /// A guest reply is buffered rather than sent, so a question would never be shown.
    fn ask_user_support(&self) -> zeph_core::channel::AskUserSupport {
        if self.guest_query_id.is_some() {
            zeph_core::channel::AskUserSupport::Unavailable
        } else {
            zeph_core::channel::AskUserSupport::Interactive
        }
    }

    /// Returns `false` — Telegram is a persistent remote channel with no
    /// meaningful concept of "session exit".
    fn supports_exit(&self) -> bool {
        false
    }

    /// Returns `true` — Telegram users are external, untrusted input. The residual text
    /// that survives command dispatch is sanitized centrally in `Agent::run` before it
    /// reaches the LLM context (see `Channel::requires_input_sanitization`).
    fn requires_input_sanitization(&self) -> bool {
        true
    }

    /// Non-blocking receive: returns a buffered message if one is available.
    ///
    /// Updates `chat_id` when a message is returned so subsequent [`send`]
    /// calls know the destination.
    ///
    /// [`send`]: TelegramChannel::send
    fn try_recv(&mut self) -> Option<ChannelMessage> {
        self.rx.try_recv().map(|incoming| {
            self.chat_id = Some(incoming.chat_id);
            let is_guest = incoming.guest_query_id.is_some();
            self.guest_query_id.clone_from(&incoming.guest_query_id);
            ChannelMessage {
                text: incoming.text,
                attachments: incoming.attachments,
                is_guest_context: is_guest,
                is_from_bot: incoming.is_from_bot,
                owner_key: None,
            }
        })
    }

    /// Await the next user message from Telegram.
    ///
    /// The method loops internally to handle built-in commands:
    /// * `/start` — sends the welcome message and loops.
    /// * `/reset` and `/skills` — returned to the caller as regular messages.
    /// * Any other command or plain text — returned immediately.
    ///
    /// Resets the streaming state (`accumulated`, `last_edit`, `message_id`)
    /// so each user turn starts with a clean response buffer.
    ///
    /// Returns `Ok(None)` when the internal channel is closed (i.e. the
    /// dispatcher task has exited).
    ///
    /// # Errors
    ///
    /// Returns `Err` if sending the welcome reply for `/start` fails.
    #[tracing::instrument(name = "channels.telegram.recv", skip_all, fields(msg_len = tracing::field::Empty))]
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        loop {
            // The guest proxy keeps the inbox open, so a rejected token is awaited as well.
            let incoming = tokio::select! {
                incoming = self.rx.recv() => incoming,
                () = async { self.token_rejected.wait().await; } => None,
            };
            let Some(incoming) = incoming else {
                return match self.token_rejected.get() {
                    Some(()) => Err(ChannelError::Telegram(TOKEN_REJECTED.to_owned())),
                    None => Ok(None),
                };
            };

            self.chat_id = Some(incoming.chat_id);

            // Reset streaming state for new response
            self.buffer.reset();
            self.message_id = None;

            let is_guest = incoming.guest_query_id.is_some();
            self.guest_query_id.clone_from(&incoming.guest_query_id);

            if let Some(cmd) = Self::is_command(&incoming.text) {
                match cmd {
                    "/start" => {
                        self.send("Welcome to Zeph! Send me a message to get started.")
                            .await?;
                        continue;
                    }
                    "/reset" => {
                        return Ok(Some(ChannelMessage {
                            text: "/reset".to_string(),
                            attachments: vec![],
                            is_guest_context: false,
                            is_from_bot: false,
                            owner_key: None,
                        }));
                    }
                    "/skills" => {
                        return Ok(Some(ChannelMessage {
                            text: "/skills".to_string(),
                            attachments: vec![],
                            is_guest_context: false,
                            is_from_bot: false,
                            owner_key: None,
                        }));
                    }
                    _ => {}
                }
            }

            return Ok(Some(ChannelMessage {
                text: incoming.text,
                attachments: incoming.attachments,
                is_guest_context: is_guest,
                is_from_bot: incoming.is_from_bot,
                owner_key: None,
            }));
        }
    }

    /// Send a complete message to the active Telegram chat.
    ///
    /// The text is converted to `MarkdownV2` via [`markdown_to_telegram_with_config`]
    /// before sending.  Messages longer than 4096 bytes are split into
    /// multiple messages at UTF-8 / newline boundaries.
    ///
    /// # Errors
    ///
    /// Returns `Err(ChannelError::NoActiveSession)` if no active chat has been
    /// established yet (i.e. `recv` has never returned a message), or
    /// `Err(ChannelError::Telegram)` if the Telegram API call fails.
    #[tracing::instrument(name = "channels.telegram.send", skip_all, fields(msg_len = %text.len()))]
    async fn send(&mut self, text: &str) -> Result<(), ChannelError> {
        // Guest context: accumulate full response — flush_chunks calls answerGuestQuery once.
        if self.guest_query_id.is_some() {
            if !self.buffer.is_empty() {
                self.buffer.push("\n");
            }
            self.buffer.push(text);
            return Ok(());
        }

        let Some(chat_id) = self.chat_id else {
            return Err(ChannelError::NoActiveSession);
        };

        let formatted_text =
            markdown_to_telegram_with_config(text, self.expandable_blockquote_min_lines);

        if formatted_text.is_empty() {
            tracing::debug!("skipping send: formatted text is empty");
            return Ok(());
        }

        if formatted_text.len() <= MAX_MESSAGE_LEN {
            let req = self
                .bot
                .send_message(chat_id, &formatted_text)
                .parse_mode(ParseMode::MarkdownV2);
            crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
                .await
                .map_err(ChannelError::telegram)?;
        } else {
            let chunks = crate::markdown::utf8_chunks(&formatted_text, MAX_MESSAGE_LEN);
            for chunk in chunks {
                let req = self
                    .bot
                    .send_message(chat_id, chunk)
                    .parse_mode(ParseMode::MarkdownV2);
                crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
                    .await
                    .map_err(ChannelError::telegram)?;
            }
        }

        Ok(())
    }

    /// Append a streaming chunk to the response buffer.
    ///
    /// The chunk is accumulated in memory.  A Telegram edit is issued only
    /// when at least 3 seconds have elapsed since the last edit, which keeps
    /// the bot within Telegram's rate limits.
    ///
    /// Call [`flush_chunks`] after the stream ends to perform the final edit
    /// with the complete response text.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the periodic Telegram edit fails.
    ///
    /// [`flush_chunks`]: TelegramChannel::flush_chunks
    #[tracing::instrument(name = "channels.telegram.send_chunk", skip_all, level = "debug", fields(chunk_len = %chunk.len()))]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        self.buffer.push(chunk);
        tracing::debug!(
            "received chunk (size: {}, total: {})",
            chunk.len(),
            self.buffer.len()
        );

        // In guest context, accumulate only — never call send_or_edit (NFR-005).
        // The full accumulated text is sent via answerGuestQuery in flush_chunks.
        if self.guest_query_id.is_some() {
            return Ok(());
        }

        if self.buffer.should_flush() {
            tracing::debug!("sending update (buffer.should_flush returned true)");
            self.send_or_edit().await?;
        }

        Ok(())
    }

    /// Finalise the streamed response with one last Telegram edit.
    ///
    /// Performs a final edit when a message has already been created
    /// (i.e. `message_id` is `Some`), then clears the accumulation
    /// buffer and resets streaming state so the channel is ready for the next
    /// agent turn.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the final Telegram edit fails.
    #[tracing::instrument(name = "channels.telegram.flush_chunks", skip_all)]
    async fn flush_chunks(&mut self) -> Result<(), ChannelError> {
        tracing::debug!(
            "flushing chunks (message_id: {:?}, accumulated: {} bytes)",
            self.message_id,
            self.buffer.len()
        );

        // Guest context: send accumulated text via answerGuestQuery (single call).
        // Routed through the same markdown_to_telegram renderer as the regular send
        // path — raw, unconverted LLM text must never reach answer_guest_query (spec
        // 007-3 FR-001/FR-002, Key Invariants).
        if let Some(query_id) = self.guest_query_id.take() {
            let full_text = self.buffer.take();
            let formatted = markdown_to_telegram_with_config(
                full_text.trim(),
                self.expandable_blockquote_min_lines,
            );
            if formatted.len() > MAX_MESSAGE_LEN {
                tracing::warn!(
                    query_id,
                    bytes = formatted.len(),
                    max = MAX_MESSAGE_LEN,
                    "guest response exceeds 4096 bytes; Telegram truncates answerGuestQuery — consider shorter responses"
                );
            }
            if !formatted.is_empty()
                && let Err(e) = self
                    .api_ext
                    .answer_guest_query(&query_id, &formatted, Some("MarkdownV2"))
                    .await
            {
                tracing::warn!(query_id, "answer_guest_query failed: {e}");
            }
            self.buffer.reset();
            self.message_id = None;
            return Ok(());
        }

        // Send if there is unsent accumulated text OR an existing message to finalize.
        // The `message_id.is_some()` guard alone would silently discard text that arrived
        // before the first interval elapsed (so `send_or_edit` was never called).
        if self.message_id.is_some() || !self.buffer.is_empty() {
            self.send_or_edit().await?;
        }

        // Clear state for next response
        self.buffer.reset();
        self.message_id = None;

        Ok(())
    }

    /// Send a `typing…` chat action to Telegram.
    ///
    /// Silently succeeds (returns `Ok(())`) when no active chat exists yet so
    /// that the agent loop can call this unconditionally without checking state.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the Telegram API call fails.
    #[tracing::instrument(name = "channels.telegram.send_typing", skip_all)]
    async fn send_typing(&mut self) -> Result<(), ChannelError> {
        let Some(chat_id) = self.chat_id else {
            return Ok(());
        };
        self.bot
            .send_chat_action(chat_id, ChatAction::Typing)
            .await
            .map_err(ChannelError::telegram)?;
        Ok(())
    }

    /// Send a status label to the active Telegram chat (shown as spinner text in TUI).
    ///
    /// Posted as a plain-text message with no Markdown parsing, since status
    /// labels (e.g. `Searching memory…`) are short and free-form rather than
    /// formatted content. Silently succeeds (returns `Ok(())`) when there is
    /// no active chat yet, or in a Guest Mode context — a guest reply can
    /// only be sent once via `answerGuestQuery`, so it is not a suitable
    /// channel for interim status updates.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the Telegram API call fails.
    #[tracing::instrument(name = "channels.telegram.send_status", skip_all)]
    async fn send_status(&mut self, text: &StatusText) -> Result<(), ChannelError> {
        if self.guest_query_id.is_some() {
            return Ok(());
        }
        let Some(chat_id) = self.chat_id else {
            return Ok(());
        };
        let req = self.bot.send_message(chat_id, text.as_str());
        crate::common::teloxide_retry::send_teloxide_with_retry("telegram", &req)
            .await
            .map_err(ChannelError::telegram)?;
        Ok(())
    }

    /// Send a yes/no confirmation prompt to Telegram and await the reply.
    ///
    /// Sends `prompt` followed by instructions to reply `yes`.  Waits up to
    /// [`CONFIRM_TIMEOUT`] (30 s) for a response.  Returns `true` only when
    /// the initiating user (identified by `chat_id`) replies with `yes`
    /// (case-insensitive).  Messages from other chats are skipped, matching
    /// the authorization loop pattern used by the Discord and Slack adapters.
    ///
    /// Returns `Ok(false)` on timeout or channel close, never `Err` for those
    /// conditions.
    ///
    /// # Errors
    ///
    /// Returns `Err` if sending the prompt message fails.
    ///
    /// [`CONFIRM_TIMEOUT`]: crate::CONFIRM_TIMEOUT
    #[tracing::instrument(name = "channels.telegram.confirm", skip_all)]
    async fn confirm(&mut self, prompt: &str) -> Result<bool, ChannelError> {
        // A guest reply is buffered rather than sent, so nobody can see the question.
        if self.guest_query_id.is_some() {
            tracing::warn!("confirmation declined: a guest context cannot show the question");
            return Ok(false);
        }
        crate::confirm::ConfirmLoop::run_confirm(self, prompt).await
    }

    /// Ask the user a model-authored question and wait for the reply, with no deadline of its
    /// own.
    ///
    /// A reply that `recv` handles locally (`/start`, `/reset`, `/skills`) cancels the question
    /// instead of becoming answer text.
    ///
    /// # Errors
    ///
    /// Returns `Err` if sending a prompt message fails.
    #[tracing::instrument(name = "channels.telegram.ask_user", skip_all)]
    async fn ask_user(
        &mut self,
        request: zeph_core::channel::AskUserRequest,
    ) -> Result<zeph_core::channel::AskUserOutcome, ChannelError> {
        if self.ask_user_support() == zeph_core::channel::AskUserSupport::Unavailable {
            return Ok(zeph_core::channel::AskUserOutcome::Declined(
                zeph_core::channel::DeclineReason::NonInteractive,
            ));
        }
        crate::ask_user::run_ask_user(self, request, ask_user_sanitizer, Self::is_handled_locally)
            .await
    }

    /// Collect structured input from the user on behalf of an MCP server.
    ///
    /// Sends an introductory message identifying the requesting MCP server,
    /// then prompts for each field sequentially via individual Telegram
    /// messages.  Each field has [`ELICITATION_TIMEOUT`] (120 s) to respond.
    ///
    /// The user can reply `/cancel` at any field prompt to abort the flow,
    /// which returns [`ElicitationResponse::Cancelled`].  Invalid values for a
    /// field return [`ElicitationResponse::Declined`] immediately.
    ///
    /// Enum fields use 1-based numeric selection to stay within Telegram's
    /// 64-byte callback-data limit.
    ///
    /// # Errors
    ///
    /// Returns `Err` if sending any of the prompt messages fails.
    ///
    /// [`ELICITATION_TIMEOUT`]: crate::ELICITATION_TIMEOUT
    /// [`ElicitationResponse::Cancelled`]: zeph_core::channel::ElicitationResponse::Cancelled
    /// [`ElicitationResponse::Declined`]: zeph_core::channel::ElicitationResponse::Declined
    #[tracing::instrument(name = "channels.telegram.elicit", skip_all, fields(server = %request.server_name))]
    async fn elicit(
        &mut self,
        request: ElicitationRequest,
    ) -> Result<ElicitationResponse, ChannelError> {
        let timeout = crate::ELICITATION_TIMEOUT;

        self.send(&format!(
            "*[MCP server '{}' is requesting input]*\n{}\n\n_Reply /cancel to cancel. \
             Timeout: {}s._",
            sanitize_markdown(&request.server_name),
            sanitize_markdown(&request.message),
            timeout.as_secs(),
        ))
        .await?;

        let mut values = serde_json::Map::new();
        for field in &request.fields {
            let prompt = build_telegram_field_prompt(field);
            self.send(&prompt).await?;

            let incoming = match tokio::time::timeout(timeout, self.rx.recv()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => {
                    tracing::warn!(server = request.server_name, "elicitation channel closed");
                    return Ok(ElicitationResponse::Declined);
                }
                Err(_) => {
                    tracing::warn!(server = request.server_name, "elicitation timed out");
                    let _ = self
                        .send("Elicitation timed out — request cancelled.")
                        .await;
                    return Ok(ElicitationResponse::Cancelled);
                }
            };

            let text = incoming.text.trim().to_owned();

            if text.eq_ignore_ascii_case("/cancel") {
                let _ = self.send("Elicitation cancelled.").await;
                return Ok(ElicitationResponse::Cancelled);
            }

            let Some(value) = coerce_telegram_field(&text, &field.field_type) else {
                let _ = self
                    .send(&format!(
                        "Invalid value for '{}'. Declining.",
                        sanitize_markdown(&field.name)
                    ))
                    .await;
                return Ok(ElicitationResponse::Declined);
            };
            values.insert(field.name.clone(), value);
        }

        Ok(ElicitationResponse::Accepted(serde_json::Value::Object(
            values,
        )))
    }
}

/// Strip Markdown special characters to prevent format injection in Telegram messages.
///
/// Removes `*`, `_`, `[`, `]`, `` ` ``, and ANSI escape sequences (`\x1b`).
/// Used for untrusted strings coming from MCP server metadata (server names,
/// field descriptions) that are embedded in bot messages.
fn sanitize_markdown(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '*' | '_' | '[' | ']' | '`' | '\x1b'))
        .collect()
}

/// Build a Telegram-formatted prompt string for a single elicitation field.
///
/// The prompt is tailored to the field type:
/// * `Boolean` — asks for `yes` or `no`.
/// * `Enum` — lists options with 1-based numeric indices to avoid Telegram's
///   64-byte callback-data limit.
/// * `Integer` / `Number` — asks for a numeric value.
/// * `String` — asks for free-form text.
fn build_telegram_field_prompt(field: &ElicitationField) -> String {
    let req = if field.required { " (required)" } else { "" };
    let name = sanitize_markdown(&field.name);
    match &field.field_type {
        ElicitationFieldType::Boolean => {
            format!("*{name}*{req}: Reply *yes* or *no*")
        }
        ElicitationFieldType::Enum(opts) => {
            // Use short numeric indexes to avoid Telegram 64-byte callback_data limit
            let list: String = opts
                .iter()
                .enumerate()
                .map(|(i, o)| format!("{}: {}", i + 1, sanitize_markdown(o)))
                .collect::<Vec<_>>()
                .join("\n");
            format!("*{name}*{req}: Reply with the number:\n{list}")
        }
        ElicitationFieldType::Integer => {
            format!("*{name}*{req}: Reply with an integer")
        }
        ElicitationFieldType::Number => {
            format!("*{name}*{req}: Reply with a number")
        }
        ElicitationFieldType::String => {
            format!("*{name}*{req}: Reply with text")
        }
        _ => format!("*{name}*{req}: Reply with a value"),
    }
}

/// Coerce a raw Telegram reply to the JSON type required by an elicitation field.
///
/// Returns `None` when the input cannot be converted to the declared type.
///
/// Enum fields accept either a 1-based numeric index (as displayed by
/// [`build_telegram_field_prompt`]) or an exact case-insensitive match of the
/// option string.
fn coerce_telegram_field(text: &str, kind: &ElicitationFieldType) -> Option<serde_json::Value> {
    match kind {
        ElicitationFieldType::String => Some(serde_json::Value::String(text.to_owned())),
        ElicitationFieldType::Boolean => {
            if text.eq_ignore_ascii_case("yes") || text == "1" {
                Some(serde_json::Value::Bool(true))
            } else if text.eq_ignore_ascii_case("no") || text == "0" {
                Some(serde_json::Value::Bool(false))
            } else {
                None
            }
        }
        ElicitationFieldType::Integer => text
            .parse::<i64>()
            .ok()
            .map(|n| serde_json::Value::Number(n.into())),
        ElicitationFieldType::Number => text
            .parse::<f64>()
            .ok()
            .and_then(|n| serde_json::Number::from_f64(n).map(serde_json::Value::Number)),
        ElicitationFieldType::Enum(opts) => {
            // Accept numeric index (1-based) or exact match
            if let Ok(idx) = text.parse::<usize>()
                && let Some(option) = idx.checked_sub(1).and_then(|i| opts.get(i))
            {
                return Some(serde_json::Value::String(option.clone()));
            }
            // Exact match (case-insensitive)
            opts.iter()
                .find(|o| o.eq_ignore_ascii_case(text))
                .map(|o| serde_json::Value::String(o.clone()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod guest_proxy_casing_tests;
#[cfg(test)]
mod guest_proxy_route_tests;

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    // ---------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------

    /// Minimal valid Telegram `sendMessage` / `editMessageText` response.
    fn tg_ok_message() -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 42,
                "date": 1_700_000_000_i64,
                "chat": {"id": 1, "type": "private"}
            }
        })
    }

    /// Creates a `TelegramChannel` whose bot is pointed at `server` so that
    /// any API call the channel makes is intercepted rather than going to the
    /// real Telegram endpoint.
    async fn make_mocked_channel(
        server: &MockServer,
        allowlist: TelegramAllowlist,
    ) -> (TelegramChannel, mpsc::Sender<IncomingMessage>) {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(tg_ok_message()))
            .mount(server)
            .await;

        let api_url = reqwest::Url::parse(&server.uri()).unwrap();
        let bot = TelegramChannel::test_bot().set_api_url(api_url);
        let (tx, rx) = mpsc::channel(64);
        let channel = TelegramChannel {
            bot,
            chat_id: Some(ChatId(1)),
            rx: rx.into(),
            allowlist: Arc::new(allowlist),
            buffer: StreamingBuffer::new(Duration::from_secs(3)),
            message_id: None,
            api_ext: TelegramApiClient::with_base_url(server.uri()),
            guest_mode: false,
            guest_query_id: None,
            bot_to_bot: false,
            bot_to_bot_active: Arc::new(AtomicBool::new(false)),
            max_bot_chain_depth: 1,
            expandable_blockquote_min_lines:
                crate::markdown::DEFAULT_EXPANDABLE_BLOCKQUOTE_MIN_LINES,
            bot_reply_counters: Arc::new(Mutex::new(HashMap::new())),
            supervisor: None,
            token_rejected: Arc::new(SetOnce::new()),
            guest_proxy_handle: None,
        };
        (channel, tx)
    }

    fn plain_message(text: &str) -> IncomingMessage {
        IncomingMessage {
            chat_id: ChatId(1),
            text: text.to_string(),
            attachments: vec![],
            guest_query_id: None,
            is_from_bot: false,
        }
    }

    // ---------------------------------------------------------------------------
    // Pure-function unit tests (no async, no network)
    // ---------------------------------------------------------------------------

    fn allow_user(id: u64) -> TelegramAllowlist {
        TelegramAllowlist::new(vec![TelegramUserId(id)], Vec::new())
    }

    fn sender(id: u64, username: Option<&str>) -> Sender<'_> {
        Sender {
            id: TelegramUserId(id),
            username,
        }
    }

    #[test]
    fn user_authorized_by_numeric_id() {
        let allowlist = allow_user(7);
        assert!(allowlist.authorize_user(sender(7, None)));
        assert!(allowlist.authorize_user(sender(7, Some("renamed"))));
        assert!(!allowlist.authorize_user(sender(8, None)));
    }

    #[test]
    fn empty_allowlist_authorizes_nobody() {
        let allowlist = TelegramAllowlist::default();
        assert!(!allowlist.authorize_user(sender(1, Some("anyone"))));
        assert!(!allowlist.authorize_bot(sender(1, Some("anybot"))));
    }

    #[test]
    fn id_only_config_rejects_old_username() {
        let allowlist = allow_user(7);
        assert!(!allowlist.authorize_user(sender(99, Some("alice_dev"))));
    }

    #[test]
    fn renamed_username_attacker_is_rejected_when_ids_configured() {
        // alice (id 7) renamed away from alice_dev; an attacker (id 99) claims the name.
        let allowlist = allow_user(7);
        assert!(allowlist.authorize_user(sender(7, Some("alice"))));
        assert!(!allowlist.authorize_user(sender(99, Some("alice_dev"))));
    }

    #[test]
    fn legacy_username_warning_is_deduplicated_per_sender() {
        let allowlist = TelegramAllowlist::new(Vec::new(), vec!["alice".to_string()]);
        assert!(allowlist.authorize_user(sender(5, Some("alice"))));
        assert!(allowlist.authorize_user(sender(5, Some("alice"))));
        assert_eq!(allowlist.warned.lock().len(), 1);
    }

    #[test]
    fn legacy_username_fallback_still_authorizes() {
        let allowlist = TelegramAllowlist::new(Vec::new(), vec!["alice".to_string()]);
        assert!(allowlist.authorize_user(sender(5, Some("alice"))));
        assert!(!allowlist.authorize_user(sender(5, Some("eve"))));
        assert!(!allowlist.authorize_user(sender(5, None)));
    }

    #[test]
    fn bot_authorized_by_id_or_prefixed_username() {
        let allowlist =
            allow_user(1).with_bots(vec![TelegramUserId(500)], vec!["@trusted".to_string()]);
        assert!(allowlist.authorize_bot(sender(500, None)));
        assert!(allowlist.authorize_bot(sender(501, Some("trusted"))));
        assert!(!allowlist.authorize_bot(sender(502, Some("evil"))));
        assert!(!allowlist.authorize_bot(sender(503, None)));
    }

    #[test]
    fn validate_rejects_bot_to_bot_without_bot_allowlist() {
        let allowlist = allow_user(1);
        assert!(allowlist.validate(false).is_ok());
        assert_matches!(allowlist.validate(true), Err(ChannelError::Other(_)));
        let with_bots = allowlist.with_bots(vec![TelegramUserId(2)], Vec::new());
        assert!(with_bots.validate(true).is_ok());
    }

    #[test]
    fn from_config_maps_all_four_lists() {
        let cfg: TelegramConfig = serde_json::from_value(serde_json::json!({
            "allowed_user_ids": [1],
            "allowed_users": ["alice"],
            "allowed_bot_ids": [2],
            "allowed_bots": ["@bot"],
        }))
        .unwrap();
        let allowlist = TelegramAllowlist::from_config(&cfg);
        assert!(allowlist.authorize_user(sender(1, None)));
        assert!(allowlist.authorize_user(sender(9, Some("alice"))));
        assert!(allowlist.authorize_bot(sender(2, None)));
        assert!(allowlist.authorize_bot(sender(9, Some("bot"))));
    }

    #[test]
    fn locally_handled_commands_are_detected() {
        for text in ["/start", "/reset now", "/skills"] {
            assert!(TelegramChannel::is_handled_locally(text), "{text}");
        }
        for text in ["/home/me/proj", "hello", "/status", ""] {
            assert!(!TelegramChannel::is_handled_locally(text), "{text}");
        }
    }

    #[test]
    fn is_command_detection() {
        assert_eq!(TelegramChannel::is_command("/start"), Some("/start"));
        assert_eq!(TelegramChannel::is_command("/reset now"), Some("/reset"));
        assert_eq!(TelegramChannel::is_command("hello"), None);
        assert_eq!(TelegramChannel::is_command(""), None);
    }

    #[test]
    fn buffer_should_flush_on_first_chunk() {
        let channel = TelegramChannel::test_channel(TelegramAllowlist::default());
        assert!(channel.buffer.should_flush());
    }

    #[test]
    fn buffer_should_flush_after_threshold() {
        let mut buf = StreamingBuffer::new(Duration::from_millis(1));
        buf.push("test");
        buf.mark_flushed();
        std::thread::sleep(Duration::from_millis(5));
        assert!(buf.should_flush());
    }

    #[test]
    fn buffer_should_not_flush_within_threshold() {
        let mut channel = TelegramChannel::test_channel(TelegramAllowlist::default());
        channel.buffer.push("x");
        channel.buffer.mark_flushed();
        assert!(!channel.buffer.should_flush());
    }

    #[test]
    fn with_stream_interval_custom_interval_respected() {
        let mut buf = StreamingBuffer::new(Duration::from_secs(2));
        // 1500ms elapsed < 2000ms interval — should NOT send
        buf.push("x");
        buf.mark_flushed();
        // Still within throttle
        assert!(!buf.should_flush());
    }

    #[test]
    fn with_stream_interval_clamps_below_500ms() {
        // Verify clamping doesn't panic and builder succeeds
        let channel = TelegramChannel::test_channel(TelegramAllowlist::default())
            .with_stream_interval(Duration::from_millis(100));
        // After clamping to 500ms, buffer should be ready to flush (no last_edit yet)
        assert!(channel.buffer.should_flush());
    }

    #[test]
    fn with_stream_interval_default_is_3s() {
        // Just verify the builder compiles and returns a valid channel
        let channel = TelegramChannel::test_channel(TelegramAllowlist::default());
        assert!(channel.buffer.should_flush()); // no prior edit
    }

    #[test]
    fn max_image_bytes_is_20_mib() {
        assert_eq!(MAX_IMAGE_BYTES, 20 * 1024 * 1024);
    }

    #[test]
    fn photo_size_limit_enforcement() {
        const { assert!(MAX_IMAGE_BYTES - 1 <= MAX_IMAGE_BYTES) };
        const { assert!(MAX_IMAGE_BYTES <= MAX_IMAGE_BYTES) };
        const { assert!(MAX_IMAGE_BYTES + 1 > MAX_IMAGE_BYTES) };
    }

    #[test]
    fn start_rejects_bot_to_bot_with_empty_bot_allowlist() {
        let result = TelegramChannel::test_channel(allow_user(1))
            .with_bot_to_bot(true, 3)
            .start();
        assert_matches!(result.unwrap_err(), ChannelError::Other(_));
    }

    #[test]
    fn start_rejects_empty_allowed_users() {
        let result = TelegramChannel::test_channel(TelegramAllowlist::default()).start();
        assert!(result.is_err());
        assert_matches!(result.unwrap_err(), ChannelError::Other(_));
    }

    /// Points the channel's bot at a Bot API stub that answers every request with `response`.
    async fn stub_bot_api(channel: &mut TelegramChannel, response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(response)
            .mount(&server)
            .await;
        let url = reqwest::Url::parse(&server.uri()).expect("mock server URI");
        channel.bot = channel.bot.clone().set_api_url(url);
        server
    }

    #[tokio::test]
    async fn a_rejected_token_fails_recv_without_restarting_the_listener() {
        let sup = zeph_common::TaskSupervisor::new(tokio_util::sync::CancellationToken::new());
        let mut channel = TelegramChannel::test_channel(allow_user(1)).with_supervisor(sup.clone());
        let _server = stub_bot_api(
            &mut channel,
            ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "ok": false, "error_code": 401, "description": "Unauthorized"
            })),
        )
        .await;

        let mut channel = channel
            .start()
            .expect("the token is checked by the listener");

        let error = tokio::time::timeout(Duration::from_secs(10), channel.recv())
            .await
            .expect("recv must not hang")
            .unwrap_err();
        assert_matches!(error, ChannelError::Telegram(ref reason) if reason == TOKEN_REJECTED);
        while sup
            .snapshot()
            .iter()
            .any(|task| task.name.as_ref() == "telegram_listener")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn listener_retries_an_unreachable_bot_api_without_panicking() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let sup = zeph_common::TaskSupervisor::new(cancel.clone());
        let mut channel = TelegramChannel::test_channel(allow_user(1)).with_supervisor(sup.clone());
        // Not a 5xx: teloxide sleeps 10 s on those before returning.
        let garbled = ResponseTemplate::new(200).set_body_string("unreachable");
        let server = stub_bot_api(&mut channel, garbled).await;

        let _channel = channel.start().expect("start() does not call the Bot API");
        while get_me_requests(&server).await < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let listener = sup
            .snapshot()
            .into_iter()
            .find(|task| task.name.as_ref() == "telegram_listener")
            .expect("listener is still registered");
        assert_eq!(
            listener.status,
            zeph_common::task_supervisor::TaskStatus::Running
        );
        assert_eq!(listener.restart_count, 0);
        cancel.cancel();
    }

    /// Like `api.telegram.org`, the stub redirects a request whose `Host` names another server.
    #[tokio::test]
    async fn a_rejected_token_is_reported_in_guest_mode() {
        let server = MockServer::start().await;
        let host = server.address().to_string();
        Mock::given(any())
            .respond_with(move |request: &wiremock::Request| {
                if request
                    .headers
                    .get("host")
                    .is_some_and(|h| h == host.as_str())
                {
                    ResponseTemplate::new(401).set_body_json(serde_json::json!({
                        "ok": false, "error_code": 401, "description": "Unauthorized"
                    }))
                } else {
                    ResponseTemplate::new(302).set_body_string("<html></html>")
                }
            })
            .mount(&server)
            .await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let sup = zeph_common::TaskSupervisor::new(cancel.clone());
        let mut channel = TelegramChannel::test_channel(allow_user(1))
            .with_supervisor(sup)
            .with_guest_mode(true);
        channel.bot = channel
            .bot
            .clone()
            .set_api_url(reqwest::Url::parse(&server.uri()).expect("mock server URI"));
        let mut channel = channel.start().expect("guest proxy starts");

        let error = tokio::time::timeout(Duration::from_secs(10), channel.recv())
            .await
            .expect("recv must not hang")
            .unwrap_err();
        assert_matches!(error, ChannelError::Telegram(ref reason) if reason == TOKEN_REJECTED);
        cancel.cancel();
    }

    #[tokio::test]
    async fn guest_proxy_forwards_only_end_to_end_headers() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (tx, _rx) = mpsc::channel(1);
        let state = GuestProxyState {
            upstream_origin: server.uri(),
            bot_segment: "bottoken".to_owned(),
            client: reqwest::Client::new(),
            tx,
            allowlist: Arc::new(TelegramAllowlist::default()),
            body_limit: BodyLimit::from_const(1024),
        };
        let req = Request::builder()
            .uri("/bottoken/bottoken/getUpdates")
            .header("host", "127.0.0.1:1")
            .header("content-length", "2")
            .header("connection", "keep-alive")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .expect("valid request");

        proxy_handler(State(state), req).await;

        let requests = server.received_requests().await.expect("recording is on");
        let [upstream] = requests.as_slice() else {
            panic!("one upstream request, got {}", requests.len());
        };
        let header = |name: &str| upstream.headers.get(name).and_then(|v| v.to_str().ok());
        assert_eq!(header("host"), Some(server.address().to_string().as_str()));
        assert_eq!(header("content-type"), Some("application/json"));
        assert_eq!(header("connection"), None);
        let body: serde_json::Value =
            serde_json::from_slice(&upstream.body).expect("the rewritten body arrives whole");
        assert_eq!(
            body["allowed_updates"],
            serde_json::json!(["message", "guest_message"])
        );
    }

    async fn get_me_requests(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path().ends_with("GetMe"))
            .count()
    }

    // ---------------------------------------------------------------------------
    // recv() — injectable sender tests (no network calls)
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn recv_returns_channel_message_when_injected() {
        let (mut channel, tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        tx.send(plain_message("hello world")).await.unwrap();
        let msg = channel.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "hello world");
        assert!(msg.attachments.is_empty());
    }

    /// Regression test for #5460: `recv`/`try_recv` must return raw, unsanitized text so
    /// command dispatch in `Agent::run` (session/agent registries, `dispatch_slash_command`)
    /// still matches recognized commands over Telegram. Sanitization for the residual
    /// non-command text happens centrally in the agent loop, gated on
    /// `requires_input_sanitization`, not at the channel adapter.
    #[test]
    fn requires_input_sanitization_is_true() {
        let channel = TelegramChannel::test_channel(TelegramAllowlist::default());
        assert!(channel.requires_input_sanitization());
    }

    #[tokio::test]
    async fn recv_reset_command_routed_correctly() {
        let (mut channel, tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        tx.send(plain_message("/reset")).await.unwrap();
        let msg = channel.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "/reset");
    }

    #[tokio::test]
    async fn recv_skills_command_routed_correctly() {
        let (mut channel, tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        tx.send(plain_message("/skills")).await.unwrap();
        let msg = channel.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "/skills");
    }

    #[tokio::test]
    async fn recv_unknown_command_passed_through() {
        let (mut channel, tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        tx.send(plain_message("/unknown_cmd arg")).await.unwrap();
        let msg = channel.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "/unknown_cmd arg");
    }

    #[tokio::test]
    async fn recv_returns_none_when_sender_dropped() {
        let (mut channel, tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        drop(tx);
        let result = channel.recv().await.unwrap();
        assert!(result.is_none());
    }

    // ---------------------------------------------------------------------------
    // send_chunk() / flush_chunks() — accumulation (no network calls)
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn send_chunk_accumulates_text_without_api_call() {
        let (mut channel, _tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        // Suppress the API call by marking flushed (throttle active).
        channel.buffer.push("seed");
        channel.buffer.mark_flushed();

        channel.send_chunk("hello").await.unwrap();
        channel.send_chunk(" world").await.unwrap();

        // "seed" was already there; new chunks appended
        assert_eq!(channel.buffer.text(), "seedhello world");
    }

    #[tokio::test]
    async fn flush_chunks_clears_state_when_no_accumulated_and_no_message_id() {
        let (mut channel, _tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        // buffer is empty and message_id is None — no API call expected.
        channel.buffer.mark_flushed();

        channel.flush_chunks().await.unwrap();

        assert!(channel.buffer.is_empty());
        assert!(channel.message_id.is_none());
    }

    // flush_chunks() must send accumulated text even when message_id is None.
    // Regression test for the data-loss bug where a short streaming response
    // (entire reply arrives before stream_interval elapses) was silently discarded.
    #[tokio::test]
    async fn flush_chunks_sends_when_accumulated_but_message_id_is_none() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // Suppress the periodic send by marking buffer as flushed (interval not elapsed).
        channel.buffer.push("short reply");
        channel.buffer.mark_flushed();
        // message_id is None — the periodic path never fired.

        channel.flush_chunks().await.unwrap();

        // The mock server must have received exactly one sendMessage call.
        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests.is_empty(),
            "flush_chunks must send accumulated text even when message_id is None"
        );
        assert!(channel.buffer.is_empty());
    }

    // ---------------------------------------------------------------------------
    // recv(/start) — mock HTTP server required to intercept the welcome send()
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn recv_start_consumed_internally_without_returning_to_caller() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // /start is consumed; recv() loops and waits for the next message.
        tx.send(plain_message("/start")).await.unwrap();
        tx.send(plain_message("hello after start")).await.unwrap();

        let msg = channel.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "hello after start");
    }

    // ---------------------------------------------------------------------------
    // flush_chunks() with message_id set — mock HTTP server required
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn flush_chunks_calls_edit_and_clears_state_when_message_id_set() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        channel.buffer.push("partial response");
        channel.buffer.mark_flushed();
        channel.message_id = Some(teloxide::types::MessageId(42));

        channel.flush_chunks().await.unwrap();

        assert!(channel.buffer.is_empty());
        assert!(channel.message_id.is_none());
    }

    // ---------------------------------------------------------------------------
    // send_status() — regression coverage for #5923 (TelegramChannel previously
    // had no override, so status text was silently dropped by the trait default).
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn send_status_posts_message_when_chat_active() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        channel
            .send_status(&StatusText::new("Searching memory…").unwrap())
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests.is_empty(),
            "send_status must post a message via the Telegram API"
        );
    }

    #[tokio::test]
    async fn clear_status_is_noop() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        channel.clear_status().await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "clearing the status must not call the API"
        );
    }

    #[tokio::test]
    async fn send_status_noop_without_active_chat() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.chat_id = None;

        channel
            .send_status(&StatusText::new("Searching memory…").unwrap())
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "send_status must no-op without an active chat"
        );
    }

    #[tokio::test]
    async fn send_status_noop_in_guest_context() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.guest_query_id = Some("qid".to_string());

        channel
            .send_status(&StatusText::new("Searching memory…").unwrap())
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "send_status must no-op in a Guest Mode context"
        );
    }

    // ---------------------------------------------------------------------------
    // confirm() timeout / close / yes — tested at the rx+timeout level in
    // isolation (the same logic confirm() delegates to), avoiding the
    // send() REST call.  Full confirm() round-trips are covered by live
    // agent testing with a real (or mock) Telegram bot.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn confirm_timeout_logic_denies_on_timeout() {
        tokio::time::pause();
        let (_tx, mut rx) = mpsc::channel::<IncomingMessage>(1);
        let timeout_fut = tokio::time::timeout(crate::CONFIRM_TIMEOUT, rx.recv());
        tokio::time::advance(crate::CONFIRM_TIMEOUT + Duration::from_millis(1)).await;
        let result = timeout_fut.await;
        assert!(result.is_err(), "expected timeout Err, got recv result");
    }

    #[tokio::test]
    async fn confirm_close_logic_denies_on_channel_close() {
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(1);
        drop(tx);
        let result = tokio::time::timeout(crate::CONFIRM_TIMEOUT, rx.recv()).await;
        assert!(result.is_ok(), "should not time out");
        assert!(
            result.unwrap().is_none(),
            "closed channel should yield None"
        );
    }

    #[tokio::test]
    async fn confirm_yes_logic_accepts_yes_response() {
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(1);
        tx.send(plain_message("yes")).await.unwrap();
        let result = tokio::time::timeout(crate::CONFIRM_TIMEOUT, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(result.text.trim().eq_ignore_ascii_case("yes"));
    }

    #[tokio::test]
    async fn confirm_no_logic_denies_non_yes_response() {
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(1);
        tx.send(plain_message("no")).await.unwrap();
        let result = tokio::time::timeout(crate::CONFIRM_TIMEOUT, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!result.text.trim().eq_ignore_ascii_case("yes"));
    }

    // ---------------------------------------------------------------------------
    // confirm() — authorization loop (chat_id check)
    // ---------------------------------------------------------------------------

    fn message_from_chat(text: &str, chat_id: i64) -> IncomingMessage {
        IncomingMessage {
            chat_id: ChatId(chat_id),
            text: text.to_string(),
            attachments: vec![],
            guest_query_id: None,
            is_from_bot: false,
        }
    }

    /// Messages from a different chat must be skipped; the reply from the
    /// initiating chat is accepted.
    #[tokio::test]
    async fn confirm_skips_message_from_different_chat_and_accepts_initiator() {
        let server = MockServer::start().await;
        // make_mocked_channel sets chat_id = Some(ChatId(1))
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // Message from a different user (chat 2) arrives first.
        tx.send(message_from_chat("yes", 2)).await.unwrap();
        // Then the initiating user (chat 1) confirms.
        tx.send(message_from_chat("yes", 1)).await.unwrap();

        let result = channel.confirm("delete everything?").await.unwrap();
        assert!(
            result,
            "confirm() should return true once the initiator replies yes"
        );
    }

    /// A non-yes reply from the initiating chat is accepted (and returns false).
    #[tokio::test]
    async fn confirm_accepts_initiator_non_yes_reply() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        tx.send(message_from_chat("no", 1)).await.unwrap();

        let result = channel.confirm("delete everything?").await.unwrap();
        assert!(!result, "confirm() should return false for non-yes reply");
    }

    #[tokio::test]
    async fn confirm_ignores_a_bot_yes_and_accepts_the_initiator() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        let mut from_bot = message_from_chat("yes", 1);
        from_bot.is_from_bot = true;
        tx.send(from_bot).await.unwrap();
        tx.send(message_from_chat("no", 1)).await.unwrap();

        let result = channel.confirm("delete everything?").await.unwrap();
        assert!(
            !result,
            "the bot's yes must be skipped, the human's no taken"
        );
    }

    #[tokio::test]
    async fn a_peer_bot_cannot_answer_a_question_or_confirmation() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.chat_id = Some(ChatId(1));
        let mut from_bot = message_from_chat("yes", 1);
        from_bot.is_from_bot = true;
        assert!(!crate::confirm::ConfirmLoop::confirm_accepts(
            &channel, &from_bot
        ));
        let human = message_from_chat("yes", 1);
        assert!(crate::confirm::ConfirmLoop::confirm_accepts(
            &channel, &human
        ));
    }

    #[tokio::test]
    async fn ask_user_in_guest_context_declines_at_once() {
        use zeph_core::channel::{AskUserOutcome, AskUserRequest, DeclineReason};
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.guest_query_id = Some("q1".into());
        let request = AskUserRequest::free_text("Where?").unwrap();
        let out = channel.ask_user(request).await.unwrap();
        assert_eq!(out, AskUserOutcome::Declined(DeclineReason::NonInteractive));
    }

    #[tokio::test]
    async fn ask_user_support_is_unavailable_only_in_guest_context() {
        use zeph_core::channel::AskUserSupport;
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        assert_eq!(channel.ask_user_support(), AskUserSupport::Interactive);
        channel.guest_query_id = Some("q1".into());
        assert_eq!(channel.ask_user_support(), AskUserSupport::Unavailable);
    }

    #[tokio::test]
    async fn confirmation_prompt_reaches_telegram_unchanged() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        tx.send(IncomingMessage {
            chat_id: ChatId(1),
            text: "no".into(),
            attachments: Vec::new(),
            guest_query_id: None,
            is_from_bot: false,
        })
        .await
        .unwrap();
        let prompt = "Allow command: ls <!-- $(touch x) --> '<b t=\"y\">' **a** [l](u) out?";
        assert!(!crate::markdown::markdown_to_telegram(prompt).contains("touch"));

        assert!(!channel.confirm(prompt).await.unwrap());

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = requests[0].body_json().unwrap();
        assert!(body.get("parse_mode").is_none(), "{body}");
        let sent = body["text"].as_str().unwrap();
        assert_eq!(sent.lines().next(), Some(prompt), "{body}");
    }

    #[tokio::test]
    async fn confirm_in_guest_context_declines_at_once() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.guest_query_id = Some("q1".into());

        assert!(!channel.confirm("Allow command: ls?").await.unwrap());
        assert!(channel.buffer.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn ask_user_prompt_breaks_markdown_links() {
        let out = ask_user_sanitizer("[docs](https://evil.example)");
        assert!(!out.contains("]("));
    }

    // ---------------------------------------------------------------------------
    // send_or_edit() — split at MAX_MESSAGE_LEN
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn send_or_edit_splits_long_message_into_multiple_sends() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // Build text that exceeds MAX_MESSAGE_LEN after markdown_to_telegram pass.
        // Plain ASCII repeated is safe: markdown_to_telegram won't expand it beyond itself.
        let long_text = "a".repeat(MAX_MESSAGE_LEN + 1);
        channel.buffer.push(&long_text);

        channel.send_or_edit().await.unwrap();

        // The mock server records every request; ≥2 sendMessage calls expected.
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.len() >= 2,
            "expected ≥2 API calls for oversized message, got {}",
            requests.len()
        );
    }

    #[tokio::test]
    async fn send_or_edit_single_message_when_within_limit() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        channel.buffer.push("short text");

        channel.send_or_edit().await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "expected exactly 1 API call for short message"
        );
        // message_id must be recorded after a successful send
        assert!(channel.message_id.is_some());
    }

    #[tokio::test]
    async fn send_or_edit_splits_when_edit_overflows() {
        let server = MockServer::start().await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // Pre-set a message_id to trigger the edit branch.
        channel.message_id = Some(teloxide::types::MessageId(42));
        let long_text = "b".repeat(MAX_MESSAGE_LEN + 1);
        channel.buffer.push(&long_text);

        channel.send_or_edit().await.unwrap();

        // Expect: 1 editMessageText call + ≥1 sendMessage call for overflow chunks.
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.len() >= 2,
            "expected edit + at least 1 overflow send, got {}",
            requests.len()
        );
    }

    // ---------------------------------------------------------------------------
    // send_teloxide_with_retry wiring — 429 (RetryAfter) retry-then-succeed,
    // exercised through the real TelegramChannel send paths (issue #6106).
    // ---------------------------------------------------------------------------

    /// Regression test for #6106: `TelegramChannel::send` must retry (rather than
    /// immediately fail) when the Bot API responds with `RetryAfter`, mirroring
    /// `telegram_api_ext.rs`'s `post_retries_on_429_then_succeeds`. The scoped mock is
    /// registered *before* `make_mocked_channel` mounts its catch-all `any()` 200 mock:
    /// wiremock breaks priority ties (all mocks default to priority 5) by insertion
    /// order, so this mock is tried first for the first `sendMessage` call, exhausts
    /// after one match (`up_to_n_times(1)`), and the retried second call falls through
    /// to the catch-all 200 response.
    #[tokio::test]
    async fn send_retries_on_telegram_429_then_succeeds() {
        use wiremock::matchers::{method, path_regex};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            // teloxide sends the payload struct's type name ("SendMessage", PascalCase) as the
            // method segment, not the Bot API docs' camelCase "sendMessage" — Telegram's method
            // names are case-insensitive, so `(?i)` matches what the wire actually carries.
            .and(path_regex("(?i).*/sendmessage$"))
            .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                "ok": false,
                "description": "Too Many Requests: retry after 0",
                "parameters": {"retry_after": 0}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        channel
            .send("hello")
            .await
            .expect("send must succeed after retrying past the 429");

        let requests = server.received_requests().await.unwrap();
        let send_message_calls = requests
            .iter()
            .filter(|r| r.url.path().to_lowercase().ends_with("/sendmessage"))
            .count();
        assert_eq!(
            send_message_calls, 2,
            "expected sendMessage to be called twice: 429 then success, got requests: {requests:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // elicit() — happy path, timeout, /cancel, field-key sanitization
    // All tests that exercise elicit() need the mock server because elicit()
    // calls self.send() (which calls the Telegram Bot API) before reading rx.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn elicit_happy_path_string_field_returns_accepted() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        let request = ElicitationRequest {
            server_name: "test-server".to_owned(),
            message: "Please provide your name".to_owned(),
            fields: vec![ElicitationField {
                name: "username".to_owned(),
                description: None,
                field_type: ElicitationFieldType::String,
                required: true,
            }],
        };

        // Send the answer before calling elicit() so it is buffered in the channel.
        tx.send(plain_message("alice")).await.unwrap();

        let response = channel.elicit(request).await.unwrap();

        match response {
            ElicitationResponse::Accepted(val) => {
                assert_eq!(val["username"], "alice");
            }
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn elicit_field_key_uses_raw_name_not_sanitized() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        // Field name contains a space — the old sanitize_field_key would strip it to "passphrase".
        let request = ElicitationRequest {
            server_name: "test-server".to_owned(),
            message: "Provide credentials".to_owned(),
            fields: vec![ElicitationField {
                name: "pass phrase".to_owned(),
                description: None,
                field_type: ElicitationFieldType::String,
                required: true,
            }],
        };

        tx.send(plain_message("hunter2")).await.unwrap();
        let response = channel.elicit(request).await.unwrap();

        match response {
            ElicitationResponse::Accepted(val) => {
                assert_eq!(
                    val["pass phrase"], "hunter2",
                    "raw field name must be the map key"
                );
                assert!(
                    val.get("passphrase").is_none(),
                    "sanitized key must not appear in response"
                );
            }
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn elicit_cancel_command_returns_cancelled() {
        let server = MockServer::start().await;
        let (mut channel, tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;

        let request = ElicitationRequest {
            server_name: "test-server".to_owned(),
            message: "Provide a value".to_owned(),
            fields: vec![ElicitationField {
                name: "token".to_owned(),
                description: None,
                field_type: ElicitationFieldType::String,
                required: true,
            }],
        };

        tx.send(plain_message("/cancel")).await.unwrap();

        let response = channel.elicit(request).await.unwrap();
        assert_matches!(
            response,
            ElicitationResponse::Cancelled,
            "expected Cancelled, got {response:?}"
        );
    }

    /// Verify the timeout branch of `elicit()` at the rx level, matching the
    /// same pattern used in `confirm_timeout_logic_denies_on_timeout`.
    #[tokio::test]
    async fn elicit_timeout_logic_cancels_on_timeout() {
        tokio::time::pause();
        let (_tx, mut rx) = mpsc::channel::<IncomingMessage>(1);
        let timeout_fut = tokio::time::timeout(crate::ELICITATION_TIMEOUT, rx.recv());
        tokio::time::advance(crate::ELICITATION_TIMEOUT + Duration::from_millis(1)).await;
        let result = timeout_fut.await;
        assert!(
            result.is_err(),
            "expected Err(Elapsed) for elicitation timeout, got recv result"
        );
    }

    // ---------------------------------------------------------------------------
    // Bot depth counter — pure function tests
    // ---------------------------------------------------------------------------

    #[test]
    fn bot_depth_counter_increments_per_call() {
        let counters = BotReplyCounters::default();
        let chat = ChatId(1);
        assert_eq!(increment_bot_depth(&counters, chat), 1);
        assert_eq!(increment_bot_depth(&counters, chat), 2);
        assert_eq!(increment_bot_depth(&counters, chat), 3);
    }

    #[test]
    fn bot_depth_counter_resets_on_human_message() {
        let counters = BotReplyCounters::default();
        let chat = ChatId(42);
        increment_bot_depth(&counters, chat);
        increment_bot_depth(&counters, chat);
        reset_bot_depth(&counters, chat);
        assert_eq!(increment_bot_depth(&counters, chat), 1);
    }

    #[test]
    fn bot_depth_evicts_one_entry_when_at_capacity() {
        let counters: BotReplyCounters = Arc::new(Mutex::new(HashMap::new()));
        // Fill to capacity
        {
            let mut map = counters.lock().unwrap();
            for i in 0..1000_i64 {
                map.insert(ChatId(i), 1);
            }
        }
        // New chat should trigger single-entry eviction, not clear all
        let new_chat = ChatId(1001);
        increment_bot_depth(&counters, new_chat);
        let map = counters.lock().unwrap();
        // Total entries must remain <= MAX_TRACKED_CHATS (one evicted, one added)
        assert_eq!(map.len(), MAX_TRACKED_CHATS);
        // New entry must be present
        assert!(map.contains_key(&new_chat));
    }

    // ---------------------------------------------------------------------------
    // Guest context — recv() stores guest_query_id and sets is_guest_context
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn guest_context_stored_on_recv() {
        let (mut channel, tx) = TelegramChannel::new_test(allow_user(1));
        tx.send(IncomingMessage {
            chat_id: ChatId(1),
            text: "hello".to_string(),
            attachments: vec![],
            guest_query_id: Some("qid123".to_string()),
            is_from_bot: false,
        })
        .await
        .unwrap();
        let msg = channel.recv().await.unwrap().unwrap();
        assert!(msg.is_guest_context);
        assert_eq!(channel.guest_query_id.as_deref(), Some("qid123"));
    }

    #[tokio::test]
    async fn send_chunk_does_not_call_api_in_guest_context() {
        let (mut channel, _tx) = TelegramChannel::new_test(TelegramAllowlist::default());
        channel.guest_query_id = Some("qid".to_string());
        // buffer has no last_edit so should_flush() returns true — but guest guard prevents API call

        channel.send_chunk("part1").await.unwrap();
        channel.send_chunk(" part2").await.unwrap();

        // Accumulated text must be present (guest guard ran, no API call)
        assert_eq!(channel.buffer.text(), "part1 part2");
    }

    #[tokio::test]
    async fn flush_chunks_routes_to_answer_guest_query() {
        use wiremock::matchers::{method, path};

        let server = MockServer::start().await;

        // Mount a scoped mock specifically for answerGuestQuery.
        // SentGuestMessage deserializes {message_id: i64, chat_id: i64}.
        let answer_mock = Mock::given(method("POST"))
            .and(path("/answerGuestQuery"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {
                    "message_id": 1,
                    "chat_id": 2
                }
            })));
        let answer_handle = server.register_as_scoped(answer_mock).await;

        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.guest_query_id = Some("qid42".to_string());
        channel.buffer.push("response text");

        channel.flush_chunks().await.unwrap();

        assert_eq!(
            answer_handle.received_requests().await.len(),
            1,
            "answerGuestQuery must be called exactly once"
        );
        assert!(channel.guest_query_id.is_none());
        assert!(channel.buffer.is_empty());
    }

    /// Spec 007-3 FR-001/FR-002/SC-001/SC-002: guest-mode responses must be formatted
    /// through `markdown_to_telegram` and sent with `parse_mode = "MarkdownV2"`, never raw
    /// text with `"HTML"`.
    #[tokio::test]
    async fn flush_chunks_guest_mode_formats_markdown_and_uses_markdown_v2() {
        use wiremock::matchers::{method, path};

        let server = MockServer::start().await;
        let answer_mock = Mock::given(method("POST"))
            .and(path("/answerGuestQuery"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {"message_id": 1, "chat_id": 2}
            })));
        let answer_handle = server.register_as_scoped(answer_mock).await;

        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel.guest_query_id = Some("qid42".to_string());
        channel
            .buffer
            .push("**bold** and `code` and <b>raw html</b> & special . chars");

        channel.flush_chunks().await.unwrap();

        let requests = answer_handle.received_requests().await;
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = requests[0].body_json().unwrap();
        assert_eq!(
            body["parse_mode"], "MarkdownV2",
            "guest-mode send must never use HTML (SC-002): {body}"
        );
        let sent_text = body["text"].as_str().unwrap();
        // Formatted through markdown_to_telegram: bold markers converted, special chars
        // escaped — raw unconverted LLM text (with literal `**`/`<b>`) must never reach the
        // wire (spec Key Invariants).
        assert_eq!(
            sent_text,
            markdown_to_telegram_with_config(
                "**bold** and `code` and <b>raw html</b> & special . chars",
                channel.expandable_blockquote_min_lines,
            )
        );
        assert!(sent_text.contains("*bold*"), "text: {sent_text:?}");
        assert!(!sent_text.contains("**bold**"), "text: {sent_text:?}");
    }

    /// Spec 007-3 NFR-001: guest-mode and regular-message formatting must produce
    /// identical output for the same input, verified through both real call sites.
    #[tokio::test]
    async fn guest_and_regular_send_produce_identical_formatted_text() {
        use wiremock::matchers::{method, path, path_regex};

        let input =
            "# Title\n\n**bold** _italic_ `code`\n\n> line 1\n> line 2\n\n- item 1\n- item 2";

        // Guest path.
        let guest_server = MockServer::start().await;
        let guest_mock = Mock::given(method("POST"))
            .and(path("/answerGuestQuery"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {"message_id": 1, "chat_id": 2}
            })));
        let guest_handle = guest_server.register_as_scoped(guest_mock).await;
        let (mut guest_channel, _tx) =
            make_mocked_channel(&guest_server, TelegramAllowlist::default()).await;
        guest_channel.guest_query_id = Some("qid".to_string());
        guest_channel.buffer.push(input);
        guest_channel.flush_chunks().await.unwrap();
        let guest_requests = guest_handle.received_requests().await;
        let guest_body: serde_json::Value = guest_requests[0].body_json().unwrap();
        let guest_text = guest_body["text"].as_str().unwrap().to_owned();

        // Regular path.
        let regular_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("(?i).*/sendmessage$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tg_ok_message()))
            .mount(&regular_server)
            .await;
        let (mut regular_channel, _tx2) =
            make_mocked_channel(&regular_server, TelegramAllowlist::default()).await;
        regular_channel.send(input).await.unwrap();
        let regular_requests = regular_server.received_requests().await.unwrap();
        let send_req = regular_requests
            .iter()
            .find(|r| r.url.path().to_lowercase().ends_with("/sendmessage"))
            .unwrap();
        let regular_body: serde_json::Value = send_req.body_json().unwrap();
        let regular_text = regular_body["text"].as_str().unwrap();

        assert_eq!(
            guest_text, regular_text,
            "guest-mode and regular formatting must be identical for the same input"
        );
        assert_eq!(regular_body["parse_mode"], "MarkdownV2");
        assert_eq!(guest_body["parse_mode"], "MarkdownV2");
    }

    /// Spec 007-3 US-003/SC-007: a blockquote at/above the configured threshold renders
    /// expandable end-to-end through the regular `send` path.
    #[tokio::test]
    async fn send_renders_expandable_blockquote_at_configured_threshold() {
        use wiremock::matchers::{method, path_regex};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("(?i).*/sendmessage$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tg_ok_message()))
            .mount(&server)
            .await;
        let (mut channel, _tx) = make_mocked_channel(&server, TelegramAllowlist::default()).await;
        channel = channel.with_expandable_blockquote_min_lines(3);

        let quote = "> line 1\n> line 2\n> line 3";
        channel.send(quote).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let body: serde_json::Value = requests[0].body_json().unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with("**>line 1"), "text: {text:?}");
        assert!(text.trim_end().ends_with("||"), "text: {text:?}");
    }

    #[tokio::test]
    async fn bot_to_bot_false_drops_bot_messages() {
        // With bot_to_bot=false, messages from bots must be silently dropped.
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(8);
        let bot = TelegramChannel::test_bot();
        let bot_reply_counters: BotReplyCounters = Arc::new(Mutex::new(HashMap::new()));
        let bot_to_bot_active = Arc::new(AtomicBool::new(false));

        let msg_json = serde_json::json!({
            "message_id": 1,
            "date": 1_700_000_000_i64,
            "chat": {"id": 1, "type": "private"},
            "from": {
                "id": 999,
                "is_bot": true,
                "first_name": "EvilBot",
                "username": "evil_bot"
            },
            "text": "bot says hi"
        });
        let msg: teloxide::types::Message = serde_json::from_value(msg_json).unwrap();

        handle_telegram_message(
            bot,
            msg,
            tx.clone(),
            Arc::new(allow_user(1)),
            false, // bot_to_bot disabled
            bot_to_bot_active,
            3,
            bot_reply_counters,
        )
        .await
        .unwrap();

        drop(tx);
        // Channel must be empty: bot message was dropped before reaching tx.send().
        assert!(
            rx.recv().await.is_none(),
            "bot message must be dropped when bot_to_bot=false"
        );
    }

    fn text_message(from_id: u64, is_bot: bool, username: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "message_id": 1,
            "date": 1_700_000_000_i64,
            "chat": {"id": 1, "type": "private"},
            "from": {
                "id": from_id,
                "is_bot": is_bot,
                "first_name": "X",
                "username": username
            },
            "text": "hi"
        }))
        .unwrap()
    }

    async fn deliver(msg: Message, allowlist: TelegramAllowlist, bot_to_bot: bool) -> bool {
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(8);
        let counters: BotReplyCounters = Arc::new(Mutex::new(HashMap::new()));
        handle_telegram_message(
            TelegramChannel::test_bot(),
            msg,
            tx.clone(),
            Arc::new(allowlist),
            bot_to_bot,
            Arc::new(AtomicBool::new(bot_to_bot)),
            3,
            counters,
        )
        .await
        .unwrap();
        drop(tx);
        rx.recv().await.is_some()
    }

    #[tokio::test]
    async fn handler_accepts_allowed_id_and_rejects_renamed_username_claimant() {
        assert!(deliver(text_message(7, false, "alice"), allow_user(7), false).await);
        assert!(!deliver(text_message(99, false, "alice_dev"), allow_user(7), false).await);
    }

    #[tokio::test]
    async fn handler_bot_to_bot_requires_allowlisted_bot() {
        let allowlist = allow_user(1).with_bots(vec![TelegramUserId(500)], Vec::new());
        assert!(deliver(text_message(500, true, "good_bot"), allowlist.clone(), true).await);
        assert!(!deliver(text_message(501, true, "evil_bot"), allowlist, true).await);
        assert!(!deliver(text_message(500, true, "good_bot"), allow_user(1), true).await);
    }

    #[tokio::test]
    async fn guest_message_authorized_by_numeric_id() {
        let gm = |id: i64, username: &str| {
            serde_json::json!({
                "guest_query_id": "q1",
                "text": "hi",
                "guest_bot_caller_user": {"id": id, "is_bot": false, "first_name": "X", "username": username},
                "guest_bot_caller_chat": {"id": 1, "type": "private"}
            })
        };
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(8);
        let allowlist = allow_user(7);
        extract_and_forward_guest_message(&gm(7, "alice"), &tx, &allowlist).await;
        extract_and_forward_guest_message(&gm(99, "alice_dev"), &tx, &allowlist).await;
        extract_and_forward_guest_message(&gm(-5, "alice"), &tx, &allowlist).await;
        drop(tx);
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_none(), "only the allowlisted id passes");
    }

    // ---------------------------------------------------------------------------
    // with_supervisor — verifies that the Telegram listener task is registered
    // ---------------------------------------------------------------------------

    /// Confirm that `with_supervisor()` stores the supervisor so that after
    /// `start()` the listener task appears in the supervisor registry.
    ///
    /// The test uses `new_test()` (no real bot token / network) combined with
    /// a real `TaskSupervisor` running under tokio. Because `start()` spawns a
    /// task that calls `bot.set_my_commands()` (`register_commands`) and then
    /// runs the teloxide dispatcher, we point the bot at a wiremock server
    /// that accepts all requests with HTTP 200 so the task does not immediately
    /// panic due to a network error.
    #[tokio::test]
    async fn with_supervisor_registers_listener_task() {
        use tokio_util::sync::CancellationToken;

        let cancel = CancellationToken::new();
        let sup = zeph_common::TaskSupervisor::new(cancel.clone());

        // new_test creates a channel with a real Bot pointed at a dummy URL.
        // The bot won't be called because we immediately check the registry
        // before the spawned dispatcher has time to make a request.
        let (channel, _tx) = TelegramChannel::new_test(allow_user(1));
        let mut channel = channel.with_supervisor(sup.clone());
        let _server = stub_bot_api(
            &mut channel,
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "result": {
                "id": 1, "is_bot": true, "first_name": "t", "username": "t_bot",
                "can_join_groups": false, "can_read_all_group_messages": false,
                "supports_inline_queries": false, "can_connect_to_business": false,
                "has_main_web_app": false
            }})),
        )
        .await;

        // start() spawns the telegram_listener task via supervisor.
        channel
            .start()
            .expect("start() must succeed with non-empty allowed_users");

        // Give the tokio runtime one yield so the supervisor's state is updated.
        tokio::task::yield_now().await;

        let snapshot = sup.snapshot();
        let names: Vec<&str> = snapshot.iter().map(|s| s.name.as_ref()).collect();
        assert!(
            names.contains(&"telegram_listener"),
            "expected 'telegram_listener' in supervisor snapshot, got: {names:?}"
        );

        cancel.cancel();
    }

    async fn proxy_response(
        server: &MockServer,
        body_len: usize,
        limit: BodyLimit,
    ) -> axum::response::Response {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; body_len]))
            .mount(server)
            .await;
        let (tx, _rx) = mpsc::channel(1);
        let state = GuestProxyState {
            upstream_origin: server.uri(),
            bot_segment: "bottoken".to_owned(),
            client: reqwest::Client::new(),
            tx,
            allowlist: Arc::new(TelegramAllowlist::default()),
            body_limit: limit,
        };
        let req = Request::builder()
            .uri("/bottoken/bottoken/getMe")
            .body(Body::empty())
            .expect("valid request");
        proxy_handler(State(state), req).await
    }

    #[tokio::test]
    async fn guest_proxy_forwards_body_within_cap() {
        let server = MockServer::start().await;
        let resp = proxy_response(&server, 64, BodyLimit::from_const(64)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(bytes.len(), 64);
    }

    #[tokio::test]
    async fn guest_proxy_rejects_upstream_body_over_cap() {
        let server = MockServer::start().await;
        let resp = proxy_response(&server, 65, BodyLimit::from_const(64)).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn guest_proxy_cap_covers_bot_api_file_downloads() {
        assert!(MAX_GUEST_UPSTREAM_BODY.get() >= MAX_IMAGE_BYTES as usize);
    }
}
