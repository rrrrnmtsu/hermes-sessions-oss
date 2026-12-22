//! Round 13 (slice btw): the `/btw` side sheet, a tall centred box over the
//! input box. Text arrives sanitized from the app.
use crate::app::{App, BTW_TITLE, Mode};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if app.mode != Mode::Compose || area.width < 12 || area.height < 6 {
        return;
    }
    let (Some(sheet), Some((lines, footer))) = (app.btw.sheet.as_ref(), app.btw_sheet_lines())
    else {
        return;
    };
    let width = area.width.saturating_sub(4).clamp(10, 110);
    let height = area.height.saturating_sub(2).clamp(5, 40);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let body: Vec<Line<'static>> = lines
        .into_iter()
        .map(|(text, tag)| {
            let style = match tag {
                1 => Style::default().fg(Color::DarkGray),
                2 => Style::default().add_modifier(Modifier::BOLD),
                3 => Style::default().fg(Color::Red),
                4 => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                _ => Style::default(),
            };
            Line::styled(text, style)
        })
        .collect();
    let para = Paragraph::new(body).wrap(Wrap { trim: false });
    let inner_w = width.saturating_sub(2).max(1);
    let inner_h = height.saturating_sub(2).max(1);
    let total = para.line_count(inner_w) as u16;
    let max = total.saturating_sub(inner_h);
    sheet.max_scroll.set(max);
    sheet.page.set(inner_h.saturating_sub(1).max(1));
    let scroll = if sheet.follow {
        max
    } else {
        sheet.scroll.min(max)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta))
        .title(format!(" {BTW_TITLE} "))
        .title_bottom(Line::from(format!(" {footer} ")));
    frame.render_widget(Clear, rect);
    frame.render_widget(para.scroll((scroll, 0)).block(block), rect);
}
