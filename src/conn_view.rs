//! Round 11 (slice conn): the action sheet (やり直し / 分岐 / 直して送る),
//! a centred box over the input box. Text arrives sanitized from the app.
use crate::app::{App, Mode};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if app.mode != Mode::Compose || area.width < 10 || area.height < 5 {
        return;
    }
    let Some((title, lines, hint)) = app.conn_sheet_lines() else {
        return;
    };
    let width = area.width.saturating_sub(4).clamp(10, 100);
    let inner_w = width.saturating_sub(2).max(1) as usize;
    let rows: usize = lines
        .iter()
        .map(|(t, _)| crate::wrap::display_width(t).div_ceil(inner_w).max(1))
        .sum();
    let height = (rows as u16 + 2).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let body: Vec<Line<'static>> = lines
        .into_iter()
        .map(|(text, strong)| {
            if strong {
                Line::styled(
                    text,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Line::from(text)
            }
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(" {title} "))
        .title_bottom(Line::from(format!(" {hint} ")));
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(body).wrap(Wrap { trim: false }).block(block),
        rect,
    );
}
