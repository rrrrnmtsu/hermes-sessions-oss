//! Drawing the queue panel (`Ctrl-X Q`) over the box: numbered reserved
//! messages, the selected one highlighted, or the one being edited with a
//! real cursor. Text is sanitized; nothing here changes state.
use crate::app::{App, QUEUE_EDIT_HINT, QUEUE_PANEL_HINT};
use crate::sanitize::sanitize_for_display;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// One row of the list: `› 2. first line … (+3行)`, cut to `width` cells.
fn item_line(i: usize, text: &str, selected: bool, width: usize) -> Line<'static> {
    let clean = sanitize_for_display(text);
    let mut lines = clean.lines();
    let first = lines.next().unwrap_or("").to_string();
    let more = lines.count();
    let suffix = if more > 0 {
        format!(" (+{more}行)")
    } else {
        String::new()
    };
    let head = format!("{}{}. ", if selected { "› " } else { "  " }, i + 1);
    let room = width.saturating_sub(head.width() + suffix.width());
    let body = if first.width() <= room {
        first
    } else {
        let mut body = String::new();
        for c in first.chars() {
            if body.width() + c.width().unwrap_or(0) + 1 > room {
                break;
            }
            body.push(c);
        }
        body.push('…');
        body
    };
    let style = if selected {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Line::from(vec![
        Span::styled(format!("{head}{body}"), style),
        Span::styled(suffix, dim()),
    ])
}

pub fn draw_queue_panel(frame: &mut Frame, area: Rect, app: &App) {
    let Some((panel, queued)) = app.queue_panel_view() else {
        return;
    };
    if area.width < 12 || area.height < 6 {
        return;
    }
    let width = area.width.saturating_sub(4).min(90);
    let inner_w = usize::from(width.saturating_sub(2));
    let mut lines: Vec<Line> = Vec::new();
    let mut cursor = None;
    let hint = match &panel.editing {
        Some(edit) => {
            lines.push(Line::from(Span::styled(
                format!("{} 件目を編集中 (保存しても送りません)", edit.index + 1),
                dim(),
            )));
            let (rows, (row, col)) = edit.input.layout(inner_w.max(1));
            cursor = Some((lines.len() + row, col));
            lines.extend(
                rows.into_iter()
                    .map(|r| Line::from(sanitize_for_display(&r))),
            );
            QUEUE_EDIT_HINT
        }
        None => {
            lines.push(Line::from(Span::styled("送られるのは上から順です", dim())));
            let sel = panel.sel.min(queued.len() - 1);
            lines.extend(
                queued
                    .iter()
                    .enumerate()
                    .map(|(i, q)| item_line(i, q, i == sel, inner_w)),
            );
            QUEUE_PANEL_HINT
        }
    };
    let hint_lines = Paragraph::new(hint)
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2))
        .max(1);
    let max_h = area.height.saturating_sub(2);
    let body_room = usize::from(max_h.saturating_sub(2)).saturating_sub(hint_lines);
    // Keep the selected row (or the cursor) visible when the list is long.
    let focus = cursor.map_or(panel.sel.min(queued.len() - 1) + 1, |(r, _)| r);
    let skip = (focus + 1).saturating_sub(body_room.max(1));
    let shown: Vec<Line> = lines.into_iter().skip(skip).take(body_room).collect();
    let height = (shown.len() + hint_lines + 2).min(usize::from(max_h)) as u16;
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    let shown_len = shown.len();
    let mut all = shown;
    all.push(Line::from(Span::styled(
        hint,
        Style::default().fg(Color::Yellow),
    )));
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(all).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(format!(" 予約 {} 件 ", queued.len())),
        ),
        rect,
    );
    if let Some((row, col)) = cursor
        && row >= skip
        && row - skip < shown_len
    {
        let y = rect.y + 1 + (row - skip) as u16;
        let x = rect.x + 1 + (col as u16).min(width.saturating_sub(3));
        frame.set_cursor_position((x, y));
    }
}
