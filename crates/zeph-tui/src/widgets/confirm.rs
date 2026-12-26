// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthChar as _;

use crate::layout::centered_rect;
use crate::theme::Theme;

const PERCENT_WIDTH: u16 = 50;
const MIN_HEIGHT: u16 = 7;

/// Splits `text` into rows of at most `width` columns, breaking after a space where possible.
fn wrap_rows(text: &str, width: usize) -> Vec<&str> {
    let mut rows = Vec::new();
    for mut line in text.split('\n') {
        loop {
            let mut used = 0;
            let Some((overflow, _)) = line.char_indices().find(|&(_, c)| {
                used += c.width().unwrap_or(0);
                used > width
            }) else {
                break;
            };
            let end = line
                .split_at(overflow)
                .0
                .rfind(' ')
                .map_or(overflow, |space| space + 1);
            if end == 0 {
                break;
            }
            let (row, rest) = line.split_at(end);
            rows.push(row);
            line = rest;
        }
        rows.push(line);
    }
    rows
}

/// Renders the confirmation popup.
///
/// The popup grows with the prompt up to the height of `area`. The answer row is always shown; a
/// prompt that does not fit ends with a mark that says how much of it is visible.
pub fn render(prompt: &str, frame: &mut Frame, area: Rect, theme: &Theme) {
    let width = centered_rect(PERCENT_WIDTH, MIN_HEIGHT, area).width;
    let rows = wrap_rows(prompt, usize::from(width.saturating_sub(2)));
    let wanted = u16::try_from(rows.len())
        .unwrap_or(u16::MAX)
        .saturating_add(5);
    let popup = centered_rect(PERCENT_WIDTH, wanted.max(MIN_HEIGHT).min(area.height), area);

    frame.render_widget(Clear, popup);

    let inner = usize::from(popup.height.saturating_sub(2));
    let text_line =
        |row: &str| Line::from(Span::styled(row.trim_end().to_owned(), theme.panel_title));
    let mut lines = Vec::with_capacity(inner);
    if rows.len() + 3 <= inner {
        lines.push(Line::from(""));
        lines.extend(rows.iter().map(|row| text_line(row)));
        lines.push(Line::from(""));
    } else if rows.len() < inner {
        lines.extend(rows.iter().map(|row| text_line(row)));
    } else if inner > 1 {
        let visible = rows.iter().take(inner - 2);
        lines.extend(visible.clone().map(|row| text_line(row)));
        let shown: usize = visible.map(|row| row.chars().count()).sum();
        lines.push(text_line(&format!(
            "… [{shown} of {} chars]",
            prompt.chars().count()
        )));
    }
    lines.push(Line::from(Span::styled("[Y]es / [N]o", theme.highlight)));

    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme.panel_border)
                .title(" Confirm ")
                .title_alignment(Alignment::Center),
        )
        .alignment(Alignment::Center);

    frame.render_widget(paragraph, popup);
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use crate::test_utils::render_to_string;

    fn rendered(prompt: &str, width: u16, height: u16) -> String {
        let theme = crate::theme::Theme::default();
        render_to_string(width, height, |frame, area| {
            super::render(prompt, frame, area, &theme);
        })
    }

    #[test]
    fn confirm_with_prompt() {
        assert_snapshot!(rendered("Delete all files?", 60, 20));
    }

    #[test]
    fn confirm_with_long_command() {
        let prompt = format!(
            "Allow command: find . {}-delete?",
            "-name '*.log' ".repeat(8)
        );
        assert_snapshot!(rendered(&prompt, 60, 20));
    }

    #[test]
    fn confirm_on_a_short_terminal_keeps_the_answer_row() {
        let prompt = format!("Allow command: {}?", "echo step; ".repeat(40));
        assert_snapshot!(rendered(&prompt, 60, 8));
    }

    #[test]
    fn confirm_with_wide_characters() {
        let prompt = format!("Allow command: echo {}?", "漢字テキスト".repeat(6));
        assert_snapshot!(rendered(&prompt, 60, 20));
    }

    #[test]
    fn rows_break_after_a_space_and_never_exceed_the_width() {
        assert_eq!(super::wrap_rows("ab cd ef", 5), ["ab ", "cd ef"]);
        assert_eq!(super::wrap_rows("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(super::wrap_rows("漢字漢", 5), ["漢字", "漢"]);
        assert_eq!(super::wrap_rows("a\nb", 5), ["a", "b"]);
    }
}
