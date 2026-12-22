//! r12-nav drawing: the action palette, the `.` / `'` sheets and the
//! Ctrl-X which-key strip. Drawn last, over everything else.
use crate::app::{App, Mode};
use crate::sanitize::sanitize_for_display;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

pub const PALETTE_TITLE: &str = " 操作パレット · Action palette ";
pub const WHICHKEY_TITLE: &str = " Ctrl-X の次のキー ";

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if app.mode == Mode::Palette {
        draw_palette(frame, area, app);
    }
    if app.mode == Mode::Normal && app.nav_sheet_open() {
        draw_sheet(frame, area, app);
    }
    if app.box_palette_open() {
        draw_box_palette(frame, area, app);
    }
    if let Some(keys) = app.whichkey_entries() {
        draw_whichkey(frame, area, &keys);
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn pad_to(text: &str, width: usize) -> String {
    let w = text.width();
    format!("{text}{}", " ".repeat(width.saturating_sub(w)))
}

fn draw_palette(frame: &mut Frame, area: Rect, app: &App) {
    if area.width < 12 || area.height < 5 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(PALETTE_TITLE)
        .title_bottom(
            Line::from(" 文字で絞り込み · ↑/↓ · Enter 実行 (送信はしません) · Esc 閉じる ")
                .right_aligned(),
        );
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let mut lines = vec![Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Cyan)),
        Span::raw(sanitize_for_display(&app.desk.palette_query)),
    ])];
    // The exact owner the palette's actions would act on (SPEC wording).
    lines.push(Line::from(Span::styled(
        app.selected_owner().map_or_else(
            || "No selected logical owner".to_string(),
            |o| {
                sanitize_for_display(&format!(
                    "Selected: {}/{}/{}",
                    o.connection_id, o.profile, o.id
                ))
            },
        ),
        dim(),
    )));
    lines.push(match &app.nav.palette_note {
        Some(note) => Line::from(Span::styled(
            format!("ℹ {}", sanitize_for_display(note)),
            Style::default().fg(Color::Yellow),
        )),
        None => Line::from(Span::styled(
            "灰色の項目は今は使えません (Enter で理由を表示)",
            dim(),
        )),
    });
    let rows = app.palette_rows();
    let room = (inner.height as usize).saturating_sub(3).max(1);
    let cursor = app.desk.palette_cursor.min(rows.len().saturating_sub(1));
    let start = cursor.saturating_sub(room.saturating_sub(1));
    let width = inner.width as usize;
    for (i, (label, key, unavailable)) in rows.iter().enumerate().skip(start).take(room) {
        let selected = i == cursor;
        let key = if key.is_empty() { "—" } else { key };
        let left = format!("{} {label}", if selected { "▶" } else { " " });
        let right = match unavailable {
            Some(reason) => format!("{reason}  {key}"),
            None => key.to_string(),
        };
        let gap = width
            .saturating_sub(left.width() + right.width() + 1)
            .max(1);
        let mut style = if unavailable.is_some() {
            dim()
        } else {
            Style::default()
        };
        if selected {
            style = style.add_modifier(Modifier::REVERSED);
        }
        lines.push(Line::from(Span::styled(
            format!("{left}{}{right}", " ".repeat(gap)),
            style,
        )));
    }
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("一致する操作がありません", dim())));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    crate::ui::set_cursor_in(
        frame,
        Rect::new(inner.x, inner.y, inner.width, 1),
        2 + sanitize_for_display(&app.desk.palette_query).width(),
    );
}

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

fn draw_sheet(frame: &mut Frame, area: Rect, app: &App) {
    let Some(view) = app.nav_sheet_view() else {
        return;
    };
    if area.width < 12 || area.height < 5 {
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    if let Some(input) = &view.input {
        lines.push(Line::from(vec![
            Span::styled("名前: ", Style::default().fg(Color::Cyan)),
            Span::raw(sanitize_for_display(input)),
        ]));
    }
    for (i, (text, usable)) in view.rows.iter().enumerate() {
        let mut style = if *usable { Style::default() } else { dim() };
        if i == view.selected && *usable && view.input.is_none() {
            style = style.add_modifier(Modifier::REVERSED);
        }
        lines.push(Line::from(Span::styled(text.clone(), style)));
    }
    let content = lines
        .iter()
        .map(|l| l.width())
        .chain([view.title.width() + 4, view.footer.width() + 4])
        .max()
        .unwrap_or(20);
    let width = (content as u16 + 4)
        .min(area.width.saturating_sub(2))
        .max(20);
    let height = (lines.len() as u16 + 2).min(area.height);
    let rect = centered(area, width, height);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", view.title))
        .title_bottom(Line::from(format!(" {} ", view.footer)).right_aligned());
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
    if let Some(input) = &view.input {
        crate::ui::set_cursor_in(
            frame,
            Rect::new(rect.x + 1, rect.y + 1, rect.width.saturating_sub(2), 1),
            "名前: ".width() + sanitize_for_display(input).width(),
        );
    }
}

/// Cells laid out left to right, wrapping; unavailable keys dimmed.
pub fn whichkey_lines(keys: &[crate::app::WhichKey], width: usize) -> Vec<Line<'static>> {
    let cell_w = keys
        .iter()
        .map(|(k, l, _)| k.width() + 1 + l.width())
        .max()
        .unwrap_or(8)
        + 3;
    let per_row = (width / cell_w).max(1);
    keys.chunks(per_row)
        .map(|chunk| {
            Line::from(
                chunk
                    .iter()
                    .flat_map(|(k, l, ok)| {
                        let (ks, ls) = if *ok {
                            (
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                                Style::default(),
                            )
                        } else {
                            (dim(), dim())
                        };
                        let rest = pad_to(&format!(" {l}"), cell_w - k.width());
                        [Span::styled(k.to_string(), ks), Span::styled(rest, ls)]
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn draw_whichkey(frame: &mut Frame, area: Rect, keys: &[crate::app::WhichKey]) {
    if area.width < 12 || area.height < 4 {
        return;
    }
    let inner_w = area.width.saturating_sub(2) as usize;
    let lines = whichkey_lines(keys, inner_w);
    // Above the footer row, over the bottom of the box.
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(1));
    let rect = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(1 + h),
        area.width,
        h,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(WHICHKEY_TITLE)
        .title_bottom(Line::from(" 灰色は今は何もしません · 他のキーで取り消し ").right_aligned());
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

pub const BOX_PALETTE_TITLE: &str = " 操作一覧 (Ctrl-X :) ";

fn draw_box_palette(frame: &mut Frame, area: Rect, app: &App) {
    if area.width < 12 || area.height < 5 {
        return;
    }
    let (query, cursor) = app.nav.box_palette.clone().unwrap_or_default();
    let rows = app.box_palette_rows();
    let mut lines = vec![Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Cyan)),
        Span::raw(sanitize_for_display(&query)),
    ])];
    let width = area.width.saturating_sub(4).min(60);
    let room = (area.height as usize).saturating_sub(4).max(1);
    let start = cursor.saturating_sub(room.saturating_sub(1));
    for (i, (key, label, ok)) in rows.iter().enumerate().skip(start).take(room) {
        let left = format!("{} {label}", if i == cursor { "▶" } else { " " });
        let gap = (width as usize)
            .saturating_sub(left.width() + key.width() + 2)
            .max(1);
        let mut style = if *ok { Style::default() } else { dim() };
        if i == cursor {
            style = style.add_modifier(Modifier::REVERSED);
        }
        lines.push(Line::from(Span::styled(
            format!("{left}{}Ctrl-X {key}", " ".repeat(gap.saturating_sub(7))),
            style,
        )));
    }
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("一致する操作がありません", dim())));
    }
    let rect = centered(area, width + 2, (lines.len() as u16 + 2).min(area.height));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(BOX_PALETTE_TITLE)
        .title_bottom(Line::from(" Enter 実行 (送信はしません) · Esc 閉じる ").right_aligned());
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}
