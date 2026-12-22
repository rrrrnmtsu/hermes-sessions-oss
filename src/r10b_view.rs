//! Round 10 (slice B): drawing the recovery view (`Ctrl-X R`) and the turn
//! verification panel (`Ctrl-X T`) over the box, full frame like the
//! diagnostics sheet. Text arrives sanitized from the app.
use crate::app::{App, RECOVERY_HINT, RECOVERY_TITLE, VERIFY_HINT, VERIFY_TITLE};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

fn sheet(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    hint: &str,
    lines: Vec<Line<'static>>,
    scroll: u16,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(" {title} "))
        .title_bottom(Line::from(format!(" {hint} ")));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(block),
        area,
    );
}

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    if app.recovery_view_open() {
        let lines = app
            .recovery_lines()
            .into_iter()
            .map(|(text, selected)| {
                if selected {
                    Line::from(Span::styled(
                        text,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ))
                } else {
                    Line::from(text)
                }
            })
            .collect();
        // Keep the selected row in view on short terminals.
        let scroll = app
            .recovery_lines()
            .iter()
            .position(|(_, s)| *s)
            .map_or(0, |p| {
                p.saturating_sub(usize::from(area.height.saturating_sub(4)) / 2)
            });
        sheet(
            frame,
            area,
            RECOVERY_TITLE,
            RECOVERY_HINT,
            lines,
            scroll as u16,
        );
    } else if app.verify_view_open() {
        let lines = app
            .verify_lines()
            .into_iter()
            .map(|text| {
                let header = text.starts_with("観測")
                    || text.starts_with("申告")
                    || text.starts_with("成果物")
                    || text.starts_with("ターン ");
                let style = if text.starts_with("申告") {
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD)
                } else if header {
                    Style::default().add_modifier(Modifier::BOLD)
                } else if text.contains("申告のみ") || text.trim_start().starts_with('✗') {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default()
                };
                Line::from(Span::styled(text, style))
            })
            .collect();
        sheet(
            frame,
            area,
            VERIFY_TITLE,
            VERIFY_HINT,
            lines,
            app.compose.verify.scroll,
        );
    }
}
