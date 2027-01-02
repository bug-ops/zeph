// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![cfg_attr(
    not(test),
    expect(
        clippy::wildcard_imports,
        reason = "This adapter maps many ACP schema types; the wildcard keeps protocol conversion code readable."
    )
)]
use acp::v1::schema::*;
use agent_client_protocol as acp;
use zeph_common::text::xml_escape;
use zeph_config::{AcpAutoApproveLevel, AcpTemperaturePreset};

use zeph_core::LoopbackEvent;
use zeph_core::channel::StatusUpdate;

use super::SessionDefaultModel;

/// Returns `true` if `text` looks like a raw tool-use marker that should not be
/// forwarded to the IDE (e.g. `[tool_use: bash (toolu_abc123)]`).
pub(super) fn is_tool_use_marker(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("[tool_use:") && trimmed.ends_with(']')
}

pub(super) fn mime_to_ext(mime: &str) -> &str {
    match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

pub(super) fn tool_kind_from_name(name: &str) -> ToolKind {
    match name {
        "bash" | "shell" => ToolKind::Execute,
        "read_file" => ToolKind::Read,
        "write_file" => ToolKind::Edit,
        "list_directory" | "find_path" | "search" | "search_code" | "grep" | "find" | "glob" => {
            ToolKind::Search
        }
        "web_scrape" | "fetch" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// Build a `Meta` map carrying the current model name under the `"currentModel"` key.
pub(super) fn model_meta(model: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "currentModel".to_owned(),
        serde_json::Value::String(model.to_owned()),
    );
    map
}

/// Meta that clears the current model a client holds: the session has returned to routing.
pub(super) fn routed_model_meta() -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert("currentModel".to_owned(), serde_json::Value::Null);
    map
}

pub(super) const DEFAULT_MODE_ID: &str = "code";

/// MIME type used by Zed IDE to deliver LSP diagnostics as embedded resource blocks.
pub(super) const DIAGNOSTICS_MIME_TYPE: &str = "application/vnd.zed.diagnostics+json";

/// Deserialize Zed LSP diagnostics JSON and append a formatted `<diagnostics>` block to `out`.
///
/// Each entry is rendered as `file:line: [SEVERITY] message`.
/// On parse error the block is emitted empty to avoid injecting untrusted raw JSON into the prompt.
pub(super) fn format_diagnostics_block(json: &str, out: &mut String) {
    #[derive(serde::Deserialize)]
    struct DiagEntry {
        path: Option<String>,
        row: Option<u32>,
        severity: Option<String>,
        message: Option<String>,
    }

    out.push_str("<diagnostics>\n");
    match serde_json::from_str::<Vec<DiagEntry>>(json) {
        Ok(entries) => {
            for entry in entries {
                let path = entry
                    .path
                    .as_deref()
                    .map_or_else(|| "<unknown>".to_owned(), xml_escape);
                let row = entry.row.map_or_else(|| "?".to_owned(), |r| r.to_string());
                let sev = entry
                    .severity
                    .as_deref()
                    .map_or_else(|| "?".to_owned(), xml_escape);
                let msg = entry
                    .message
                    .as_deref()
                    .map_or_else(String::new, xml_escape);
                out.push_str(&path);
                out.push(':');
                out.push_str(&row);
                out.push_str(": [");
                out.push_str(&sev);
                out.push_str("] ");
                out.push_str(&msg);
                out.push('\n');
            }
        }
        Err(e) => {
            tracing::debug!(error = %e, "failed to parse diagnostics JSON — skipping");
        }
    }
    out.push_str("</diagnostics>");
}

pub(super) fn build_available_commands() -> Vec<AvailableCommand> {
    vec![
        AvailableCommand::new("help", "Show available commands"),
        AvailableCommand::new("model", "Switch the active model").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("model id")),
        ),
        AvailableCommand::new("mode", "Switch session mode (code/architect/ask)").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                "code | architect | ask",
            )),
        ),
        AvailableCommand::new("compact", "Summarize and compact context"),
        AvailableCommand::new("review", "Review recent changes (read-only)").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("path (optional)")),
        ),
    ]
}

pub(super) fn available_session_modes() -> Vec<SessionMode> {
    vec![
        SessionMode::new("code", "Code").description("Write and edit code, execute tools"),
        SessionMode::new("architect", "Architect")
            .description("Design and plan without writing code"),
        SessionMode::new("ask", "Ask")
            .description("Answer questions without code changes or tools"),
    ]
}

pub(super) fn build_mode_state(current_mode_id: &SessionModeId) -> SessionModeState {
    SessionModeState::new(current_mode_id.clone(), available_session_modes())
}

/// Value of the `model` option while the agent's own provider serves a session.
pub(super) const ROUTED_MODEL_VALUE: &str = "auto";

/// Build all session config options: model selector, model parameters, thinking toggle, and
/// auto-approve level.
///
/// `current_model` is the selected model key. With none selected, `default_model` decides what is
/// shown: the first model, or [`ROUTED_MODEL_VALUE`] for a routed session, which has no single
/// model to tune and so no `temperature` option.
/// `thinking_enabled`, `auto_approve`, and `temperature_preset` reflect the current per-session
/// values. The `temperature` option (category `model_config`) is only advertised alongside the
/// `model` selector since both require the provider factory / `available_models` machinery.
pub(super) fn build_config_options(
    available_models: &[String],
    current_model: Option<&str>,
    default_model: SessionDefaultModel,
    thinking_enabled: bool,
    auto_approve: AcpAutoApproveLevel,
    auto_approve_ceiling: AcpAutoApproveLevel,
    temperature_preset: AcpTemperaturePreset,
) -> Vec<SessionConfigOption> {
    let mut opts = Vec::new();

    if let Some(first_model) = available_models.first() {
        let routable = default_model == SessionDefaultModel::AgentProvider;
        let routed = current_model.is_none() && routable;
        let current_value = if routed {
            ROUTED_MODEL_VALUE
        } else {
            current_model.unwrap_or(first_model)
        }
        .to_owned();
        let model_options: Vec<SessionConfigSelectOption> = routable
            .then(|| {
                SessionConfigSelectOption::new(
                    ROUTED_MODEL_VALUE.to_owned(),
                    "Auto (routing)".to_owned(),
                )
            })
            .into_iter()
            .chain(
                available_models
                    .iter()
                    .map(|m| SessionConfigSelectOption::new(m.clone(), m.clone())),
            )
            .collect();
        opts.push(
            SessionConfigOption::select("model", "Model", current_value, model_options)
                .category(SessionConfigOptionCategory::Model),
        );
        if !routed {
            opts.push(
                SessionConfigOption::select(
                    "temperature",
                    "Temperature",
                    temperature_preset.as_str().to_owned(),
                    vec![
                        SessionConfigSelectOption::new("precise".to_owned(), "Precise".to_owned()),
                        SessionConfigSelectOption::new(
                            "balanced".to_owned(),
                            "Balanced".to_owned(),
                        ),
                        SessionConfigSelectOption::new(
                            "creative".to_owned(),
                            "Creative".to_owned(),
                        ),
                    ],
                )
                .category(SessionConfigOptionCategory::ModelConfig),
            );
        }
    }

    let thinking_value = if thinking_enabled { "on" } else { "off" };
    opts.push(
        SessionConfigOption::select(
            "thinking",
            "Extended Thinking",
            thinking_value.to_owned(),
            vec![
                SessionConfigSelectOption::new("off".to_owned(), "Off".to_owned()),
                SessionConfigSelectOption::new("on".to_owned(), "On".to_owned()),
            ],
        )
        .category(SessionConfigOptionCategory::ThoughtLevel),
    );

    let approve_options = [
        (AcpAutoApproveLevel::Suggest, "Suggest"),
        (AcpAutoApproveLevel::AutoEdit, "Auto-Edit"),
        (AcpAutoApproveLevel::FullAuto, "Full Auto"),
    ]
    .into_iter()
    .filter(|(level, _)| *level <= auto_approve_ceiling)
    .map(|(level, name)| SessionConfigSelectOption::new(level.as_str().to_owned(), name.to_owned()))
    .collect::<Vec<_>>();
    opts.push(
        SessionConfigOption::select(
            "auto_approve",
            "Auto-Approve",
            auto_approve.min(auto_approve_ceiling).as_str().to_owned(),
            approve_options,
        )
        .category(SessionConfigOptionCategory::Other("behavior".to_owned())),
    );

    opts
}

fn tool_start_to_updates(data: zeph_core::ToolStartData) -> Vec<SessionUpdate> {
    let tool_name = data.tool_name;
    let tool_call_id = data.tool_call_id.as_str().to_owned();
    let params = data.params;
    let parent_tool_use_id = data.parent_tool_use_id;
    let started_at = data.started_at;
    // Derive a human-readable title from params when available.
    // For bash: use the command string (truncated). For others: fall back to tool_name.
    let title = params
        .as_ref()
        .and_then(|p| {
            p.get("command")
                .or_else(|| p.get("path"))
                .or_else(|| p.get("url"))
        })
        .and_then(|v| v.as_str())
        .map_or_else(
            || tool_name.to_string(),
            |s| {
                const MAX_CHARS: usize = 120;
                if s.chars().count() > MAX_CHARS {
                    let truncated: String = s.chars().take(MAX_CHARS).collect();
                    format!("{truncated}…")
                } else {
                    s.to_owned()
                }
            },
        );
    let kind = tool_kind_from_name(tool_name.as_str());
    let mut tool_call = ToolCall::new(tool_call_id.clone(), title)
        .kind(kind)
        .status(ToolCallStatus::InProgress);
    if let Some(ref p) = params
        && kind == ToolKind::Read
        && let Some(loc) = p
            .get("file_path")
            .or_else(|| p.get("path"))
            .and_then(|v| v.as_str())
    {
        tool_call = tool_call.locations(vec![ToolCallLocation::new(std::path::PathBuf::from(loc))]);
    }
    if let Some(p) = params {
        tool_call = tool_call.raw_input(p);
    }
    // For execute-kind tools, register a display-only terminal keyed by tool_call_id.
    // This follows the Zed _meta extension pattern: terminal_info creates the terminal
    // widget in the ACP thread panel; the final update replaces it with the output as text.
    let mut meta = serde_json::Map::new();
    if kind == ToolKind::Execute {
        meta.insert(
            "terminal_info".to_owned(),
            serde_json::json!({ "terminal_id": tool_call_id.clone() }),
        );
        tool_call = tool_call.content(vec![ToolCallContent::Terminal(Terminal::new(
            tool_call_id.clone(),
        ))]);
    }
    let mut claude_code = serde_json::Map::new();
    claude_code.insert(
        "toolName".to_owned(),
        serde_json::Value::String(tool_name.to_string()),
    );
    // Record ISO 8601 start time so clients can compute elapsed duration.
    let started_at_iso = {
        let elapsed = started_at.elapsed();
        let now = std::time::SystemTime::now();
        let ts = now.checked_sub(elapsed).unwrap_or(now);
        chrono::DateTime::<chrono::Utc>::from(ts).to_rfc3339()
    };
    claude_code.insert(
        "startedAt".to_owned(),
        serde_json::Value::String(started_at_iso),
    );
    if let Some(parent_id) = parent_tool_use_id {
        claude_code.insert(
            "parentToolUseId".to_owned(),
            serde_json::Value::String(parent_id),
        );
    }
    meta.insert(
        "claudeCode".to_owned(),
        serde_json::Value::Object(claude_code),
    );
    tool_call = tool_call.meta(meta);
    vec![SessionUpdate::ToolCall(tool_call)]
}

#[expect(
    clippy::too_many_arguments,
    reason = "function with many required inputs; a *Params struct would be more verbose without simplifying the call site"
)]
fn final_tool_update(
    tool_call_id: String,
    display: String,
    diff: Option<zeph_core::DiffData>,
    tool_name: &zeph_tools::ToolName,
    elapsed_ms: Option<u64>,
    parent_tool_use_id: Option<String>,
    status: ToolCallStatus,
    acp_locations: Vec<ToolCallLocation>,
) -> SessionUpdate {
    let mut content = vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
        display,
    )))];
    if let Some(d) = diff {
        let acp_diff = Diff::new(std::path::PathBuf::from(&d.file_path), d.new_content)
            .old_text(d.old_content);
        content.push(ToolCallContent::Diff(acp_diff));
    }
    let mut fields = ToolCallUpdateFields::new().status(status).content(content);
    if !acp_locations.is_empty() {
        fields = fields.locations(acp_locations);
    }
    let mut meta = serde_json::Map::new();
    let mut cc = serde_json::Map::new();
    cc.insert(
        "toolName".to_owned(),
        serde_json::Value::String(tool_name.to_string()),
    );
    if let Some(ms) = elapsed_ms {
        cc.insert("elapsedMs".to_owned(), serde_json::Value::Number(ms.into()));
    }
    if let Some(parent_id) = parent_tool_use_id {
        cc.insert(
            "parentToolUseId".to_owned(),
            serde_json::Value::String(parent_id),
        );
    }
    meta.insert("claudeCode".to_owned(), serde_json::Value::Object(cc));
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tool_call_id, fields).meta(meta))
}

fn tool_output_to_updates(data: zeph_core::ToolOutputData) -> Vec<SessionUpdate> {
    let tool_name = data.tool_name;
    let display = data.display;
    let diff = data.diff;
    let locations = data.locations;
    let tool_call_id = data.tool_call_id.as_str().to_owned();
    let is_error = data.status.is_failure();
    let parent_tool_use_id = data.parent_tool_use_id;
    let raw_response = data.raw_response;
    let started_at = data.started_at;
    let elapsed_ms: Option<u64> =
        started_at.map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
    let acp_locations: Vec<ToolCallLocation> = locations
        .unwrap_or_default()
        .into_iter()
        .map(|p| ToolCallLocation::new(std::path::PathBuf::from(p)))
        .collect();

    let status = if is_error {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };

    // Build intermediate tool_call_update with toolResponse when raw_response is present.
    // This update has no status — it only carries the structured response payload.
    let response_update = raw_response.map(|resp| {
        let mut resp_meta = serde_json::Map::new();
        let mut cc = serde_json::Map::new();
        cc.insert(
            "toolName".to_owned(),
            serde_json::Value::String(tool_name.to_string()),
        );
        cc.insert("toolResponse".to_owned(), resp);
        if let Some(ref parent_id) = parent_tool_use_id {
            cc.insert(
                "parentToolUseId".to_owned(),
                serde_json::Value::String(parent_id.clone()),
            );
        }
        resp_meta.insert("claudeCode".to_owned(), serde_json::Value::Object(cc));
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(tool_call_id.clone(), ToolCallUpdateFields::new()).meta(resp_meta),
        )
    });

    let final_update = final_tool_update(
        tool_call_id,
        display,
        diff,
        &tool_name,
        elapsed_ms,
        parent_tool_use_id,
        status,
        acp_locations,
    );

    response_update.into_iter().chain([final_update]).collect()
}

pub(super) fn loopback_event_to_updates(event: LoopbackEvent) -> Vec<SessionUpdate> {
    match event {
        LoopbackEvent::Chunk(text) | LoopbackEvent::FullMessage(text)
            if text.is_empty() || is_tool_use_marker(&text) =>
        {
            vec![]
        }
        LoopbackEvent::Chunk(text) | LoopbackEvent::FullMessage(text) => {
            if text.is_empty() {
                vec![]
            } else {
                vec![SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    text.into(),
                ))]
            }
        }
        LoopbackEvent::Status(StatusUpdate::Clear) => vec![],
        LoopbackEvent::Status(StatusUpdate::Set(text)) => vec![
            SessionUpdate::AgentThoughtChunk(ContentChunk::new("\n".into())),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(text.into_string().into())),
        ],
        LoopbackEvent::ToolStart(data) => tool_start_to_updates(*data),
        LoopbackEvent::ToolOutput(data) => tool_output_to_updates(*data),
        LoopbackEvent::Flush => vec![],
        #[cfg(feature = "unstable-session-usage")]
        LoopbackEvent::Usage {
            usage,
            context_window,
            cost_cents,
        } => {
            let used = usage.input.saturating_add(usage.output);
            let mut update = UsageUpdate::new(used, context_window);
            if cost_cents > zeph_common::money::Cents::ZERO {
                update = update.cost(Cost::new(cost_cents.usd(), "USD"));
            }
            vec![
                SessionUpdate::UsageUpdate(update),
                SessionUpdate::TokenUsage(super::usage::token_usage_update(usage)),
            ]
        }
        #[cfg(not(feature = "unstable-session-usage"))]
        LoopbackEvent::Usage { .. } => vec![],
        LoopbackEvent::SessionTitle(title) => {
            vec![SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new().title(title),
            )]
        }
        LoopbackEvent::Plan(entries) => {
            let acp_entries = entries
                .into_iter()
                .map(|(content, status)| {
                    let acp_status = match status {
                        zeph_core::channel::PlanItemStatus::InProgress => {
                            PlanEntryStatus::InProgress
                        }
                        zeph_core::channel::PlanItemStatus::Completed => PlanEntryStatus::Completed,
                        _ => PlanEntryStatus::Pending,
                    };
                    PlanEntry::new(content, PlanEntryPriority::Medium, acp_status)
                })
                .collect();
            vec![SessionUpdate::Plan(Plan::new(acp_entries))]
        }
        LoopbackEvent::ThinkingChunk(text) if text.is_empty() => vec![],
        LoopbackEvent::ThinkingChunk(text) => {
            vec![SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                text.into(),
            ))]
        }
        // Stop hints are consumed directly in the prompt() loop and must not reach here.
        LoopbackEvent::Stop(_) => vec![],
        _ => vec![],
    }
}

#[cfg(test)]
mod tool_status_tests {
    use super::*;
    use zeph_core::ToolStatus;

    fn output(status: ToolStatus) -> zeph_core::ToolOutputData {
        zeph_core::ToolOutputData {
            tool_name: "bash".into(),
            display: "out".into(),
            diff: None,
            filter_stats: None,
            kept_lines: None,
            locations: None,
            tool_call_id: zeph_common::ToolExecutionId::generate(),
            status,
            terminal_id: None,
            parent_tool_use_id: None,
            raw_response: None,
            started_at: None,
        }
    }

    fn final_status(status: ToolStatus) -> Option<ToolCallStatus> {
        tool_output_to_updates(output(status))
            .into_iter()
            .find_map(|u| match u {
                SessionUpdate::ToolCallUpdate(update) => update.fields.status,
                _ => None,
            })
    }

    /// The client's terminal is released by then and was never embedded, so the output is the
    /// content of the call.
    #[test]
    fn final_update_of_an_ide_terminal_call_carries_the_output_as_text() {
        let mut data = output(ToolStatus::from_exit_code(7));
        data.display = "[exit 7]\nboom".into();
        data.terminal_id = Some("term-1".into());

        let updates = tool_output_to_updates(data);

        let [SessionUpdate::ToolCallUpdate(update)] = updates.as_slice() else {
            panic!("expected one update, got {updates:?}");
        };
        assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
        let content = update.fields.content.as_deref().unwrap_or_default();
        let [ToolCallContent::Content(block)] = content else {
            panic!("expected text content, got {content:?}");
        };
        let ContentBlock::Text(text) = &block.content else {
            panic!("expected a text block, got {block:?}");
        };
        assert_eq!(text.text, "[exit 7]\nboom");
        let meta = update.meta.as_ref().expect("meta");
        assert!(!meta.contains_key("terminal_exit"), "no made-up exit code");
    }

    #[test]
    fn non_zero_exit_and_failed_report_failed() {
        assert_eq!(
            final_status(ToolStatus::from_exit_code(3)),
            Some(ToolCallStatus::Failed)
        );
        assert_eq!(
            final_status(ToolStatus::Failed),
            Some(ToolCallStatus::Failed)
        );
        assert_eq!(
            final_status(ToolStatus::Success),
            Some(ToolCallStatus::Completed)
        );
    }
}

#[cfg(test)]
mod status_wire_tests {
    use super::*;

    #[test]
    fn status_clear_sends_no_client_update() {
        assert_eq!(
            loopback_event_to_updates(LoopbackEvent::Status(StatusUpdate::Clear)).len(),
            0
        );
    }

    #[test]
    fn status_text_sends_client_updates() {
        assert_eq!(
            loopback_event_to_updates(LoopbackEvent::Status(StatusUpdate::Set(
                zeph_core::channel::StatusText::new("working").unwrap()
            )))
            .len(),
            2
        );
    }
}

#[cfg(all(test, feature = "unstable-session-usage"))]
mod usage_cost_wire_tests {
    use super::*;
    use zeph_common::money::Cents;
    use zeph_core::channel::TokenUsage;

    fn usage_update(cost_cents: Cents) -> UsageUpdate {
        let usage = TokenUsage {
            input: 100_000,
            output: 50_000,
            ..TokenUsage::default()
        };
        let updates = loopback_event_to_updates(LoopbackEvent::Usage {
            usage,
            context_window: 128_000,
            cost_cents,
        });
        match updates.into_iter().next() {
            Some(SessionUpdate::UsageUpdate(update)) => update,
            other => panic!("expected UsageUpdate, got {other:?}"),
        }
    }

    #[test]
    fn usage_update_carries_cost_when_nonzero() {
        let update = usage_update(Cents::new(70.0));
        let cost = update.cost.expect("cost must be forwarded");
        assert!((cost.amount - 0.7).abs() < 1e-9);
        assert_eq!(cost.currency, "USD");
    }

    #[test]
    fn usage_update_omits_cost_when_zero() {
        assert!(usage_update(Cents::ZERO).cost.is_none());
    }
}
