//! r12-look views: host accent on the box frame and host strip, the
//! read-only badge, the welcome-back card and the stash list.
use crate::app::{App, STASH_HINT, WELCOME_HINT};
use crate::sanitize::sanitize_for_display;
use crate::theme::Token;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

pub const READ_ONLY_BADGE: &str = " 読み取り専用 ";
pub const READ_ONLY_INPUT_TITLE: &str = "読み取り専用のホスト: 送信できません · Esc で一覧へ";

fn token(app: &App, t: Token) -> Style {
    t.style(app.look.config.render.color)
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + c.to_string().width() + 1 > max {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// The conversation frame: the host's accent on the border and a
/// read-only badge.
pub fn box_block<'a>(app: &App, block: Block<'a>) -> Block<'a> {
    let Some(conn) = app.compose_connection() else {
        return block;
    };
    let look = app.host_look(&conn);
    let mut block = block;
    if let Some(accent) = look.accent {
        block = block.border_style(Style::default().fg(accent));
    }
    if look.read_only {
        block = block.title(Span::styled(
            READ_ONLY_BADGE,
            token(app, Token::Warn).add_modifier(Modifier::BOLD | Modifier::REVERSED),
        ));
    }
    block
}

/// The input frame on a read-only host: its own title (why nothing sends).
pub fn input_title(app: &App) -> Option<String> {
    app.compose_read_only()
        .then(|| READ_ONLY_INPUT_TITLE.to_string())
}

/// The input frame's border in the host accent (focused frames are bold).
pub fn input_block<'a>(app: &App, block: Block<'a>) -> Block<'a> {
    match app
        .compose_connection()
        .and_then(|c| app.host_look(&c).accent)
    {
        Some(accent) => {
            block.border_style(Style::default().fg(accent).add_modifier(Modifier::BOLD))
        }
        None => block,
    }
}

/// The header's host strip with each host in its accent (cyan otherwise).
/// Same text as `App::host_strip_text`, padded by one space each side.
pub fn host_strip_line(app: &App) -> Line<'static> {
    let base = Style::default().fg(Color::Cyan);
    let mut spans = vec![Span::styled(" ", base)];
    for (i, entry) in app.host_strip().iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", base));
        }
        let style = app
            .host_look(&entry.host)
            .accent
            .map(|c| Style::default().fg(c))
            .unwrap_or(base);
        spans.push(Span::styled(sanitize_for_display(&entry.text()), style));
    }
    spans.push(Span::styled(" ", base));
    Line::from(spans)
}

/// The welcome card's lines at `width` columns (inside its frame).
pub fn welcome_lines(app: &App, width: usize) -> Option<Vec<Line<'static>>> {
    let text = app.welcome_text()?;
    let label = token(app, Token::Muted);
    let mut lines = vec![Line::from(Span::styled(
        ellipsize(&text.heading, width),
        token(app, Token::Accent).add_modifier(Modifier::BOLD),
    ))];
    for (k, v) in &text.rows {
        let head = format!("{k}: ");
        let room = width.saturating_sub(head.width());
        lines.push(Line::from(vec![
            Span::styled(head, label),
            Span::raw(ellipsize(v, room)),
        ]));
    }
    lines.push(Line::from(Span::styled(
        ellipsize(WELCOME_HINT, width),
        label,
    )));
    Some(lines)
}

/// The card over the top of the conversation area, below its title row.
pub fn draw_welcome(frame: &mut Frame, conv: Rect, app: &App) {
    if conv.width < 20 || conv.height < 6 {
        return;
    }
    let inner_w = conv.width.saturating_sub(4) as usize;
    let Some(mut lines) = welcome_lines(app, inner_w) else {
        return;
    };
    let max_rows = conv.height.saturating_sub(4) as usize;
    if lines.len() > max_rows {
        // Keep the heading and the hint; drop rows from the middle.
        let hint = lines.pop();
        lines.truncate(max_rows.saturating_sub(1).max(1));
        lines.extend(hint);
    }
    let area = Rect::new(
        conv.x + 1,
        conv.y + 1,
        conv.width.saturating_sub(2),
        lines.len() as u16 + 2,
    );
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(token(app, Token::Accent))
                .title(" おかえりカード "),
        ),
        area,
    );
}

/// Age of a stash entry: `たった今` / `5分前` / `3時間前` / `2日前`.
pub fn stash_age(at: f64, now: f64) -> String {
    let s = (now - at).max(0.0) as u64;
    match s {
        0..60 => "たった今".into(),
        60..3600 => format!("{}分前", s / 60),
        3600..86400 => format!("{}時間前", s / 3600),
        _ => format!("{}日前", s / 86400),
    }
}

/// The stash list (`Ctrl-X L`), centered over the frame.
pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    let Some(sheet) = app.look.stash_sheet.as_ref() else {
        return;
    };
    let w = area.width.saturating_sub(4).clamp(10, 90);
    let n = app.look.stash.len();
    let h = ((n * 2 + 3) as u16)
        .min(area.height.saturating_sub(2))
        .max(5);
    let rect = Rect::new(
        area.x + (area.width.saturating_sub(w)) / 2,
        area.y + (area.height.saturating_sub(h)) / 2,
        w.min(area.width),
        h.min(area.height),
    );
    let inner = rect.width.saturating_sub(2) as usize;
    let now = app.look.now();
    let mut lines = Vec::new();
    let mut sel_row = 0;
    for (i, e) in app.look.stash.iter().enumerate() {
        let selected = i == sheet.sel;
        if selected {
            sel_row = lines.len();
        }
        let preview = sanitize_for_display(
            e.text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(""),
        );
        let marker = if selected { "› " } else { "  " };
        let style = if selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("{marker}{preview}"), inner),
            style,
        )));
        let armed = sheet.delete_armed.is_some_and(|(row, _)| row == i);
        let meta = if armed {
            Span::styled(
                ellipsize("    もう一度 d で削除 (他のキーで取り消し)", inner),
                token(app, Token::Error),
            )
        } else {
            Span::styled(
                ellipsize(
                    &format!(
                        "    {} · {} 行 · {} 文字 · {}",
                        stash_age(e.at, now),
                        e.text.lines().count().max(1),
                        e.text.chars().count(),
                        e.from
                    ),
                    inner,
                ),
                token(app, Token::Muted),
            )
        };
        lines.push(Line::from(meta));
    }
    let body_h = rect.height.saturating_sub(2) as usize;
    let top = (sel_row + 2).saturating_sub(body_h);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((top as u16, 0))
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(token(app, Token::Accent))
                    .title(format!(" 退避した下書き ({n}) "))
                    .title_bottom(Line::from(ellipsize(STASH_HINT, inner))),
            ),
        rect,
    );
}
