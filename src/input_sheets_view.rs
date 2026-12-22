//! Drawing the round-10 input sheets: the open-box drawer, the outgoing
//! preview and the handoff chooser. Text is sanitized by the app side and
//! cut to width here; nothing here changes state.
use crate::app::{App, DRAWER_HINT, HANDOFF_CHOICES, HANDOFF_HINT, OUTGOING_HINT, byte_size};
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

fn selected() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// `s` cut to `width` cells, the cut marked with `…`.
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

/// A centered rectangle `width` x `height` (clamped to `area`).
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn hint_rows(hint: &str, width: u16) -> usize {
    Paragraph::new(hint)
        .wrap(Wrap { trim: false })
        .line_count(width)
        .max(1)
}

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if area.width < 12 || area.height < 6 {
        return;
    }
    draw_drawer(frame, area, app);
    draw_outgoing(frame, area, app);
    draw_handoff(frame, area, app);
}

fn draw_drawer(frame: &mut Frame, area: Rect, app: &App) {
    let Some((rows, sel)) = app.box_drawer_rows_open() else {
        return;
    };
    let width = area.width.saturating_sub(4).min(110);
    let inner = usize::from(width.saturating_sub(2));
    let hint_n = hint_rows(DRAWER_HINT, width.saturating_sub(2));
    let max_h = area.height.saturating_sub(2);
    let body_room = usize::from(max_h.saturating_sub(2)).saturating_sub(hint_n);
    // Two lines per row while there is room, else one.
    let two = rows.len() * 2 <= body_room;
    let per = if two { 2 } else { 1 };
    let mut lines: Vec<Line> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let mut badges: Vec<String> = Vec::new();
        if let Some(a) = &r.ask {
            badges.push(format!("? {a}"));
        }
        if r.running && r.ask.is_none() {
            badges.push("● 応答中".into());
        } else if let Some(a) = r.attention.filter(|_| r.ask.is_none() && !r.running) {
            badges.push(a.badge());
        }
        if r.queued > 0 {
            badges.push(format!(
                "予約 {}{}",
                r.queued,
                if r.held { " (保留)" } else { "" }
            ));
        }
        if r.draft_chars > 0 {
            badges.push(format!("下書き {} 文字", r.draft_chars));
        }
        if r.images > 0 {
            badges.push(format!("画像 {}", r.images));
        }
        if badges.is_empty() {
            badges.push("空".into());
        }
        let marker = match (i == sel, r.current) {
            (true, _) => "› ",
            (false, true) => "• ",
            _ => "  ",
        };
        let head = format!("{marker}{}  {}", r.owner_label, badges.join(" · "));
        let style = if i == sel {
            selected()
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(fit(&head, inner), style)));
        if two {
            let mut sub = String::from("    ");
            if r.current {
                sub.push_str("(表示中) ");
            }
            sub.push_str(r.title.as_deref().unwrap_or(if r.new_thread {
                "(まだ始まっていない会話)"
            } else {
                ""
            }));
            lines.push(Line::from(Span::styled(fit(&sub, inner), dim())));
        }
    }
    let focus = sel * per + per;
    let skip = focus.saturating_sub(body_room.max(1));
    let shown: Vec<Line> = lines.into_iter().skip(skip).take(body_room).collect();
    let height = (shown.len() + hint_n + 2).min(usize::from(max_h)) as u16;
    let rect = centered(area, width, height);
    let mut all = shown;
    all.push(Line::from(Span::styled(
        DRAWER_HINT,
        Style::default().fg(Color::Yellow),
    )));
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(all).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(format!(" 開いているボックス {} 件 ", rows.len())),
        ),
        rect,
    );
}

fn draw_outgoing(frame: &mut Frame, area: Rect, app: &App) {
    let Some(scroll) = app.outgoing_preview_scroll() else {
        return;
    };
    let Some(p) = app.outgoing_preview() else {
        return;
    };
    let width = area.width.saturating_sub(4).min(110);
    let inner = usize::from(width.saturating_sub(2));
    let mut head: Vec<Line> = Vec::new();
    let mut dest = format!("宛先: {}", p.destination);
    if let Some(t) = &p.title {
        dest.push_str(&format!(" ({t})"));
    }
    head.push(Line::from(fit(&dest, inner)));
    head.push(Line::from(p.mode.clone()));
    head.push(Line::from(Span::styled(
        fit(&format!("経路: {}", p.transport), inner),
        dim(),
    )));
    let mut size = format!("{} 文字 · {} 行", p.chars, p.lines);
    if p.pills > 0 {
        size.push_str(&format!(" · 貼り付け {} 件を展開済み", p.pills));
    }
    head.push(Line::from(size));
    head.push(Line::from(if p.images.is_empty() {
        "画像: なし".to_string()
    } else {
        format!(
            "画像 {} 枚: {}",
            p.images.len(),
            p.images
                .iter()
                .map(|n| byte_size(*n))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }));
    if let Some(problem) = &p.problem {
        head.push(Line::from(Span::styled(
            problem.clone(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    head.push(Line::from(Span::styled("─".repeat(inner.min(200)), dim())));
    let hint_n = hint_rows(OUTGOING_HINT, width.saturating_sub(2));
    let max_h = area.height.saturating_sub(2);
    let head_n = Paragraph::new(head.clone())
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2));
    let body_room = usize::from(max_h.saturating_sub(2))
        .saturating_sub(hint_n + head_n)
        .max(1);
    let body: Vec<Line> = if p.text.is_empty() {
        vec![Line::from(Span::styled("(空欄)", dim()))]
    } else {
        sanitize_for_display(&p.text)
            .lines()
            .map(|l| Line::from(l.to_string()))
            .collect()
    };
    let body_par = Paragraph::new(body.clone())
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2));
    let body_h = body_par.min(body_room);
    let height = (head_n + body_h + hint_n + 2).min(usize::from(max_h)) as u16;
    let rect = centered(area, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" 送信内容の確認 (ここでは送信しません) ");
    let inside = block.inner(rect);
    frame.render_widget(block, rect);
    let head_h = (head_n as u16).min(inside.height);
    frame.render_widget(
        Paragraph::new(head).wrap(Wrap { trim: false }),
        Rect::new(inside.x, inside.y, inside.width, head_h),
    );
    let hint_h = (hint_n as u16).min(inside.height.saturating_sub(head_h));
    let body_area = Rect::new(
        inside.x,
        inside.y + head_h,
        inside.width,
        inside.height.saturating_sub(head_h + hint_h),
    );
    frame.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body_area,
    );
    frame.render_widget(
        Paragraph::new(OUTGOING_HINT)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::Yellow)),
        Rect::new(
            inside.x,
            inside.y + inside.height.saturating_sub(hint_h),
            inside.width,
            hint_h,
        ),
    );
}

fn draw_handoff(frame: &mut Frame, area: Rect, app: &App) {
    let Some(sel) = app.handoff_sheet_sel() else {
        return;
    };
    let width = area.width.saturating_sub(4).min(90);
    let inner = usize::from(width.saturating_sub(2));
    let mut lines: Vec<Line> = vec![Line::from(Span::styled(
        "宛先・状態・受領・未回答の質問を添えて Markdown でコピーします",
        dim(),
    ))];
    for (i, (label, _)) in HANDOFF_CHOICES.iter().enumerate() {
        let text = format!("{}{}. {label}", if i == sel { "› " } else { "  " }, i + 1);
        let style = if i == sel {
            selected()
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(fit(&text, inner), style)));
    }
    lines.push(Line::from(Span::styled(
        HANDOFF_HINT,
        Style::default().fg(Color::Yellow),
    )));
    let h = Paragraph::new(lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(2));
    let height = (h + 2).min(usize::from(area.height)) as u16;
    let rect = centered(area, width, height);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(" 引き継ぎをコピー (クリップボードだけ) "),
        ),
        rect,
    );
}
