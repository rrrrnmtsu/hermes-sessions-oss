//! r12-attn: drawing the attention inbox sheet and the stuck-agent card.
//! Text comes sanitized from the app side and is cut to width here;
//! nothing here changes state.
use crate::app::{App, INBOX_EMPTY, INBOX_HINT, INBOX_TITLE, InboxKind};
use crate::sanitize::sanitize_for_display;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::time::Instant;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

fn fit(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + c.width().unwrap_or(0) + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

fn kind_color(kind: InboxKind) -> Color {
    match kind {
        InboxKind::Approval | InboxKind::Clarify => Color::Yellow,
        InboxKind::Failed => Color::Red,
        InboxKind::Unread => Color::Green,
        InboxKind::Quiet => Color::LightRed,
        InboxKind::Watching => Color::Cyan,
    }
}

/// `3分前` style age of an item.
fn age(since: Instant, now: Instant) -> String {
    let s = now.saturating_duration_since(since).as_secs();
    match s {
        0..60 => format!("{s}秒前"),
        60..3600 => format!("{}分前", s / 60),
        _ => format!("{}時間前", s / 3600),
    }
}

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    let Some((items, sel)) = app.inbox_view() else {
        return;
    };
    if area.width < 12 || area.height < 6 {
        return;
    }
    let width = area.width.saturating_sub(4).min(100);
    let inner = usize::from(width.saturating_sub(2));
    let hint_rows = Paragraph::new(INBOX_HINT)
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2))
        .max(1);
    let now = Instant::now();
    let mut lines: Vec<Line> = Vec::new();
    if items.is_empty() {
        lines.push(Line::from(INBOX_EMPTY));
    }
    let room = usize::from(area.height.saturating_sub(4)).saturating_sub(hint_rows + 1);
    let first = sel.saturating_sub(room.saturating_sub(1));
    for (i, item) in items.iter().enumerate().skip(first).take(room.max(1)) {
        let badge = format!("{} ", item.kind.badge());
        let watch = if item.watched && item.kind != InboxKind::Watching {
            " ◎"
        } else {
            ""
        };
        let rest = format!(
            "{} · {}{} · {}",
            item.place,
            age(item.since, now),
            watch,
            sanitize_for_display(&item.title)
        );
        let marker = if i == sel { "› " } else { "  " };
        let rest = fit(&rest, inner.saturating_sub(marker.width() + badge.width()));
        let base = if i == sel {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(marker, base),
            Span::styled(
                badge,
                base.fg(kind_color(item.kind)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(rest, base),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        INBOX_HINT,
        Style::default().fg(Color::DarkGray),
    )));
    let body = Paragraph::new(lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2));
    let height = (body as u16 + 2).min(area.height.saturating_sub(2)).max(4);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let title = format!(" {INBOX_TITLE} ({}) ", items.len());
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(title),
        ),
        rect,
    );
}

/// The stuck card above the input, when it shows.
pub fn stuck_lines(app: &App) -> Vec<Line<'static>> {
    app.stuck_card()
        .map(|card| {
            vec![Line::from(Span::styled(
                card,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))]
        })
        .unwrap_or_default()
}
