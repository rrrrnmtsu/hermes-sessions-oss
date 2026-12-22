//! Render-only full-frame library panels. No keys, actions, or body-copy access.
use crate::panel_view::{PanelField, PanelView};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Library modals own the entire frame, including the old UI's footer.
pub fn panel_area(area: Rect) -> Rect {
    area
}

/// Reader viewport after the border, one summary row, and one footer row.
/// State/scroll calculations must use this same rectangle and Wrap settings.
pub fn text_area(area: Rect) -> Rect {
    let inner = Block::default()
        .borders(Borders::ALL)
        .inner(panel_area(area));
    Rect::new(
        inner.x,
        inner.y.saturating_add(inner.height.min(1)),
        inner.width,
        inner.height.saturating_sub(2),
    )
}

pub fn draw(frame: &mut Frame, panel: &PanelView) {
    let area = panel_area(frame.area());
    let block = Block::default()
        .borders(Borders::ALL)
        .title(label(&panel.title))
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let summary = Rect::new(inner.x, inner.y, inner.width, inner.height.min(1));
    if panel.text.is_some()
        && let Some(field) = panel
            .fields
            .iter()
            .find(|field| field.focused)
            .or(panel.fields.first())
    {
        // Find replaces only the summary row. The Reader body retains the
        // exact shared viewport used by state, wrapping, and hit positions.
        draw_field(frame, summary, field);
    } else {
        frame.render_widget(Paragraph::new(label(&panel.summary)), summary);
    }
    let footer = Rect::new(
        inner.x,
        inner.bottom().saturating_sub(inner.height.min(1)),
        inner.width,
        inner.height.min(1),
    );
    frame.render_widget(
        Paragraph::new(footer_label(&panel.footer, usize::from(footer.width)))
            .style(Style::default().fg(Color::Cyan)),
        footer,
    );
    let body = text_area(area);
    if let Some(text) = &panel.text {
        let total = Paragraph::new(text.clone())
            .wrap(Wrap { trim: false })
            .line_count(body.width);
        let max_scroll = total.saturating_sub(usize::from(body.height));
        let position = usize::from(panel.scroll).min(max_scroll);
        frame.render_widget(
            Paragraph::new(text.clone())
                .wrap(Wrap { trim: false })
                .scroll((position as u16, 0)),
            body,
        );
        let bottom = position.saturating_add(usize::from(body.height)).min(total);
        let top = if bottom > position { position + 1 } else { 0 };
        let end = if bottom == total && total > 0 && body.height > 0 {
            "末尾 "
        } else {
            ""
        };
        frame.render_widget(
            Block::default()
                .borders(Borders::BOTTOM | Borders::LEFT | Borders::RIGHT)
                .border_style(Style::default().fg(Color::Cyan))
                .title_bottom(format!(" {end}{top}-{bottom}/{total} ")),
            area,
        );
        if body.width > 0 && body.height > 0 {
            // Border-only scrollbar: never change the shared wrapping width.
            let bar_area = Rect::new(area.right() - 1, body.y, 1, body.height);
            let mut state = ScrollbarState::new(max_scroll + 1)
                .position(position)
                .viewport_content_length(usize::from(body.height));
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .track_symbol(Some("░"))
                    .track_style(Style::default().fg(Color::DarkGray))
                    .thumb_symbol("█")
                    .thumb_style(Style::default().fg(Color::Cyan)),
                bar_area,
                &mut state,
            );
        }
        return;
    }
    let fields_height = panel.fields.len().min(usize::from(body.height));
    let field_start = panel
        .fields
        .iter()
        .position(|field| field.focused)
        .map_or(0, |index| {
            index.saturating_add(1).saturating_sub(fields_height)
        });
    for (index, field) in panel
        .fields
        .iter()
        .skip(field_start)
        .take(fields_height)
        .enumerate()
    {
        draw_field(
            frame,
            Rect::new(body.x, body.y.saturating_add(index as u16), body.width, 1),
            field,
        );
    }
    let list_area = Rect::new(
        body.x,
        body.y.saturating_add(fields_height as u16),
        body.width,
        body.height.saturating_sub(fields_height as u16),
    );
    let items = panel.rows.iter().map(|row| {
        ListItem::new(vec![
            Line::from(label(&row.label)),
            Line::styled(label(&row.detail), Style::default().fg(Color::DarkGray)),
        ])
    });
    let mut state = ListState::default();
    // List internally clamps invalid indices; that could highlight another
    // action than the one the state actually names. Reject, never repair.
    state.select(panel.selected.filter(|&index| index < panel.rows.len()));
    frame.render_stateful_widget(
        List::new(items).highlight_symbol("> ").highlight_style(
            Style::default()
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        list_area,
        &mut state,
    );
}

fn draw_field(frame: &mut Frame, area: Rect, field: &PanelField) {
    let field_label = clip(
        &label(&field.label),
        usize::from(area.width.saturating_sub(6) / 2),
        false,
    );
    let prefix = format!("{} {field_label}: ", if field.focused { ">" } else { " " });
    // One cell stays free for the real cursor after the value (IME).
    let reserve = usize::from(field.focused);
    let width = usize::from(area.width).saturating_sub(prefix.width() + reserve);
    let value = clip(&label(&field.value), width, field.focused);
    let col = prefix.width() + value.width();
    frame.render_widget(
        Paragraph::new(format!("{prefix}{value}")).style(if field.focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }),
        area,
    );
    if field.focused {
        crate::ui::set_cursor_in(frame, area, col);
    }
}

/// Display only: never use this transform for identifiers or action payloads.
pub(crate) fn label(input: &str) -> String {
    crate::sanitize::sanitize_for_display(input)
        .chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect()
}

fn footer_label(input: &str, width: usize) -> String {
    let input = label(input);
    if input.width() <= width {
        return input;
    }
    if width < 3 {
        return clip(&input, width, true);
    }
    // Preserve both the leading action and trailing cancellation hint from
    // the DTO; indicate omitted middle controls instead of silently clipping.
    let left = width.div_ceil(2);
    let prefix = clip(&input, left, false);
    let suffix = clip(&input, width - left + 1, true);
    format!("{prefix}{}", suffix.strip_prefix('…').unwrap_or(&suffix))
}

fn clip(input: &str, width: usize, tail: bool) -> String {
    if input.width() <= width {
        return input.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut chars = Vec::new();
    let candidates: Box<dyn Iterator<Item = char>> = if tail {
        Box::new(input.chars().rev())
    } else {
        Box::new(input.chars())
    };
    for ch in candidates {
        let cells = ch.width().unwrap_or(0);
        if used + cells > width - 1 {
            break;
        }
        used += cells;
        chars.push(ch);
    }
    if tail {
        chars.reverse();
        format!("…{}", chars.into_iter().collect::<String>())
    } else {
        format!("{}…", chars.into_iter().collect::<String>())
    }
}
