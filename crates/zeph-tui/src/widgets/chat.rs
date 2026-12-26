// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, MessageRole, RenderCache, RenderCacheKey, content_hash};
use crate::highlight::SYNTAX_HIGHLIGHTER;
use crate::hyperlink;
use crate::theme::Theme;
use crate::widgets::spinner::breeze_frame;
use crate::widgets::tool_view::{ToolDensity, ToolKind, ToolStatus};

/// A markdown link extracted during rendering: visible display text and target URL.
#[derive(Clone, Debug)]
pub struct MdLink {
    pub text: String,
    pub url: String,
}

/// Marks whether a rendered line belongs to a fenced code block.
///
/// Used by the wrap loop to apply the surface background and right-pad code block
/// rows to the full available width, distinguishing them from normal prose lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineKind {
    Normal,
    CodeBlock,
}

/// Returns the maximum scroll offset for the rendered content.
pub fn render(app: &mut App, frame: &mut Frame, area: Rect, cache: &mut RenderCache) -> usize {
    if area.width == 0 || area.height == 0 {
        return 0;
    }

    let theme = &app.theme;
    // No border: full area height is usable content (+2 rows vs bordered).
    let inner_height = area.height as usize;
    // No border: only the 2-col accent prefix ("▎ ") is subtracted (+2 cols vs bordered).
    let wrap_width = area.width.saturating_sub(2) as usize;

    // Use visible_messages() to support subagent transcript view.
    let messages = app.visible_messages();
    let truncation_info = app.transcript_truncation_info();

    let flash_enabled = app.motion != zeph_config::Motion::Off && app.delights.completion_flash;
    let flash_groups = if flash_enabled {
        app.sessions.current().flash.active_set(app.anim_tick())
    } else {
        std::collections::HashSet::new()
    };
    let flash_style = app.theme.tool_accent;

    // While transcript search (Ctrl+F, issue #6023) is active, bypass the render cache
    // so highlight spans always reflect the current query, and thread the match set
    // through for span-splitting. `TranscriptHighlight` borrows the query/matches for
    // the duration of this call only — no state is stored beyond this frame.
    let search_query_lower = app
        .transcript_search
        .as_ref()
        .map(|s| s.query_lower().to_owned());
    let search_matches = app
        .transcript_search
        .as_ref()
        .map_or_default(|s| s.matches.clone());
    let highlight = search_query_lower.as_deref().and_then(|q| {
        (!q.is_empty()).then_some(TranscriptHighlight {
            query_lower: q,
            matches: &search_matches,
        })
    });

    let (mut lines, all_md_links, _message_line_starts) = collect_message_lines_from(
        &messages,
        truncation_info.as_deref(),
        cache,
        area.width,
        wrap_width,
        theme,
        app.tool_expanded(),
        app.tool_density(),
        app.show_source_labels(),
        usize::try_from(app.throbber_state().index().rem_euclid(6)).unwrap_or(0),
        app.is_ascii_only(),
        app.theme_generation(),
        &flash_groups,
        flash_style,
        highlight.as_ref(),
    );

    let total = lines.len();

    if total < inner_height {
        let padding = inner_height - total;
        let mut padded = vec![Line::default(); padding];
        padded.append(&mut lines);
        lines = padded;
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_height);
    let effective_offset = app.scroll_offset().min(max_scroll);
    let scroll = max_scroll - effective_offset;

    let paragraph = Paragraph::new(lines)
        .block(Block::default())
        .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0));

    frame.render_widget(paragraph, area);

    app.set_hyperlinks(hyperlink::collect_from_buffer_with_md_links(
        frame.buffer_mut(),
        area,
        &all_md_links,
    ));

    if total > inner_height {
        render_scrollbar(
            frame,
            area,
            inner_height,
            total,
            scroll,
            effective_offset,
            max_scroll,
        );
    }

    max_scroll
}

/// A frozen, borrowed view of the active transcript search (issue #6023) passed into
/// [`collect_message_lines_from`] for highlight span-splitting. Built fresh from
/// `App.transcript_search` on every call to [`render`] — no state is retained beyond
/// the current frame.
pub(crate) struct TranscriptHighlight<'a> {
    /// The already-lowercased search query (lowercased once by the caller, not
    /// per-message — see `TranscriptSearchState::query_lower`).
    pub query_lower: &'a str,
    /// Original message indices (into the slice passed to `collect_message_lines_from`)
    /// that matched the query.
    pub matches: &'a [usize],
}

impl TranscriptHighlight<'_> {
    fn is_match(&self, idx: usize) -> bool {
        self.matches.contains(&idx)
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type; keeps ordered steps together because they share state and control flow"
)] // function with many required inputs; a *Params struct would be more verbose without simplifying the call site
fn collect_message_lines_from(
    messages: &[crate::app::ChatMessage],
    truncation_info: Option<&str>,
    cache: &mut RenderCache,
    terminal_width: u16,
    wrap_width: usize,
    theme: &Theme,
    tool_expanded: bool,
    tool_density: ToolDensity,
    show_labels: bool,
    throbber_idx: usize,
    ascii: bool,
    theme_generation: u64,
    flash_groups: &std::collections::HashSet<usize>,
    flash_style: ratatui::style::Style,
    search: Option<&TranscriptHighlight<'_>>,
) -> (Vec<Line<'static>>, Vec<MdLink>, Vec<usize>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut all_md_links: Vec<MdLink> = Vec::new();
    // First rendered line index of each original message, parallel to `messages`.
    // Grouped tool-cell members (see `MessageGroup::Grouped`) all share their group's
    // start line, since they render as one folded visual block.
    let mut message_line_starts: Vec<usize> = vec![0; messages.len()];

    // Show truncation marker at the top when transcript was truncated (W4).
    if let Some(info) = truncation_info {
        lines.push(Line::from(Span::styled(
            format!("  {info}"),
            theme.system_message,
        )));
        lines.push(Line::default());
    }

    let mut prev_role: Option<MessageRole> = None;
    let groups = group_messages(messages);

    for (group_pos, group) in groups.iter().enumerate() {
        match group {
            MessageGroup::Single { idx, msg } => {
                if let Some(start) = message_line_starts.get_mut(*idx) {
                    *start = lines.len();
                }
                let accent = match msg.role {
                    MessageRole::User => theme.user_message,
                    MessageRole::Assistant => theme.assistant_accent,
                    MessageRole::Tool => theme.tool_accent,
                    MessageRole::System => theme.system_message,
                    MessageRole::Thinking => theme.thinking_message,
                };

                let role_changed = prev_role != Some(msg.role);
                if role_changed {
                    if group_pos > 0 {
                        lines.push(Line::default());
                    }
                    let role_label = match msg.role {
                        MessageRole::User => "You",
                        MessageRole::Assistant => "Agent",
                        MessageRole::Tool => "Tool",
                        MessageRole::System => "System",
                        MessageRole::Thinking => "Thinking",
                    };
                    let sep_text = format!("── {} {} ──", msg.timestamp, role_label);
                    lines.push(Line::from(Span::styled(sep_text, theme.turn_separator)));
                } else if group_pos > 0 {
                    lines.push(Line::default());
                }

                prev_role = Some(msg.role);

                let cache_key = RenderCacheKey {
                    content_hash: content_hash(&msg.content),
                    terminal_width,
                    tool_expanded,
                    tool_density,
                    show_labels,
                    theme_generation,
                };

                // All messages (including streaming) use the render cache. For streaming
                // messages the cache key includes content_hash, so a new chunk causes a
                // cache miss and triggers re-render; unchanged content reuses the cached
                // result, eliminating redundant pulldown-cmark + tree-sitter work every frame.
                //
                // Note: tool messages with streaming=true use throbber_idx for the braille
                // spinner. Between content chunks the spinner freezes, but tool output
                // typically arrives in one batch, making this trade-off acceptable.
                //
                // While transcript search is active, the cache is bypassed only for
                // messages that actually match the query (NFR-001/SC-003 — a
                // transcript-wide bypass would reintroduce full markdown/tree-sitter
                // reparsing for every message on every redraw while search is open, the
                // exact cost `RenderCache` exists to eliminate; matched messages must
                // still bypass so a stale plain-rendered cache entry can never be reused
                // in place of the highlighted variant under the same `RenderCacheKey`).
                let (msg_lines, msg_md_links) = if search.is_some_and(|hl| hl.is_match(*idx)) {
                    render_message_lines(
                        msg,
                        tool_expanded,
                        tool_density,
                        throbber_idx,
                        ascii,
                        theme,
                        wrap_width,
                        show_labels,
                    )
                } else if let Some((cached_lines, cached_links)) = cache.get(*idx, &cache_key) {
                    (cached_lines.to_vec(), cached_links.to_vec())
                } else {
                    let (rendered, extracted) = render_message_lines(
                        msg,
                        tool_expanded,
                        tool_density,
                        throbber_idx,
                        ascii,
                        theme,
                        wrap_width,
                        show_labels,
                    );
                    cache.put(*idx, cache_key, rendered.clone(), extracted.clone());
                    (rendered, extracted)
                };

                all_md_links.extend(msg_md_links);

                let msg_lines = match search {
                    Some(hl) if hl.is_match(*idx) => {
                        highlight_matches_in_lines(msg_lines, hl.query_lower, theme.highlight)
                    }
                    _ => msg_lines,
                };

                let is_user = msg.role == MessageRole::User;
                let user_bg = theme.user_message_bg;
                let flash_active = flash_groups.contains(idx);

                for mut line in msg_lines {
                    if flash_active {
                        patch_flash_style(&mut line, flash_style);
                    }
                    if is_user {
                        line.spans.insert(0, Span::styled("\u{258e} ", accent));
                        for span in &mut line.spans {
                            span.style = span.style.bg(user_bg);
                        }
                    } else {
                        line.spans.insert(0, Span::raw("  "));
                    }
                    lines.push(line);
                }
            }
            MessageGroup::Grouped {
                kind,
                start_idx,
                members,
            } => {
                // Grouped members render as one folded cell — every member's original
                // index shares the same anchor line (the group's start), since that is
                // the closest visible anchor for a match inside any one of them.
                for start in message_line_starts
                    .iter_mut()
                    .skip(*start_idx)
                    .take(members.len())
                {
                    *start = lines.len();
                }
                let role_changed = prev_role != Some(MessageRole::Tool);
                if role_changed {
                    if group_pos > 0 {
                        lines.push(Line::default());
                    }
                    // invariant: group_messages guarantees len >= 2
                    if let Some(first) = members.first() {
                        let sep_text = format!("── {} Tool ──", first.timestamp);
                        lines.push(Line::from(Span::styled(sep_text, theme.turn_separator)));
                    }
                } else if group_pos > 0 {
                    lines.push(Line::default());
                }

                prev_role = Some(MessageRole::Tool);

                // XOR hash seeded with group size to prevent cancellation when two
                // members have identical content (a ^ a == 0 collapses without seed).
                let group_hash = members.iter().fold(members.len() as u64, |acc, m| {
                    acc ^ content_hash(&m.content)
                });
                let cache_key = RenderCacheKey {
                    content_hash: group_hash,
                    terminal_width,
                    tool_expanded,
                    tool_density,
                    show_labels,
                    theme_generation,
                };

                let group_lines: Vec<Line<'static>> = if let Some((cached_lines, _)) =
                    cache.get(*start_idx, &cache_key)
                {
                    cached_lines.to_vec()
                } else {
                    let rendered =
                        render_grouped_tool_cell(*kind, members, tool_density, theme, wrap_width);
                    cache.put(*start_idx, cache_key, rendered.clone(), Vec::new());
                    rendered
                };

                let flash_active = flash_groups.contains(start_idx);
                for mut line in group_lines {
                    if flash_active {
                        patch_flash_style(&mut line, flash_style);
                    }
                    line.spans.insert(0, Span::raw("  "));
                    lines.push(line);
                }
            }
        }
    }
    (lines, all_md_links, message_line_starts)
}

/// Patch every span in `line` with `flash_style`, used to highlight a just-completed
/// tool message/group for the duration of its flash window (see `App::maybe_flash_completed_group`).
fn patch_flash_style(line: &mut Line<'static>, flash_style: Style) {
    for span in &mut line.spans {
        span.style = span.style.patch(flash_style);
    }
}

/// Split matching substrings out of `lines` into their own [`Span`]s styled with
/// `highlight_style`, using the same span-splitting technique `SyntaxHighlighter` uses
/// for token spans (`highlight.rs`). Matching is case-insensitive against `query_lower`
/// (already lowercased once by the caller — see `TranscriptHighlight::query_lower`).
fn highlight_matches_in_lines(
    lines: Vec<Line<'static>>,
    query_lower: &str,
    highlight_style: Style,
) -> Vec<Line<'static>> {
    if query_lower.is_empty() {
        return lines;
    }
    let query_chars: Vec<char> = query_lower.chars().collect();
    lines
        .into_iter()
        .map(|line| {
            let spans = line
                .spans
                .into_iter()
                .flat_map(|span| highlight_span(span, &query_chars, highlight_style))
                .collect::<Vec<_>>();
            Line::from(spans)
        })
        .collect()
}

/// Case-insensitive substring highlighter for one span.
///
/// Slices `span.content` only at byte offsets sourced from its own `char_indices()`, so
/// every produced sub-slice is guaranteed to land on a char boundary — this cannot panic
/// regardless of query or content. Matching compares each candidate char's
/// [`char::to_lowercase`] iterator against the query char's, which correctly handles the
/// rare one-to-many lowercasing case (e.g. `İ` → `i̇`) without needing to align byte
/// lengths between a lowercased copy and the original string.
fn highlight_span(
    span: Span<'static>,
    query_chars: &[char],
    highlight_style: Style,
) -> Vec<Span<'static>> {
    if query_chars.is_empty() {
        return vec![span];
    }
    let content = span.content.as_ref();
    let positions: Vec<(usize, char)> = content.char_indices().collect();
    let n = positions.len();
    let qlen = query_chars.len();
    if n < qlen {
        return vec![span];
    }

    let mut out = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i + qlen <= n {
        let match_start = positions
            .get(i..i + qlen)
            .filter(|window| {
                window
                    .iter()
                    .zip(query_chars)
                    .all(|((_, c), query)| c.to_lowercase().eq(query.to_lowercase()))
            })
            .and_then(|window| window.first())
            .map(|&(byte, _)| byte);
        if let Some(match_start) = match_start {
            let match_end = positions
                .get(i + qlen)
                .map_or(content.len(), |(byte, _)| *byte);
            if match_start > seg_start {
                out.push(Span::styled(
                    content
                        .get(seg_start..match_start)
                        .unwrap_or_default()
                        .to_string(),
                    span.style,
                ));
            }
            out.push(Span::styled(
                content
                    .get(match_start..match_end)
                    .unwrap_or_default()
                    .to_string(),
                span.style.patch(highlight_style),
            ));
            seg_start = match_end;
            i += qlen;
        } else {
            i += 1;
        }
    }
    if seg_start < content.len() {
        out.push(Span::styled(
            content.get(seg_start..).unwrap_or_default().to_string(),
            span.style,
        ));
    }
    if out.is_empty() {
        out.push(Span::styled(content.to_string(), span.style));
    }
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)] // structured inputs; a Params struct would not reduce complexity
fn render_message_lines(
    msg: &crate::app::ChatMessage,
    tool_expanded: bool,
    tool_density: ToolDensity,
    throbber_idx: usize,
    ascii: bool,
    theme: &Theme,
    wrap_width: usize,
    show_labels: bool,
) -> (Vec<Line<'static>>, Vec<MdLink>) {
    let mut lines = Vec::new();
    let md_links = if msg.role == MessageRole::Tool {
        render_tool_message(
            msg,
            tool_expanded,
            tool_density,
            throbber_idx,
            ascii,
            theme,
            wrap_width,
            show_labels,
            &mut lines,
        );
        Vec::new()
    } else {
        render_chat_message(
            msg,
            tool_expanded,
            theme,
            wrap_width,
            show_labels,
            &mut lines,
        )
    };
    (lines, md_links)
}

fn render_chat_message(
    msg: &crate::app::ChatMessage,
    tool_expanded: bool,
    theme: &Theme,
    wrap_width: usize,
    _show_labels: bool,
    lines: &mut Vec<Line<'static>>,
) -> Vec<MdLink> {
    let base_style = match msg.role {
        MessageRole::User => theme.user_message,
        MessageRole::Assistant => theme.assistant_message,
        MessageRole::System => theme.system_message,
        MessageRole::Thinking => theme.thinking_message,
        MessageRole::Tool => unreachable!(),
    };
    let prefix = "";

    let indent = " ".repeat(prefix.len());
    let is_assistant = msg.role == MessageRole::Assistant;

    // Collapsible paste block: show first PASTE_COLLAPSED_LINES lines and an
    // expand hint when the message was submitted from a multiline paste and the
    // global expand toggle is off. This reuses tool_expanded deliberately —
    // 'e' means "show full content" for all collapsible blocks (paste and tool output).
    if let Some(total_lines) = msg.paste_line_count
        && !tool_expanded
        && total_lines > PASTE_COLLAPSED_LINES
    {
        let content_lines: Vec<&str> = msg.content.lines().collect();
        let visible: Vec<&str> = content_lines
            .iter()
            .take(PASTE_COLLAPSED_LINES)
            .copied()
            .collect();
        let preview = visible.join("\n");
        let (styled_lines, md_links) = render_md(&preview, base_style, theme);
        for (i, (kind, spans)) in styled_lines.iter().enumerate() {
            let mut line_spans = Vec::with_capacity(spans.len() + 1);
            let pfx = if i == 0 {
                prefix.to_string()
            } else {
                indent.clone()
            };
            line_spans.push(Span::styled(pfx, base_style));
            line_spans.extend(spans.iter().cloned());
            let wrapped = wrap_spans(line_spans, wrap_width);
            let wrapped = pad_code_block_lines(wrapped, *kind, wrap_width, theme);
            lines.extend(wrapped);
        }
        let hidden = total_lines - PASTE_COLLAPSED_LINES;
        let dim = Style::default().add_modifier(Modifier::DIM);
        lines.push(Line::from(Span::styled(
            format!("[... {hidden} more lines — press e to expand]"),
            dim,
        )));
        return md_links;
    }

    let (styled_lines, md_links) = if is_assistant {
        render_with_thinking(&msg.content, base_style, theme)
    } else {
        render_md(&msg.content, base_style, theme)
    };

    for (i, (kind, spans)) in styled_lines.iter().enumerate() {
        let mut line_spans = Vec::with_capacity(spans.len() + 1);
        let pfx = if i == 0 {
            prefix.to_string()
        } else {
            indent.clone()
        };
        let pfx_style = match spans.first() {
            Some(first) if is_assistant => first.style,
            _ => base_style,
        };
        line_spans.push(Span::styled(pfx, pfx_style));
        line_spans.extend(spans.iter().cloned());

        let is_last_line = i == styled_lines.len() - 1;
        if msg.streaming && is_last_line {
            line_spans.push(Span::styled("\u{2502}".to_string(), theme.streaming_cursor));
        }

        // wrap first, then pad code block rows (cursor span already in line_spans above)
        let wrapped = wrap_spans(line_spans, wrap_width);
        let wrapped = pad_code_block_lines(wrapped, *kind, wrap_width, theme);
        lines.extend(wrapped);
    }

    if styled_lines.is_empty() {
        let mut pfx_spans = vec![Span::styled(prefix.to_string(), base_style)];
        if msg.streaming {
            pfx_spans.push(Span::styled("\u{2502}".to_string(), theme.streaming_cursor));
        }
        lines.extend(wrap_spans(pfx_spans, wrap_width));
    }

    md_links
}

fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    inner_height: usize,
    total: usize,
    scroll: usize,
    _effective_offset: usize,
    max_scroll: usize,
) {
    let track_height = inner_height;
    if track_height == 0 {
        return;
    }
    let thumb_size = (inner_height * track_height)
        .checked_div(total)
        .unwrap_or(track_height)
        .clamp(1, track_height);
    let thumb_pos = ((track_height - thumb_size) * scroll)
        .checked_div(max_scroll)
        .unwrap_or(0);
    let track_top = area.y + 1;
    let bar_x = area.x + area.width.saturating_sub(1);
    let dim = Style::default().fg(ratatui::style::Color::DarkGray);
    for row in 0..track_height {
        let ch = if row >= thumb_pos && row < thumb_pos + thumb_size {
            "\u{2502}"
        } else {
            " "
        };
        let row_y = u16::try_from(row).unwrap_or(u16::MAX);
        frame
            .buffer_mut()
            .set_string(bar_x, track_top + row_y, ch, dim);
    }
}

/// Number of lines shown in a collapsed paste block before the expand hint.
const PASTE_COLLAPSED_LINES: usize = 3;

/// Maximum sub-list entries shown per group in Inline density.
const GROUP_INLINE_CAP: usize = 8;

/// A contiguous run of groupable tool messages folded into one visual cell,
/// or a single message rendered individually.
#[derive(Debug)]
enum MessageGroup<'a> {
    /// A single message rendered normally.
    Single {
        idx: usize,
        msg: &'a crate::app::ChatMessage,
    },
    /// Two or more consecutive groupable tool messages of the same kind.
    Grouped {
        kind: ToolKind,
        /// Index of the first member, used as the cache slot.
        ///
        /// Orphaned cache slots at indices `start_idx+1` … `start_idx+members.len()-1`
        /// are expected and harmless — their `content_hash` XOR won't match after
        /// the next `RenderCache::shift`, so they evict naturally.
        start_idx: usize,
        members: Vec<&'a crate::app::ChatMessage>,
    },
}

/// Build a flat list of `MessageGroup` from a message slice in one linear pass.
fn group_messages(messages: &[crate::app::ChatMessage]) -> Vec<MessageGroup<'_>> {
    let mut groups = Vec::new();
    let mut i = 0;
    while let Some(msg) = messages.get(i) {
        if msg.role != MessageRole::Tool || msg.streaming {
            groups.push(MessageGroup::Single { idx: i, msg });
            i += 1;
            continue;
        }
        // tool_name: None maps to ToolKind::Other which is not groupable —
        // intentionally keeping nameless tool messages as individual cells.
        let kind = ToolKind::classify(
            msg.tool_name
                .as_ref()
                .map_or("tool", zeph_common::ToolName::as_str),
            msg.is_mcp,
        );
        if !kind.is_groupable() {
            groups.push(MessageGroup::Single { idx: i, msg });
            i += 1;
            continue;
        }
        let start_idx = i;
        let mut members: Vec<&crate::app::ChatMessage> = vec![msg];
        i += 1;
        while let Some(next) = messages.get(i) {
            if next.role != MessageRole::Tool || next.streaming {
                break;
            }
            let next_kind = ToolKind::classify(
                next.tool_name
                    .as_ref()
                    .map_or("tool", zeph_common::ToolName::as_str),
                next.is_mcp,
            );
            if next_kind != kind {
                break;
            }
            members.push(next);
            i += 1;
        }
        if let &[only] = members.as_slice() {
            groups.push(MessageGroup::Single {
                idx: start_idx,
                msg: only,
            });
        } else {
            groups.push(MessageGroup::Grouped {
                kind,
                start_idx,
                members,
            });
        }
    }
    groups
}

/// Extract the primary argument string from a tool message for sub-list display.
fn extract_primary_arg(msg: &crate::app::ChatMessage, kind: ToolKind) -> String {
    let first_line = msg.content.lines().next().unwrap_or("");
    match kind {
        ToolKind::Run => first_line
            .strip_prefix("$ ")
            .unwrap_or(first_line)
            .to_string(),
        _ => first_line.to_string(),
    }
}

/// Render a grouped tool cell — summary line + optional sub-list of primary args.
fn render_grouped_tool_cell(
    kind: ToolKind,
    members: &[&crate::app::ChatMessage],
    tool_density: ToolDensity,
    theme: &Theme,
    wrap_width: usize,
) -> Vec<Line<'static>> {
    debug_assert!(
        members.len() >= 2,
        "render_grouped_tool_cell requires at least 2 members"
    );
    let n = members.len();
    let any_failure = members.iter().any(|m| m.success == Some(false));
    let bullet_style = if any_failure {
        theme.tool_failure
    } else {
        theme.tool_success
    };
    let bullet = "\u{25cf} "; // ●

    let (verb, noun_singular, noun_plural) = match kind {
        ToolKind::Explore => ("Explored", "file", "files"),
        ToolKind::Run => ("Ran", "command", "commands"),
        ToolKind::Edit => ("Edited", "file", "files"),
        ToolKind::Web => ("Fetched", "page", "pages"),
        ToolKind::Mcp => ("Called", "tool", "tools"),
        _ => ("Processed", "item", "items"),
    };
    let noun = if n == 1 { noun_singular } else { noun_plural };
    let summary_text = format!("{verb} {n} {noun}");

    let summary_spans: Vec<Span<'static>> = vec![
        Span::styled(bullet.to_string(), bullet_style),
        Span::styled(summary_text, bullet_style),
    ];

    let mut lines = wrap_spans(summary_spans, wrap_width);

    if tool_density == ToolDensity::Compact {
        let dim = Style::default().add_modifier(Modifier::DIM);
        if let Some(last) = lines.last_mut() {
            last.spans
                .push(Span::styled("  (press 'e' to expand)", dim));
        }
        return lines;
    }

    let dim = Style::default().add_modifier(Modifier::DIM);
    let cap = if tool_density == ToolDensity::Inline {
        GROUP_INLINE_CAP
    } else {
        members.len()
    };
    let visible = members.iter().take(cap);
    for m in visible {
        let arg = extract_primary_arg(m, kind);
        let span_text = format!("  {arg}");
        lines.extend(wrap_spans(vec![Span::styled(span_text, dim)], wrap_width));
    }
    if members.len() > cap {
        let remaining = members.len() - cap;
        lines.extend(wrap_spans(
            vec![Span::styled(format!("  ... and {remaining} more"), dim)],
            wrap_width,
        ));
    }

    lines
}

/// Head lines shown in Inline density before the ellipsis.
const TOOL_OUTPUT_HEAD: usize = 2;
/// Tail lines shown in Inline density after the ellipsis.
const TOOL_OUTPUT_TAIL: usize = 2;

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "render_tool_message This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type; keeps ordered steps together because they share state and control flow"
)] // complex algorithm function; both suppressions justified until the function is decomposed in a future refactor
fn render_tool_message(
    msg: &crate::app::ChatMessage,
    tool_expanded: bool,
    tool_density: ToolDensity,
    throbber_idx: usize,
    ascii: bool,
    theme: &Theme,
    wrap_width: usize,
    _show_labels: bool,
    lines: &mut Vec<Line<'static>>,
) {
    let name = msg
        .tool_name
        .as_ref()
        .map_or("tool", zeph_common::ToolName::as_str);
    let content_lines: Vec<&str> = msg.content.lines().collect();
    let cmd_line = content_lines.first().copied().unwrap_or("");
    let dim = Style::default().add_modifier(Modifier::DIM);

    let status = ToolStatus::from_streaming_and_success(msg.streaming, msg.success);
    let status_span = match status {
        ToolStatus::Running => {
            let symbol = breeze_frame(throbber_idx as u64, ascii);
            Span::styled(format!("{symbol} "), theme.streaming_cursor)
        }
        ToolStatus::Success => Span::styled("\u{25cf} ", theme.tool_success),
        ToolStatus::Failure => Span::styled("\u{25cf} ", theme.tool_failure),
    };
    let cmd_spans: Vec<Span<'static>> = vec![
        status_span,
        Span::styled(format!("{name} "), dim),
        Span::styled(cmd_line.to_string(), dim),
    ];
    lines.extend(wrap_spans(cmd_spans, wrap_width));
    let indent = "  ";

    // Diff rendering for write/edit tools (always shown unless Compact without expand)
    if let Some(ref diff_data) = msg.diff_data {
        if tool_density == ToolDensity::Compact && !tool_expanded {
            // Compact: show a one-liner summary for diffs too
            let diff_lines_count = diff_data.new_content.lines().count();
            let noun = if diff_lines_count == 1 {
                "line"
            } else {
                "lines"
            };
            lines.push(Line::from(Span::styled(
                format!("{indent}-- diff ({diff_lines_count} {noun})"),
                dim,
            )));
        } else {
            let diff_lines =
                super::diff::compute_diff(&diff_data.old_content, &diff_data.new_content);
            let rendered = super::diff::render_diff_lines(
                &diff_lines,
                &diff_data.file_path,
                theme,
                &theme.syntax_theme,
            );
            let mut wrapped: Vec<Line<'static>> = Vec::new();
            for line in rendered {
                let mut prefixed_spans = vec![Span::styled(indent.to_string(), Style::default())];
                prefixed_spans.extend(line.spans);
                wrapped.push(Line::from(prefixed_spans));
            }
            let total_visual = wrapped.len();
            let threshold = TOOL_OUTPUT_HEAD + TOOL_OUTPUT_TAIL + 2;
            let show_all =
                tool_expanded || tool_density == ToolDensity::Block || total_visual <= threshold;
            if show_all {
                lines.extend(wrapped);
            } else {
                let hidden = total_visual - TOOL_OUTPUT_HEAD - TOOL_OUTPUT_TAIL;
                let mut rest = wrapped.into_iter();
                lines.extend(rest.by_ref().take(TOOL_OUTPUT_HEAD));
                lines.push(Line::from(Span::styled(
                    format!("{indent}... ({hidden} lines hidden, press 'e' to expand)"),
                    dim,
                )));
                lines.extend(rest.skip(hidden));
            }
        }
        return;
    }

    // Output lines (everything after the command header)
    if let Some((_, output_lines)) = content_lines.split_first()
        && !output_lines.is_empty()
    {
        if tool_density == ToolDensity::Compact && !tool_expanded {
            let line_count = output_lines.len();
            let noun = if line_count == 1 { "line" } else { "lines" };
            lines.push(Line::from(Span::styled(
                format!("{indent}-- {line_count} {noun}"),
                dim,
            )));
            return;
        }

        let diagnostics = msg
            .kept_lines
            .as_ref()
            .filter(|kept| tool_expanded && !kept.is_empty());

        let mut wrapped: Vec<Line<'static>> = Vec::new();
        if let Some(kept) = diagnostics {
            let kept_set: std::collections::HashSet<usize> = kept.iter().copied().collect();
            for (raw_idx, line) in output_lines.iter().enumerate() {
                let is_kept = kept_set.contains(&raw_idx);
                let line_style = if is_kept {
                    theme.code_block
                } else {
                    theme.code_block.add_modifier(Modifier::DIM)
                };
                let spans = vec![
                    Span::styled(indent.to_string(), Style::default()),
                    Span::styled((*line).to_string(), line_style),
                ];
                wrapped.extend(wrap_spans(spans, wrap_width));
            }
            lines.extend(wrapped);
            let legend_style = Style::default()
                .fg(ratatui::style::Color::Indexed(243))
                .add_modifier(Modifier::ITALIC);
            lines.push(Line::from(Span::styled(
                format!("{indent}[filter diagnostics: highlighted = kept, dim = filtered out]"),
                legend_style,
            )));
        } else {
            for line in output_lines {
                let spans = vec![
                    Span::styled(indent.to_string(), Style::default()),
                    Span::styled((*line).to_string(), theme.code_block),
                ];
                wrapped.extend(wrap_spans(spans, wrap_width));
            }

            let total_visual = wrapped.len();
            let threshold = TOOL_OUTPUT_HEAD + TOOL_OUTPUT_TAIL + 2;
            let show_all =
                tool_expanded || tool_density == ToolDensity::Block || total_visual <= threshold;

            if show_all {
                lines.extend(wrapped);
            } else {
                let hidden = total_visual - TOOL_OUTPUT_HEAD - TOOL_OUTPUT_TAIL;
                let stats_style = Style::default().fg(ratatui::style::Color::Indexed(243));
                let mut rest = wrapped.into_iter();
                lines.extend(rest.by_ref().take(TOOL_OUTPUT_HEAD));
                let mut ellipsis_spans = vec![Span::styled(
                    format!("{indent}... ({hidden} lines hidden, press 'e' to expand)"),
                    dim,
                )];
                if let Some(ref stats) = msg.filter_stats {
                    ellipsis_spans.push(Span::styled(format!(" | {stats}"), stats_style));
                }
                lines.push(Line::from(ellipsis_spans));
                lines.extend(rest.skip(hidden));
            }
        }
    }
}

fn render_with_thinking(
    content: &str,
    base_style: Style,
    theme: &Theme,
) -> (Vec<(LineKind, Vec<Span<'static>>)>, Vec<MdLink>) {
    let mut all_lines = Vec::new();
    let mut md_links_buf: Vec<MdLink> = Vec::new();
    let mut remaining = content;
    let mut in_thinking = false;

    while !remaining.is_empty() {
        if in_thinking {
            if let Some((segment, after)) = remaining.split_once("</think>") {
                if !segment.trim().is_empty() {
                    let (rendered, collected) = render_md(segment, theme.thinking_message, theme);
                    all_lines.extend(rendered);
                    md_links_buf.extend(collected);
                }
                remaining = after;
                in_thinking = false;
            } else {
                if !remaining.trim().is_empty() {
                    let (rendered, collected) = render_md(remaining, theme.thinking_message, theme);
                    all_lines.extend(rendered);
                    md_links_buf.extend(collected);
                }
                break;
            }
        } else if let Some((segment, after)) = remaining.split_once("<think>") {
            if !segment.trim().is_empty() {
                let (rendered, collected) = render_md(segment, base_style, theme);
                all_lines.extend(rendered);
                md_links_buf.extend(collected);
            }
            remaining = after;
            in_thinking = true;
        } else {
            let (rendered, collected) = render_md(remaining, base_style, theme);
            all_lines.extend(rendered);
            md_links_buf.extend(collected);
            break;
        }
    }

    (all_lines, md_links_buf)
}

fn render_md(
    content: &str,
    base_style: Style,
    theme: &Theme,
) -> (Vec<(LineKind, Vec<Span<'static>>)>, Vec<MdLink>) {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let parser = Parser::new_ext(content, options);
    let mut renderer = MdRenderer::new(base_style, theme);
    for event in parser {
        renderer.push_event(event);
    }
    renderer.finish()
}

struct MdRenderer<'t> {
    lines: Vec<Vec<Span<'static>>>,
    /// One `LineKind` per entry in `lines`; parallel to `lines`.
    line_kinds: Vec<LineKind>,
    current: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    base_style: Style,
    theme: &'t Theme,
    in_code_block: bool,
    code_lang: Option<String>,
    link_url: Option<String>,
    /// Accumulated text content of the current link being parsed.
    link_text_buf: String,
    /// Collected markdown links for this render pass.
    md_links: Vec<MdLink>,
    in_table: bool,
    table_rows: Vec<Vec<String>>,
    current_cell: String,
}

impl<'t> MdRenderer<'t> {
    fn new(base_style: Style, theme: &'t Theme) -> Self {
        Self {
            lines: Vec::new(),
            line_kinds: Vec::new(),
            current: Vec::new(),
            style_stack: vec![base_style],
            base_style,
            theme,
            in_code_block: false,
            code_lang: None,
            link_url: None,
            link_text_buf: String::new(),
            md_links: Vec::new(),
            in_table: false,
            table_rows: Vec::new(),
            current_cell: String::new(),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "push_event keeps ordered steps together because they share state and control flow"
    )]
    fn push_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                self.push_style(self.theme.highlight.add_modifier(Modifier::BOLD));
            }
            Event::End(TagEnd::Heading { .. }) => {
                self.pop_style();
                self.newline();
            }
            Event::Start(Tag::Strong) => {
                let s = self.current_style().add_modifier(Modifier::BOLD);
                self.push_style(s);
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                self.pop_style();
            }
            Event::Start(Tag::Emphasis) => {
                let s = self.current_style().add_modifier(Modifier::ITALIC);
                self.push_style(s);
            }
            Event::Start(Tag::Strikethrough) => {
                let s = self.current_style().add_modifier(Modifier::CROSSED_OUT);
                self.push_style(s);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                self.in_code_block = true;
                let lang = if let CodeBlockKind::Fenced(ref l) = kind {
                    let l = l.trim();
                    if l.is_empty() {
                        None
                    } else {
                        Some(l.to_string())
                    }
                } else {
                    None
                };
                self.code_lang.clone_from(&lang);
                // Header rule: ─── lang ─── [y: copy]
                let rule_style = self
                    .theme
                    .code_block
                    .patch(Style::default().add_modifier(Modifier::DIM));
                let lang_style = self
                    .theme
                    .code_block
                    .patch(Style::default().add_modifier(Modifier::BOLD));
                let hint_style = self
                    .theme
                    .code_block
                    .patch(Style::default().add_modifier(Modifier::DIM));
                self.current
                    .push(Span::styled("\u{2500}".repeat(3), rule_style));
                if let Some(ref l) = lang {
                    self.current
                        .push(Span::styled(format!(" {l} "), lang_style));
                }
                self.current
                    .push(Span::styled(" [Ctrl+Y: copy] ", hint_style));
                self.newline();
            }
            Event::End(TagEnd::CodeBlock) => {
                // Emit the footer rule while still in_code_block so it gets CodeBlock tag.
                let rule_style = self
                    .theme
                    .code_block
                    .patch(Style::default().add_modifier(Modifier::DIM));
                self.current
                    .push(Span::styled("\u{2500}".repeat(4), rule_style));
                self.newline();
                self.in_code_block = false;
                self.code_lang = None;
            }
            Event::Code(text) => {
                if self.link_url.is_some() {
                    self.link_text_buf.push_str(&text);
                }
                self.current
                    .push(Span::styled(text.to_string(), self.theme.code_inline));
            }
            Event::Text(text) => self.push_text_event(&text),
            Event::Start(Tag::Item) => {
                self.current
                    .push(Span::styled("\u{2022} ".to_string(), self.theme.highlight));
            }
            Event::End(TagEnd::Item | TagEnd::Paragraph) | Event::SoftBreak | Event::HardBreak => {
                self.newline();
            }
            Event::Rule => {
                self.current.push(Span::styled(
                    "\u{2500}".repeat(20),
                    self.base_style.add_modifier(Modifier::DIM),
                ));
                self.newline();
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                self.link_url = Some(dest_url.to_string());
                self.link_text_buf.clear();
                self.push_style(self.theme.link);
            }
            Event::End(TagEnd::Link) => self.end_link(),
            Event::Start(Tag::BlockQuote(_)) => {
                self.current.push(Span::styled(
                    "\u{2502} ".to_string(),
                    self.base_style.add_modifier(Modifier::DIM),
                ));
            }
            Event::Start(Tag::Table(_)) => {
                self.in_table = true;
                self.table_rows.clear();
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                self.table_rows.push(Vec::new());
            }
            Event::Start(Tag::TableCell) => {
                self.current_cell.clear();
            }
            Event::End(TagEnd::TableCell) => self.push_table_cell(),
            Event::End(TagEnd::Table) => {
                self.emit_table();
                self.in_table = false;
            }
            _ => {}
        }
    }

    fn end_link(&mut self) {
        if let Some(url) = self.link_url.take() {
            let text = std::mem::take(&mut self.link_text_buf);
            if !text.is_empty() {
                self.md_links.push(MdLink { text, url });
            }
        } else {
            self.link_text_buf.clear();
        }
        self.pop_style();
    }

    fn push_table_cell(&mut self) {
        let cell = self.current_cell.clone();
        if let Some(row) = self.table_rows.last_mut() {
            row.push(cell);
        }
    }

    fn push_text_event(&mut self, text: &str) {
        if self.in_table && !self.in_code_block {
            self.current_cell.push_str(text);
        } else if self.in_code_block {
            self.push_code_block_text(text);
        } else {
            if self.link_url.is_some() {
                self.link_text_buf.push_str(text);
            }
            let style = self.current_style();
            for (i, segment) in text.split('\n').enumerate() {
                if i > 0 {
                    self.newline();
                }
                if !segment.is_empty() {
                    self.current.push(Span::styled(segment.to_string(), style));
                }
            }
        }
    }

    fn emit_table(&mut self) {
        if self.table_rows.is_empty() {
            return;
        }
        let col_count = self.table_rows.iter().map(Vec::len).max().unwrap_or(0);
        if col_count == 0 {
            return;
        }

        if !self.current.is_empty() {
            self.newline();
        }

        let mut col_widths = vec![3usize; col_count];
        for row in &self.table_rows {
            for (col_width, cell) in col_widths.iter_mut().zip(row) {
                *col_width = (*col_width).max(cell.width());
            }
        }

        let border_style = self.theme.table_border;
        let base_style = self.base_style;

        let top = {
            let mut spans = Vec::new();
            spans.push(Span::styled("\u{250c}".to_string(), border_style));
            for (ci, &w) in col_widths.iter().enumerate() {
                spans.push(Span::styled("\u{2500}".repeat(w + 2), border_style));
                if ci + 1 < col_count {
                    spans.push(Span::styled("\u{252c}".to_string(), border_style));
                }
            }
            spans.push(Span::styled("\u{2510}".to_string(), border_style));
            spans
        };
        self.current = top;
        self.newline();

        let sep = {
            let mut spans = Vec::new();
            spans.push(Span::styled("\u{251c}".to_string(), border_style));
            for (ci, &w) in col_widths.iter().enumerate() {
                spans.push(Span::styled("\u{2500}".repeat(w + 2), border_style));
                if ci + 1 < col_count {
                    spans.push(Span::styled("\u{253c}".to_string(), border_style));
                }
            }
            spans.push(Span::styled("\u{2524}".to_string(), border_style));
            spans
        };

        let bottom = {
            let mut spans = Vec::new();
            spans.push(Span::styled("\u{2514}".to_string(), border_style));
            for (ci, &w) in col_widths.iter().enumerate() {
                spans.push(Span::styled("\u{2500}".repeat(w + 2), border_style));
                if ci + 1 < col_count {
                    spans.push(Span::styled("\u{2534}".to_string(), border_style));
                }
            }
            spans.push(Span::styled("\u{2518}".to_string(), border_style));
            spans
        };

        let rows = std::mem::take(&mut self.table_rows);
        for (ri, row) in rows.iter().enumerate() {
            let cell_style = if ri == 0 {
                base_style.add_modifier(Modifier::BOLD)
            } else {
                base_style
            };
            let mut spans = Vec::new();
            spans.push(Span::styled("\u{2502}".to_string(), border_style));
            for (ci, &w) in col_widths.iter().enumerate() {
                let text = row.get(ci).map_or("", String::as_str);
                let cell_width = text.width();
                let padding = w.saturating_sub(cell_width);
                let padded = format!(" {text}{} ", " ".repeat(padding));
                spans.push(Span::styled(padded, cell_style));
                spans.push(Span::styled("\u{2502}".to_string(), border_style));
            }
            self.current = spans;
            self.newline();

            if ri == 0 {
                self.current.clone_from(&sep);
                self.newline();
            }
        }

        self.current = bottom;
        self.newline();
    }

    fn push_code_block_text(&mut self, text: &str) {
        let highlighted = self
            .code_lang
            .as_deref()
            .and_then(|lang| SYNTAX_HIGHLIGHTER.highlight(lang, text, &self.theme.syntax_theme));

        if let Some(spans) = highlighted {
            let prefix = Span::styled("  ".to_string(), self.theme.code_block);
            // Compose surface bg onto every syntax span so the fg highlight sits on the
            // same background as the gutter prefix and the right-pad filled by pad_code_block_lines.
            let bg_patch = self
                .theme
                .code_block
                .bg
                .map_or_default(|bg| Style::default().bg(bg));
            self.current.push(prefix.clone());
            for span in spans {
                let parts: Vec<&str> = span.content.split('\n').collect();
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        self.newline();
                        self.current.push(prefix.clone());
                    }
                    if !part.is_empty() {
                        self.current.push(Span::styled(
                            (*part).to_string(),
                            span.style.patch(bg_patch),
                        ));
                    }
                }
            }
        } else {
            let style = self.theme.code_block;
            for (i, segment) in text.split('\n').enumerate() {
                if i > 0 {
                    self.newline();
                }
                self.current
                    .push(Span::styled(format!("  {segment}"), style));
            }
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack.last().copied().unwrap_or(self.base_style)
    }

    fn push_style(&mut self, style: Style) {
        self.style_stack.push(style);
    }

    fn pop_style(&mut self) {
        if self.style_stack.len() > 1 {
            self.style_stack.pop();
        }
    }

    fn newline(&mut self) {
        let line = std::mem::take(&mut self.current);
        let kind = if self.in_code_block {
            LineKind::CodeBlock
        } else {
            LineKind::Normal
        };
        self.lines.push(line);
        self.line_kinds.push(kind);
    }

    fn finish(mut self) -> (Vec<(LineKind, Vec<Span<'static>>)>, Vec<MdLink>) {
        if !self.current.is_empty() {
            self.newline();
        }
        // Remove trailing empty lines
        while self.lines.last().is_some_and(Vec::is_empty) {
            self.lines.pop();
            self.line_kinds.pop();
        }
        let tagged: Vec<(LineKind, Vec<Span<'static>>)> =
            self.line_kinds.into_iter().zip(self.lines).collect();
        (tagged, self.md_links)
    }
}

/// Right-pad code block visual lines so the surface background fills the full width.
///
/// Called after `wrap_spans` so every wrapped sub-line gets the same treatment.
/// No-ops for `Normal` lines or when `wrap_width == 0`.
fn pad_code_block_lines(
    mut lines: Vec<Line<'static>>,
    kind: LineKind,
    wrap_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if kind != LineKind::CodeBlock || wrap_width == 0 {
        return lines;
    }
    let bg_style = Style::default().bg(theme.code_block.bg.unwrap_or_default());
    for line in &mut lines {
        let used: usize = line.spans.iter().map(|s| s.content.width()).sum();
        let pad = wrap_width.saturating_sub(used);
        if pad > 0 {
            line.spans.push(Span::styled(" ".repeat(pad), bg_style));
        }
    }
    lines
}

fn wrap_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 {
        return vec![Line::from(spans)];
    }

    let total: usize = spans.iter().map(|s| s.content.width()).sum();
    if total <= max_width {
        return vec![Line::from(spans)];
    }

    let mut result: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut width = 0;

    for span in spans {
        let chars: Vec<char> = span.content.chars().collect();
        let mut pos = 0;

        while pos < chars.len() {
            let space = max_width.saturating_sub(width);
            if space == 0 {
                result.push(Line::from(std::mem::take(&mut current)));
                width = 0;
                continue;
            }
            // Greedily take chars whose total display width fits within `space`.
            let mut chunk = String::new();
            let mut chunk_width = 0;
            while let Some(&ch) = chars.get(pos) {
                let cw = ch.width().unwrap_or(0);
                if chunk_width + cw > space {
                    break;
                }
                chunk.push(ch);
                chunk_width += cw;
                pos += 1;
            }
            if !chunk.is_empty() {
                width += chunk_width;
                current.push(Span::styled(chunk, span.style));
            } else if pos < chars.len() {
                // Single char wider than remaining space — force a line break.
                result.push(Line::from(std::mem::take(&mut current)));
                width = 0;
            }

            if width >= max_width && pos < chars.len() {
                result.push(Line::from(std::mem::take(&mut current)));
                width = 0;
            }
        }
    }

    if !current.is_empty() {
        result.push(Line::from(current));
    }

    if result.is_empty() {
        result.push(Line::default());
    }

    result
}

impl App {
    /// Compute the `scroll_offset` that brings message `msg_idx`'s rendered block to
    /// the top of the chat viewport (issue #6023, transcript search next/prev/accept).
    ///
    /// **S4 (mandatory):** derives the offset from the exact same render inputs the live
    /// renderer uses this frame — current chat-area width and the active
    /// collapse/expand (`e`), tool-density (`c`), and source-label flags — via the same
    /// [`collect_message_lines_from`] the frame renderer calls. A match whose text lives
    /// inside a currently-collapsed or filtered tool-output block therefore scrolls to
    /// that message's visible anchor (the collapsed cell), not to a position computed
    /// against a different, always-expanded layout where the match text would not
    /// actually be on screen.
    ///
    /// Returns `None` before the first frame has been drawn (`last_layout` unset, so the
    /// chat area's width/height are not yet known) or when `msg_idx` is out of range.
    pub(crate) fn line_offset_of_message(&mut self, msg_idx: usize) -> Option<usize> {
        let area = self.last_layout.as_ref()?.chat;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let inner_height = area.height as usize;
        let wrap_width = area.width.saturating_sub(2) as usize;

        let messages = self.visible_messages();
        if msg_idx >= messages.len() {
            return None;
        }
        let truncation_info = self.transcript_truncation_info();
        let tool_expanded = self.tool_expanded();
        let tool_density = self.tool_density();
        let show_labels = self.show_source_labels();
        let ascii = self.is_ascii_only();
        let theme_generation = self.theme_generation();

        let mut cache = std::mem::take(&mut self.sessions.current_mut().render_cache);
        let (lines, _links, starts) = collect_message_lines_from(
            &messages,
            truncation_info.as_deref(),
            &mut cache,
            area.width,
            wrap_width,
            &self.theme,
            tool_expanded,
            tool_density,
            show_labels,
            0,
            ascii,
            theme_generation,
            &std::collections::HashSet::new(),
            self.theme.tool_accent,
            None,
        );
        self.sessions.current_mut().render_cache = cache;

        // Mirror render()'s top-padding when the transcript is shorter than the viewport.
        let content_total = lines.len();
        let padded_total = content_total.max(inner_height);
        let padding = padded_total - content_total;
        let start = starts.get(msg_idx)? + padding;
        let max_scroll = padded_total.saturating_sub(inner_height);
        Some(max_scroll.saturating_sub(start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    /// Extract only the spans from tagged `render_md` output, dropping `LineKind`.
    fn spans_only(tagged: Vec<(LineKind, Vec<Span<'static>>)>) -> Vec<Vec<Span<'static>>> {
        tagged.into_iter().map(|(_, spans)| spans).collect()
    }

    #[test]
    fn render_md_plain() {
        let theme = Theme::default();
        let (tagged, link_refs) = render_md("hello world", theme.assistant_message, &theme);
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].1[0].content, "hello world");
        assert!(link_refs.is_empty());
    }

    #[test]
    fn render_md_bold() {
        let theme = Theme::default();
        let base = theme.assistant_message;
        let lines = spans_only(render_md("say **hello** now", base, &theme).0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 3);
        assert_eq!(lines[0][0].content, "say ");
        assert_eq!(lines[0][1].content, "hello");
        assert_eq!(lines[0][1].style, base.add_modifier(Modifier::BOLD));
        assert_eq!(lines[0][2].content, " now");
    }

    #[test]
    fn render_md_inline_code() {
        let theme = Theme::default();
        let lines = spans_only(render_md("use `foo` here", theme.assistant_message, &theme).0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0][1].content, "foo");
        assert_eq!(lines[0][1].style, theme.code_inline);
    }

    #[test]
    fn render_md_code_block() {
        let theme = Theme::default();
        let (tagged, _) = render_md("```rust\nlet x = 1;\n```", theme.assistant_message, &theme);
        assert!(tagged.len() >= 2);
        // All code lines tagged CodeBlock
        assert!(tagged.iter().all(|(k, _)| *k == LineKind::CodeBlock));
        // Header line contains lang label
        let header_text: String = tagged[0].1.iter().map(|s| s.content.as_ref()).collect();
        assert!(header_text.contains("rust"));
        // Code content — with syntax highlighting, spans are split by token
        let full_text: String = tagged[1].1.iter().map(|s| s.content.as_ref()).collect();
        assert!(full_text.contains("let x = 1"));
    }

    #[test]
    fn render_md_list() {
        let theme = Theme::default();
        let lines = spans_only(render_md("- first\n- second", theme.assistant_message, &theme).0);
        assert!(lines.len() >= 2);
        assert!(lines[0].iter().any(|s| s.content.contains('\u{2022}')));
    }

    #[test]
    fn render_md_heading() {
        let theme = Theme::default();
        let base = theme.assistant_message;
        let lines = spans_only(render_md("# Title", base, &theme).0);
        assert_ne!(lines.len(), 0);
        let heading_span = &lines[0][0];
        assert_eq!(heading_span.content, "Title");
        assert_eq!(
            heading_span.style,
            theme.highlight.add_modifier(Modifier::BOLD)
        );
    }

    #[test]
    fn render_md_link_single() {
        let theme = Theme::default();
        let (tagged, link_refs) =
            render_md("[click](https://x.com)", theme.assistant_message, &theme);
        assert_ne!(tagged.len(), 0);
        assert_eq!(link_refs.len(), 1);
        assert_eq!(link_refs[0].text, "click");
        assert_eq!(link_refs[0].url, "https://x.com");
    }

    #[test]
    fn render_md_link_bold_text() {
        let theme = Theme::default();
        let (tagged, link_refs) =
            render_md("[**bold**](https://x.com)", theme.assistant_message, &theme);
        assert_ne!(tagged.len(), 0);
        assert_eq!(link_refs.len(), 1);
        assert_eq!(link_refs[0].text, "bold");
        assert_eq!(link_refs[0].url, "https://x.com");
    }

    #[test]
    fn render_md_link_no_links() {
        let theme = Theme::default();
        let (_, links) = render_md("no links here", theme.assistant_message, &theme);
        assert!(links.is_empty());
    }

    #[test]
    fn render_md_link_multiple() {
        let theme = Theme::default();
        let (_, links) = render_md(
            "[a](https://url1.com) and [b](https://url2.com)",
            theme.assistant_message,
            &theme,
        );
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].text, "a");
        assert_eq!(links[0].url, "https://url1.com");
        assert_eq!(links[1].text, "b");
        assert_eq!(links[1].url, "https://url2.com");
    }

    #[test]
    fn render_md_link_empty_text() {
        // [](url) — empty display text should produce no MdLink entry.
        let theme = Theme::default();
        let (_, links) = render_md("[](https://x.com)", theme.assistant_message, &theme);
        assert!(links.is_empty());
    }

    #[test]
    fn render_with_thinking_segments() {
        let theme = Theme::default();
        let content = "<think>reasoning</think>result";
        let (tagged, _) = render_with_thinking(content, theme.assistant_message, &theme);
        assert!(tagged.len() >= 2);
        // Thinking segment uses thinking style
        assert_eq!(tagged[0].1[0].style, theme.thinking_message);
        // Result uses normal style
        let last = tagged.last().unwrap();
        assert_eq!(last.1[0].style, theme.assistant_message);
    }

    #[test]
    fn render_with_thinking_streaming() {
        let theme = Theme::default();
        let content = "<think>still thinking";
        let (tagged, _) = render_with_thinking(content, theme.assistant_message, &theme);
        assert_ne!(tagged.len(), 0);
        assert_eq!(tagged[0].1[0].style, theme.thinking_message);
    }

    #[test]
    fn wrap_spans_no_wrap() {
        let spans = vec![Span::raw("short")];
        let result = wrap_spans(spans, 80);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn wrap_spans_splits() {
        let spans = vec![Span::raw("abcdef".to_string())];
        let result = wrap_spans(spans, 3);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].spans[0].content, "abc");
        assert_eq!(result[1].spans[0].content, "def");
    }

    #[test]
    fn render_md_table_basic() {
        let theme = Theme::default();
        let md = "| A | B |\n|---|---|\n| 1 | 2 |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        // top border + header + separator + data row + bottom border = 5 lines
        assert_eq!(lines.len(), 5);
        let top: String = lines[0].iter().map(|s| s.content.as_ref()).collect();
        assert!(top.starts_with('\u{250c}'));
        assert!(top.ends_with('\u{2510}'));
        let sep: String = lines[2].iter().map(|s| s.content.as_ref()).collect();
        assert!(sep.starts_with('\u{251c}'));
        let bottom: String = lines[4].iter().map(|s| s.content.as_ref()).collect();
        assert!(bottom.starts_with('\u{2514}'));
        assert!(bottom.ends_with('\u{2518}'));
    }

    #[test]
    fn render_md_table_header_bold() {
        let theme = Theme::default();
        let md = "| Col |\n|-----|\n| val |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        // header row is lines[1]; cell text span should be bold
        let header_line = &lines[1];
        let cell_span = header_line
            .iter()
            .find(|s| s.content.contains("Col"))
            .expect("Col span not found");
        assert_eq!(cell_span.style.add_modifier, Modifier::BOLD);
    }

    #[test]
    fn render_md_table_header_only() {
        let theme = Theme::default();
        let md = "| X | Y |\n|---|---|";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        // top + header + separator + bottom = 4 lines (no data rows)
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn render_md_table_single_column() {
        let theme = Theme::default();
        let md = "| Name |\n|------|\n| Alice |\n| Bob |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        // top + header + sep + 2 data rows + bottom = 6 lines
        assert_eq!(lines.len(), 6);
        let top: String = lines[0].iter().map(|s| s.content.as_ref()).collect();
        // single column: top border has no ┬ in the middle
        assert!(!top.contains('\u{252c}'));
        assert!(top.starts_with('\u{250c}'));
        assert!(top.ends_with('\u{2510}'));
        // verify data row contains cell text
        let row1: String = lines[3].iter().map(|s| s.content.as_ref()).collect();
        assert!(row1.contains("Alice"));
    }

    #[test]
    fn render_md_table_many_columns() {
        let theme = Theme::default();
        let md = "| A | B | C | D | E |\n|---|---|---|---|---|\n| 1 | 2 | 3 | 4 | 5 |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        // top + header + sep + data + bottom = 5 lines
        assert_eq!(lines.len(), 5);
        let header: String = lines[1].iter().map(|s| s.content.as_ref()).collect();
        assert!(header.contains('A'));
        assert!(header.contains('E'));
        let data: String = lines[3].iter().map(|s| s.content.as_ref()).collect();
        assert!(data.contains('1'));
        assert!(data.contains('5'));
    }

    #[test]
    fn render_md_table_column_width_alignment() {
        // Cells with varying widths — column should expand to widest cell
        let theme = Theme::default();
        let md = "| Short | LongerHeader |\n|-------|--------|\n| x | y |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        assert_eq!(lines.len(), 5);
        // Header row: "LongerHeader" cell must appear in full
        let header: String = lines[1].iter().map(|s| s.content.as_ref()).collect();
        assert!(header.contains("LongerHeader"));
        // Data row: cell content must be padded to same column width
        let data: String = lines[3].iter().map(|s| s.content.as_ref()).collect();
        // "x" cell is padded to width of "Short" (5 chars)
        assert!(data.contains(" x     ") || data.contains(" x    "));
    }

    #[test]
    fn render_md_table_empty_data_cells() {
        // Row with missing cells — should not panic, missing cells render as empty
        let theme = Theme::default();
        let md = "| A | B | C |\n|---|---|---|\n| 1 |   |   |";
        let lines = spans_only(render_md(md, theme.assistant_message, &theme).0);
        assert_eq!(lines.len(), 5);
        let data: String = lines[3].iter().map(|s| s.content.as_ref()).collect();
        assert!(data.contains('1'));
    }

    fn make_paste_msg(content: &str, paste_line_count: Option<usize>) -> crate::app::ChatMessage {
        let mut msg = crate::app::ChatMessage::new(crate::app::MessageRole::User, content);
        msg.paste_line_count = paste_line_count;
        msg
    }

    fn lines_text(lines: &[ratatui::text::Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn paste_collapsed_shows_first_3_lines() {
        let theme = Theme::default();
        let content = "alpha\nbeta\ngamma\ndelta\nepsilon";
        let msg = make_paste_msg(content, Some(5));
        let mut lines = Vec::new();
        render_chat_message(&msg, false, &theme, 80, false, &mut lines);
        let text = lines_text(&lines);
        assert!(text.contains("alpha"), "first line must be visible");
        assert!(text.contains("beta"), "second line must be visible");
        assert!(text.contains("gamma"), "third line must be visible");
        assert!(
            !text.contains("delta"),
            "fourth line must be hidden when collapsed"
        );
        assert!(
            text.contains("more lines"),
            "expand hint must be present: {text}"
        );
    }

    #[test]
    fn paste_collapsed_no_hint_for_3_or_fewer_lines() {
        let theme = Theme::default();
        // 2 lines — no hint (nothing hidden beyond PASTE_COLLAPSED_LINES=3)
        let content_2 = "one\ntwo";
        let msg_2 = make_paste_msg(content_2, Some(2));
        let mut lines_2 = Vec::new();
        render_chat_message(&msg_2, false, &theme, 80, false, &mut lines_2);
        assert!(
            !lines_text(&lines_2).contains("more lines"),
            "no hint for 2-line paste"
        );
        // Exactly 3 lines — still no hint (collapse only triggers when > 3)
        let content_3 = "one\ntwo\nthree";
        let msg_3 = make_paste_msg(content_3, Some(3));
        let mut lines_3 = Vec::new();
        render_chat_message(&msg_3, false, &theme, 80, false, &mut lines_3);
        assert!(
            !lines_text(&lines_3).contains("more lines"),
            "no hint for 3-line paste"
        );
    }

    #[test]
    fn paste_expanded_shows_all_lines() {
        let theme = Theme::default();
        let content = "alpha\nbeta\ngamma\ndelta\nepsilon";
        let msg = make_paste_msg(content, Some(5));
        let mut lines = Vec::new();
        render_chat_message(&msg, true, &theme, 80, false, &mut lines);
        let text = lines_text(&lines);
        assert!(
            text.contains("delta"),
            "fourth line must be visible when expanded"
        );
        assert!(
            text.contains("epsilon"),
            "fifth line must be visible when expanded"
        );
        assert!(
            !text.contains("more lines"),
            "no hint when expanded: {text}"
        );
    }

    fn make_chat_msg(role: crate::app::MessageRole, content: &str) -> crate::app::ChatMessage {
        let mut msg = crate::app::ChatMessage::new(role, content);
        msg.timestamp = "14:30".to_owned();
        msg
    }

    fn make_tool_msg(content: &str) -> crate::app::ChatMessage {
        let mut msg =
            crate::app::ChatMessage::new(crate::app::MessageRole::Tool, content.to_owned());
        msg.tool_name = Some("bash".into());
        msg.success = Some(true);
        msg
    }

    #[test]
    fn turn_separator_emitted_on_role_change() {
        let theme = Theme::default();
        let messages = vec![
            make_chat_msg(crate::app::MessageRole::User, "Hello"),
            make_chat_msg(crate::app::MessageRole::Assistant, "Hi"),
        ];
        let mut cache = crate::app::RenderCache::default();
        let (lines, _, _) = collect_message_lines_from(
            &messages,
            None,
            &mut cache,
            80,
            76,
            &theme,
            false,
            ToolDensity::Inline,
            false,
            0,
            false,
            0,
            &std::collections::HashSet::new(),
            ratatui::style::Style::default(),
            None,
        );
        let all_text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            all_text.contains("── "),
            "turn separator must be present; got: {all_text:?}"
        );
    }

    #[test]
    fn tool_density_compact_shows_summary_only() {
        let theme = Theme::default();
        // "$ cmd\n" header + 10 output lines
        let content =
            "$ cmd\nline1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Compact,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        // Compact: only the header + one-liner count, no output lines
        assert!(text.contains("10 lines"), "compact must show line count");
        assert!(
            !text.contains("line1"),
            "compact must not show output content"
        );
    }

    #[test]
    fn user_message_bg_tint_applied() {
        use ratatui::style::Color;
        let theme = Theme::default();
        let messages = vec![make_chat_msg(crate::app::MessageRole::User, "Hello world")];
        let mut cache = crate::app::RenderCache::default();
        let (lines, _, _) = collect_message_lines_from(
            &messages,
            None,
            &mut cache,
            80,
            76,
            &theme,
            false,
            ToolDensity::Inline,
            false,
            0,
            false,
            0,
            &std::collections::HashSet::new(),
            ratatui::style::Style::default(),
            None,
        );
        let has_bg = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.bg == Some(Color::Rgb(20, 25, 35)));
        assert!(
            has_bg,
            "at least one span must have user_message_bg applied"
        );
    }

    #[test]
    fn tool_density_block_shows_all_lines() {
        let theme = Theme::default();
        let content = "$ cmd\nline1\nline2\nline3\nline4\nline5\nline6\nline7\nline8";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Block,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains("line8"), "block must show all output lines");
        assert!(!text.contains("hidden"), "block must not show ellipsis");
    }

    #[test]
    fn tool_density_inline_truncates_long_output() {
        let theme = Theme::default();
        // 10 output lines — threshold is HEAD+TAIL+2=6, so truncation fires
        let content = "$ cmd\nL1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains("L1"), "inline: head line 1 must be visible");
        assert!(text.contains("L2"), "inline: head line 2 must be visible");
        assert!(
            text.contains("hidden"),
            "inline: ellipsis must appear for long output"
        );
        assert!(text.contains("L9"), "inline: tail line must be visible");
        assert!(
            text.contains("L10"),
            "inline: last tail line must be visible"
        );
        assert!(!text.contains("L3"), "inline: middle lines must be hidden");
    }

    #[test]
    fn tool_density_inline_short_output_shows_all() {
        let theme = Theme::default();
        // 4 output lines — below threshold, show all
        let content = "$ cmd\nA\nB\nC\nD";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains('D'), "short output: all lines visible");
        assert!(!text.contains("hidden"), "short output: no ellipsis");
    }

    #[test]
    fn tool_density_inline_at_threshold_no_ellipsis() {
        // 6 output lines = HEAD(2) + TAIL(2) + 2 = threshold; show_all must be true
        let theme = Theme::default();
        let content = "$ cmd\nL1\nL2\nL3\nL4\nL5\nL6";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains("L6"), "all lines visible at threshold");
        assert!(!text.contains("hidden"), "no ellipsis exactly at threshold");
    }

    #[test]
    fn tool_density_inline_one_over_threshold_shows_ellipsis() {
        // 7 output lines > threshold(6): ellipsis fires, 3 hidden
        let theme = Theme::default();
        let content = "$ cmd\nL1\nL2\nL3\nL4\nL5\nL6\nL7";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains("L1"), "head line 1 visible");
        assert!(text.contains("L2"), "head line 2 visible");
        assert!(text.contains("L6"), "tail line 6 visible");
        assert!(text.contains("L7"), "tail line 7 visible");
        assert!(
            text.contains("hidden"),
            "ellipsis present for 7-line output"
        );
        assert!(text.contains('3'), "3 lines hidden");
        assert!(!text.contains("L3"), "middle line L3 hidden");
    }

    #[test]
    fn tool_density_inline_one_output_line_no_ellipsis() {
        let theme = Theme::default();
        let content = "$ cmd\nonly line";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        let text = lines_text(&lines);
        assert!(text.contains("only line"), "single line visible");
        assert!(!text.contains("hidden"), "no ellipsis for 1-line output");
    }

    #[test]
    fn tool_density_inline_no_output_no_panic() {
        // Header only ("$ cmd\n" with no following lines) — must not panic
        let theme = Theme::default();
        let content = "$ cmd\n";
        let msg = make_tool_msg(content);
        let mut lines = Vec::new();
        render_tool_message(
            &msg,
            false,
            ToolDensity::Inline,
            0,
            false,
            &theme,
            200,
            false,
            &mut lines,
        );
        // Just verify it doesn't panic and renders the header
        assert!(!lines.is_empty(), "header line must be rendered");
    }

    // ── grouping pre-pass tests ──────────────────────────────────────────────

    fn make_read_msg(path: &str) -> crate::app::ChatMessage {
        let mut msg = crate::app::ChatMessage::new(
            crate::app::MessageRole::Tool,
            format!("{path}\nfile content"),
        );
        msg.tool_name = Some("read_file".into());
        msg.success = Some(true);
        msg.timestamp = "10:00".to_owned();
        msg
    }

    fn make_shell_msg(cmd: &str) -> crate::app::ChatMessage {
        let mut msg =
            crate::app::ChatMessage::new(crate::app::MessageRole::Tool, format!("$ {cmd}\noutput"));
        msg.tool_name = Some("bash".into());
        msg.success = Some(true);
        msg.timestamp = "10:00".to_owned();
        msg
    }

    fn make_streaming_read_msg(path: &str) -> crate::app::ChatMessage {
        let mut msg = make_read_msg(path);
        msg.streaming = true;
        msg
    }

    fn make_write_msg(path: &str) -> crate::app::ChatMessage {
        let mut msg =
            crate::app::ChatMessage::new(crate::app::MessageRole::Tool, format!("{path}\ncontent"));
        msg.tool_name = Some("write_file".into());
        msg.success = Some(true);
        msg.timestamp = "10:00".to_owned();
        msg
    }

    fn make_mcp_msg(tool_name: &str) -> crate::app::ChatMessage {
        let mut msg = crate::app::ChatMessage::new(
            crate::app::MessageRole::Tool,
            format!("{tool_name}\nout"),
        );
        msg.tool_name = Some(tool_name.into());
        msg.is_mcp = true;
        msg.success = Some(true);
        msg.timestamp = "10:00".to_owned();
        msg
    }

    #[test]
    fn group_messages_folds_five_reads() {
        let msgs: Vec<_> = (0..5)
            .map(|i| make_read_msg(&format!("src/f{i}.rs")))
            .collect();
        let groups = group_messages(&msgs);
        assert_eq!(
            groups.len(),
            1,
            "five read_file msgs must fold into one group"
        );
        match &groups[0] {
            MessageGroup::Grouped {
                kind,
                members,
                start_idx,
            } => {
                assert_eq!(*kind, ToolKind::Explore);
                assert_eq!(members.len(), 5);
                assert_eq!(*start_idx, 0);
            }
            MessageGroup::Single { .. } => panic!("expected Grouped"),
        }
    }

    #[test]
    fn group_messages_shell_between_reads_breaks_group() {
        let msgs = vec![
            make_read_msg("a.rs"),
            make_read_msg("b.rs"),
            make_shell_msg("ls"),
            make_read_msg("c.rs"),
        ];
        let groups = group_messages(&msgs);
        // [Grouped(read×2), Single(shell), Single(read)]
        assert_eq!(groups.len(), 3);
        match &groups[0] {
            MessageGroup::Grouped { kind, members, .. } => {
                assert_eq!(*kind, ToolKind::Explore);
                assert_eq!(members.len(), 2);
            }
            MessageGroup::Single { .. } => panic!("expected Grouped at index 0"),
        }
        assert_matches!(groups[1], MessageGroup::Single { .. });
        assert_matches!(groups[2], MessageGroup::Single { .. });
    }

    #[test]
    fn group_messages_streaming_breaks_group() {
        let msgs = vec![
            make_read_msg("a.rs"),
            make_streaming_read_msg("b.rs"),
            make_read_msg("c.rs"),
        ];
        let groups = group_messages(&msgs);
        // streaming msg can't be grouped → [Single, Single, Single]
        assert_eq!(groups.len(), 3);
        assert!(
            groups
                .iter()
                .all(|g| matches!(g, MessageGroup::Single { .. }))
        );
    }

    #[test]
    fn group_messages_single_not_grouped() {
        let msgs = vec![make_read_msg("only.rs")];
        let groups = group_messages(&msgs);
        assert_eq!(groups.len(), 1);
        assert_matches!(groups[0], MessageGroup::Single { .. });
    }

    /// Regression test for #6383: the `MessageGroup::Single` arm of `collect_message_lines_from`
    /// must apply the completion flash style to a lone (non-grouped) completed tool message,
    /// the same way the `MessageGroup::Grouped` arm already applies it to grouped tool cells.
    /// Drives the real `collect_message_lines_from` render path (not `patch_flash_style` in
    /// isolation) with a completed tool message whose index is in `flash_groups`, mirroring how
    /// `App::maybe_flash_completed_group` records a flash for `group_size` == 1 runs.
    #[test]
    fn single_tool_message_flash_applies_style() {
        let theme = Theme::default();
        let messages = vec![make_tool_msg("$ echo hi\nhi")];
        let flash_style = ratatui::style::Style::default().fg(ratatui::style::Color::Magenta);

        let mut cache = crate::app::RenderCache::default();
        let (flashed_lines, _, _) = collect_message_lines_from(
            &messages,
            None,
            &mut cache,
            80,
            76,
            &theme,
            false,
            ToolDensity::Inline,
            false,
            0,
            false,
            0,
            &std::collections::HashSet::from([0]),
            flash_style,
            None,
        );
        let flashed_has_magenta = flashed_lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.fg == Some(ratatui::style::Color::Magenta));
        assert!(
            flashed_has_magenta,
            "Single-arm tool message must receive flash_style when its index is in flash_groups"
        );

        let mut cache = crate::app::RenderCache::default();
        let (unflashed_lines, _, _) = collect_message_lines_from(
            &messages,
            None,
            &mut cache,
            80,
            76,
            &theme,
            false,
            ToolDensity::Inline,
            false,
            0,
            false,
            0,
            &std::collections::HashSet::new(),
            flash_style,
            None,
        );
        let unflashed_has_magenta = unflashed_lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.fg == Some(ratatui::style::Color::Magenta));
        assert!(
            !unflashed_has_magenta,
            "tool message must not carry flash_style when its index is absent from flash_groups"
        );
    }

    #[test]
    fn group_messages_edit_is_groupable() {
        let msgs = vec![
            make_write_msg("a.rs"),
            make_write_msg("b.rs"),
            make_write_msg("c.rs"),
        ];
        let groups = group_messages(&msgs);
        assert_eq!(groups.len(), 1, "write_file is Edit — now groupable");
        assert_matches!(groups[0], MessageGroup::Grouped { .. });
    }

    /// Regression test for #5743: `group_messages` must read `ChatMessage.is_mcp` (set via
    /// `with_is_mcp`/the agent-event path) rather than always classifying as a non-MCP kind.
    #[test]
    fn group_messages_mcp_tool_classified_as_mcp() {
        let msgs = vec![
            make_mcp_msg("github_search_issues"),
            make_mcp_msg("github_create_issue"),
        ];
        let groups = group_messages(&msgs);
        assert_eq!(
            groups.len(),
            1,
            "two MCP tool calls must fold into one group"
        );
        match &groups[0] {
            MessageGroup::Grouped { kind, members, .. } => {
                assert_eq!(*kind, ToolKind::Mcp);
                assert_eq!(members.len(), 2);
            }
            MessageGroup::Single { .. } => panic!("expected Grouped"),
        }
    }

    /// An MCP-origin call and a native call sharing the same tool name must NOT be folded into
    /// the same group — `is_mcp` must dominate `tool_name` in the `ToolKind` used for grouping.
    #[test]
    fn group_messages_mcp_and_native_same_name_not_grouped_together() {
        let mut native = make_shell_msg("ls");
        native.tool_name = Some("bash".into());
        let mut mcp = make_mcp_msg("bash");
        mcp.tool_name = Some("bash".into());
        let msgs = vec![native, mcp];
        let groups = group_messages(&msgs);
        assert_eq!(
            groups.len(),
            2,
            "same tool_name but different is_mcp must break the group"
        );
        assert_matches!(groups[0], MessageGroup::Single { .. });
        assert_matches!(groups[1], MessageGroup::Single { .. });
    }

    #[test]
    fn group_messages_other_not_groupable() {
        let make_other = |name: &str| {
            let mut m = make_chat_msg(crate::app::MessageRole::Tool, name);
            m.tool_name = None;
            m
        };
        let msgs = vec![make_other("a"), make_other("b"), make_other("c")];
        let groups = group_messages(&msgs);
        assert_eq!(groups.len(), 3, "nameless tools (Other) remain ungrouped");
        assert!(
            groups
                .iter()
                .all(|g| matches!(g, MessageGroup::Single { .. }))
        );
    }

    #[test]
    fn group_messages_empty_slice() {
        let groups = group_messages(&[]);
        assert!(groups.is_empty());
    }

    #[test]
    fn group_messages_group_at_end_of_slice() {
        let msgs = vec![
            make_chat_msg(crate::app::MessageRole::User, "hello"),
            make_read_msg("x.rs"),
            make_read_msg("y.rs"),
        ];
        let groups = group_messages(&msgs);
        assert_eq!(groups.len(), 2);
        assert_matches!(groups[0], MessageGroup::Single { .. });
        match &groups[1] {
            MessageGroup::Grouped { kind, members, .. } => {
                assert_eq!(*kind, ToolKind::Explore);
                assert_eq!(members.len(), 2);
            }
            MessageGroup::Single { .. } => panic!("expected Grouped at index 1"),
        }
    }

    #[test]
    fn render_grouped_cell_explore_summary() {
        let theme = Theme::default();
        let msgs: Vec<_> = (0..5)
            .map(|i| make_read_msg(&format!("src/f{i}.rs")))
            .collect();
        let refs: Vec<&crate::app::ChatMessage> = msgs.iter().collect();
        let lines =
            render_grouped_tool_cell(ToolKind::Explore, &refs, ToolDensity::Inline, &theme, 200);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("Explored"), "summary must say Explored");
        assert!(text.contains('5'), "summary must include count 5");
        assert!(text.contains("files"), "summary must say files");
    }

    #[test]
    fn render_grouped_cell_run_summary() {
        let theme = Theme::default();
        let msgs: Vec<_> = (0..3).map(|i| make_shell_msg(&format!("cmd{i}"))).collect();
        let refs: Vec<&crate::app::ChatMessage> = msgs.iter().collect();
        let lines =
            render_grouped_tool_cell(ToolKind::Run, &refs, ToolDensity::Inline, &theme, 200);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("Ran"), "summary must say Ran");
        assert!(text.contains('3'), "summary must include count 3");
        assert!(text.contains("commands"), "summary must say commands");
    }

    #[test]
    fn render_grouped_cell_compact_no_sublist() {
        let theme = Theme::default();
        let msgs: Vec<_> = (0..3).map(|i| make_read_msg(&format!("f{i}.rs"))).collect();
        let refs: Vec<&crate::app::ChatMessage> = msgs.iter().collect();
        let lines =
            render_grouped_tool_cell(ToolKind::Explore, &refs, ToolDensity::Compact, &theme, 200);
        // Compact: summary only, no sub-list items
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("Explored"), "compact: summary present");
        assert!(!text.contains("f0.rs"), "compact: no sub-list items");
        assert!(
            text.contains("press 'e' to expand"),
            "compact: expand affordance shown"
        );
    }

    #[test]
    fn render_grouped_cell_inline_caps_at_8() {
        let theme = Theme::default();
        let msgs: Vec<_> = (0..10)
            .map(|i| make_read_msg(&format!("f{i}.rs")))
            .collect();
        let refs: Vec<&crate::app::ChatMessage> = msgs.iter().collect();
        let lines =
            render_grouped_tool_cell(ToolKind::Explore, &refs, ToolDensity::Inline, &theme, 200);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("f0.rs"), "inline: first item visible");
        assert!(text.contains("f7.rs"), "inline: 8th item visible");
        assert!(
            !text.contains("f8.rs"),
            "inline: 9th item hidden beyond cap"
        );
        assert!(text.contains("more"), "inline: overflow hint shown");
    }

    #[test]
    fn collect_message_lines_groups_reads_end_to_end() {
        let theme = Theme::default();
        let messages: Vec<_> = (0..5)
            .map(|i| make_read_msg(&format!("src/f{i}.rs")))
            .collect();
        let mut cache = crate::app::RenderCache::default();
        let (lines, _, _) = collect_message_lines_from(
            &messages,
            None,
            &mut cache,
            80,
            76,
            &theme,
            false,
            ToolDensity::Inline,
            false,
            0,
            false,
            0,
            &std::collections::HashSet::new(),
            ratatui::style::Style::default(),
            None,
        );
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            text.contains("Explored"),
            "5 read_file calls must render as grouped 'Explored N files'; got: {text:?}"
        );
        assert!(text.contains('5'), "group must mention count 5");
    }

    #[test]
    fn wrap_spans_cjk_wraps_at_column_boundary() {
        // "AB日CD": A=1, B=1, 日=2, C=1, D=1 → total width=6
        // max_width=4: "AB日" fills exactly 4 cols → "CD" wraps to next line
        let spans = vec![Span::raw("AB日CD")];
        let lines = wrap_spans(spans, 4);
        assert_eq!(lines.len(), 2, "expected 2 lines; got {lines:?}");
        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(first, "AB日", "first line should be 'AB日'; got {first:?}");
        let second: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(second, "CD", "second line should be 'CD'; got {second:?}");
    }

    #[test]
    fn wrap_spans_emoji_wraps_at_column_boundary() {
        // "ab🎉cd": a=1, b=1, 🎉=2, c=1, d=1 → total width=6
        // max_width=4: "ab🎉" fills exactly 4 cols → "cd" wraps
        let spans = vec![Span::raw("ab🎉cd")];
        let lines = wrap_spans(spans, 4);
        assert_eq!(lines.len(), 2, "expected 2 lines; got {lines:?}");
        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(first, "ab🎉", "first line should be 'ab🎉'; got {first:?}");
    }

    #[test]
    fn wrap_spans_all_cjk_wraps_correctly() {
        // "日本語テ": each 2 cols → total 8; max_width=4 → 2 lines of 2 chars each
        let spans = vec![Span::raw("日本語テ")];
        let lines = wrap_spans(spans, 4);
        assert_eq!(lines.len(), 2, "expected 2 lines; got {lines:?}");
        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(first, "日本", "first line should be '日本'; got {first:?}");
        let second: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            second, "語テ",
            "second line should be '語テ'; got {second:?}"
        );
    }

    #[test]
    fn emit_table_cjk_cell_column_width() {
        // "测试" = 2 CJK chars, display width = 4 terminal columns
        // The rendered top border for that column must be ─────── (4+2 = 6 dashes),
        // and the cell line must contain " 测试  " (1 space + 2 chars + 2 spaces for padding
        // to reach width=4) — total cell content width = 1 + 4 + 1 = 6 cols.
        let theme = crate::theme::Theme::default();
        let base = ratatui::style::Style::default();
        let (lines, _) = render_md("| CJK |\n| --- |\n| 测试 |", base, &theme);
        let all_text: String = lines
            .iter()
            .flat_map(|(_kind, spans)| spans.iter().map(|s| s.content.as_ref()))
            .collect::<Vec<_>>()
            .join("");
        // Column width must be 4 (display width of "测试"), not 2 (char count).
        // The top border for a width-4 column is "──────" (4+2 dashes inside ┌ and ┬/┐).
        assert!(
            all_text.contains("──────"),
            "border must be 6 dashes for a display-width-4 CJK cell; got: {all_text:?}"
        );
        // The cell row must pad correctly: " 测试  " (1 leading space + 4 cols + 1 trailing = 6)
        assert!(
            all_text.contains(" 测试  ") || all_text.contains(" 测试 "),
            "cell must be padded to display width 4; got: {all_text:?}"
        );
    }

    // ── LineKind / code block presentation tests ────────────────────────────

    #[test]
    fn code_block_lines_tagged_code_block() {
        let theme = Theme::default();
        let (tagged, _) = render_md(
            "```python\nprint('hi')\n```",
            theme.assistant_message,
            &theme,
        );
        assert_ne!(tagged.len(), 0);
        for (kind, _) in &tagged {
            assert_eq!(
                *kind,
                LineKind::CodeBlock,
                "expected CodeBlock tag on every code block line"
            );
        }
    }

    #[test]
    fn normal_lines_not_tagged_code_block() {
        let theme = Theme::default();
        let (tagged, _) = render_md("hello world", theme.assistant_message, &theme);
        for (kind, _) in &tagged {
            assert_eq!(*kind, LineKind::Normal);
        }
    }

    #[test]
    fn code_block_header_contains_lang_and_hint() {
        let theme = Theme::default();
        let (tagged, _) = render_md("```rust\nlet x = 1;\n```", theme.assistant_message, &theme);
        let header_text: String = tagged[0].1.iter().map(|s| s.content.as_ref()).collect();
        assert!(header_text.contains("rust"), "header must show lang");
        assert!(header_text.contains("Ctrl+Y"), "header must show copy hint");
    }

    #[test]
    fn empty_code_block_tagged_correctly() {
        let theme = Theme::default();
        let (tagged, _) = render_md("```\n```", theme.assistant_message, &theme);
        assert_ne!(tagged.len(), 0);
        for (kind, _) in &tagged {
            assert_eq!(*kind, LineKind::CodeBlock);
        }
    }

    #[test]
    fn text_code_text_no_bleed() {
        let theme = Theme::default();
        let md = "before\n```rust\ncode\n```\nafter";
        let (tagged, _) = render_md(md, theme.assistant_message, &theme);
        let first = &tagged[0];
        assert_eq!(
            first.0,
            LineKind::Normal,
            "prose before code must be Normal"
        );
        let last = tagged.last().unwrap();
        assert_eq!(last.0, LineKind::Normal, "prose after code must be Normal");
    }

    #[test]
    fn pad_code_block_lines_fills_to_width() {
        let theme = Theme::default();
        let spans = vec![Span::raw("hi")];
        let line = Line::from(spans);
        let padded = pad_code_block_lines(vec![line], LineKind::CodeBlock, 10, &theme);
        let total_width: usize = padded[0].spans.iter().map(|s| s.content.width()).sum();
        assert_eq!(total_width, 10, "padded line must fill wrap_width");
    }

    #[test]
    fn pad_code_block_lines_noop_for_normal() {
        let theme = Theme::default();
        let spans = vec![Span::raw("hi")];
        let line = Line::from(spans);
        let result = pad_code_block_lines(vec![line], LineKind::Normal, 10, &theme);
        assert_eq!(result[0].spans.len(), 1);
    }

    #[test]
    fn pad_code_block_lines_noop_for_zero_width() {
        let theme = Theme::default();
        let spans = vec![Span::raw("hi")];
        let line = Line::from(spans);
        let result = pad_code_block_lines(vec![line], LineKind::CodeBlock, 0, &theme);
        assert_eq!(result[0].spans.len(), 1);
    }

    #[test]
    fn code_block_bg_style_applied() {
        let theme = Theme::default();
        assert!(
            theme.code_block.bg.is_some(),
            "code_block style must have a background colour"
        );
    }

    #[test]
    fn two_adjacent_code_blocks_both_tagged() {
        let theme = Theme::default();
        let md = "```rust\nfoo\n```\n```python\nbar\n```";
        let (tagged, _) = render_md(md, theme.assistant_message, &theme);
        assert!(
            tagged.len() >= 4,
            "two code blocks must produce at least 4 tagged lines"
        );
        for (kind, _) in &tagged {
            assert_eq!(*kind, LineKind::CodeBlock);
        }
    }

    #[test]
    fn highlighted_code_spans_carry_surface_bg() {
        let theme = Theme::default();
        // Rust is always highlighted (registered in SYNTAX_HIGHLIGHTER).
        let (tagged, _) = render_md("```rust\nlet x = 1;\n```", theme.assistant_message, &theme);
        // Collect all non-gutter spans from content lines (skip header/footer rules).
        let surface_bg = theme.code_block.bg;
        assert!(
            surface_bg.is_some(),
            "code_block must have a bg for this test to be meaningful"
        );
        for (kind, spans) in &tagged {
            if *kind != LineKind::CodeBlock {
                continue;
            }
            for span in spans {
                // Skip the gutter prefix ("  ") and rule-only lines.
                if span.content.trim().is_empty() || span.content.contains('\u{2500}') {
                    continue;
                }
                assert_eq!(
                    span.style.bg, surface_bg,
                    "syntax-highlighted span {:?} must carry surface bg",
                    span.content
                );
            }
        }
    }

    #[test]
    fn streaming_incomplete_code_block_produces_lines() {
        // An unclosed fenced block (mid-stream) must still render content lines
        // so that Ctrl+Y can copy whatever has arrived so far.
        let theme = Theme::default();
        let streaming_content = "```rust\nlet x = 1;\nfn foo() {";
        let (tagged, _) = render_md(streaming_content, theme.assistant_message, &theme);
        assert!(
            !tagged.is_empty(),
            "streaming-incomplete block must produce lines"
        );
        assert!(
            tagged.iter().any(|(k, _)| *k == LineKind::CodeBlock),
            "streaming-incomplete block must have at least one CodeBlock-tagged line"
        );
    }

    // ── Transcript search: highlighting + line_offset_of_message (issue #6023) ─────

    #[test]
    fn highlight_span_splits_matching_substring() {
        let span = Span::styled("hello world".to_owned(), Style::default());
        let query: Vec<char> = "world".chars().collect();
        let out = highlight_span(
            span,
            &query,
            Style::default().bg(ratatui::style::Color::Yellow),
        );
        let text: String = out.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "hello world");
        assert!(
            out.iter()
                .any(|s| s.content == "world" && s.style.bg == Some(ratatui::style::Color::Yellow))
        );
    }

    #[test]
    fn highlight_span_case_insensitive() {
        let span = Span::styled("Hello WORLD".to_owned(), Style::default());
        let query: Vec<char> = "world".chars().collect();
        let out = highlight_span(
            span,
            &query,
            Style::default().bg(ratatui::style::Color::Yellow),
        );
        assert!(out.iter().any(|s| s.content.eq_ignore_ascii_case("world")
            && s.style.bg == Some(ratatui::style::Color::Yellow)));
    }

    #[test]
    fn highlight_span_no_match_returns_original() {
        let span = Span::styled("hello".to_owned(), Style::default());
        let query: Vec<char> = "xyz".chars().collect();
        let out = highlight_span(span, &query, Style::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content, "hello");
    }

    #[test]
    fn highlight_span_never_panics_on_unicode() {
        // Regression guard: must not panic when a multi-byte-lowering character (e.g.
        // Turkish dotted capital İ) appears near a match boundary.
        let span = Span::styled("İstanbul world İstanbul".to_owned(), Style::default());
        let query: Vec<char> = "world".chars().collect();
        let out = highlight_span(span, &query, Style::default());
        let text: String = out.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "İstanbul world İstanbul");
    }

    fn make_app_with_messages(count: usize, tool_output_lines: usize) -> (crate::App, usize) {
        use std::fmt::Write as _;

        let (user_tx, _user_rx) = tokio::sync::mpsc::channel(16);
        let (_agent_tx, agent_rx) = tokio::sync::mpsc::channel(16);
        let mut app = crate::App::new(user_tx, agent_rx);
        app.sessions.current_mut().messages.clear();
        app.sessions.current_mut().show_splash = false;
        for i in 0..count {
            app.sessions.current_mut().messages.push(make_chat_msg(
                crate::app::MessageRole::Assistant,
                &format!("filler message {i}"),
            ));
        }
        let mut output = "$ big-command".to_owned();
        for i in 0..tool_output_lines {
            let _ = write!(output, "\nline{i}");
        }
        let tool_idx = app.sessions.current().messages.len();
        app.sessions
            .current_mut()
            .messages
            .push(make_tool_msg(&output));
        for i in 0..count {
            app.sessions.current_mut().messages.push(make_chat_msg(
                crate::app::MessageRole::Assistant,
                &format!("trailer message {i}"),
            ));
        }
        (app, tool_idx)
    }

    #[test]
    fn line_offset_of_message_none_before_first_draw() {
        let (mut app, tool_idx) = make_app_with_messages(5, 20);
        assert_eq!(app.line_offset_of_message(tool_idx), None);
    }

    #[test]
    fn line_offset_of_message_scrolls_collapsed_tool_anchor_into_view() {
        // S4 (mandatory): a match inside a currently-collapsed tool-output block must
        // scroll to the message's visible anchor (its header row, always rendered),
        // not a position computed as if the block were expanded.
        let (mut app, tool_idx) = make_app_with_messages(30, 20);
        assert!(!app.tool_expanded(), "tool output starts collapsed");

        // Populate app.last_layout via a real draw pass.
        let _ = crate::test_utils::render_to_string(100, 20, |frame, _area| {
            app.draw(frame);
        });

        let offset_collapsed = app
            .line_offset_of_message(tool_idx)
            .expect("layout is populated after draw()");

        // Toggle to expanded and recompute — since the collapsed cell renders far fewer
        // lines (head+tail+ellipsis) than the fully expanded 21-line block, the two
        // computed offsets must differ; this proves the helper reads the live
        // tool_expanded flag rather than a hardcoded always-expanded layout.
        app.sessions.current_mut().render_cache.clear();
        let effects =
            crate::app::reducer::reduce(&mut app, crate::app::action::Action::ToggleToolExpanded);
        crate::app::reducer::run_effects(&mut app, effects);
        assert!(app.tool_expanded());
        let offset_expanded = app
            .line_offset_of_message(tool_idx)
            .expect("layout still populated");

        assert_ne!(
            offset_collapsed, offset_expanded,
            "collapsed and expanded layouts must scroll to different offsets for the same message"
        );

        // Applying the collapsed-state offset must bring the tool message's header
        // (its always-visible anchor, e.g. the tool name) into the rendered viewport.
        app.sessions.current_mut().render_cache.clear();
        let effects =
            crate::app::reducer::reduce(&mut app, crate::app::action::Action::ToggleToolExpanded);
        crate::app::reducer::run_effects(&mut app, effects);
        assert!(!app.tool_expanded());
        app.sessions.current_mut().scroll_offset = offset_collapsed;
        let output = crate::test_utils::render_to_string(100, 20, |frame, _area| {
            app.draw(frame);
        });
        assert!(
            output.contains("bash"),
            "scrolling to the collapsed tool message's offset must show its header anchor; got: {output}"
        );
    }

    #[test]
    fn line_offset_of_message_out_of_range_returns_none() {
        let (mut app, _tool_idx) = make_app_with_messages(2, 5);
        let _ = crate::test_utils::render_to_string(100, 20, |frame, _area| {
            app.draw(frame);
        });
        assert_eq!(app.line_offset_of_message(9999), None);
    }
}
