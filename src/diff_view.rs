//! r13-diff: drawing the diff review sheet (full frame). Text comes
//! sanitized from the app side; nothing here changes state.
use crate::app::{App, DIFF_SHEET_TITLE, DiffRowKind, StatusMessage};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// From this width the file list sits beside the hunks.
pub const DIFF_WIDE: u16 = 110;
const LIST_WIDTH: u16 = 36;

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

fn hint(width: u16) -> &'static str {
    if width >= 100 {
        " Esc 閉じる · Tab 未コミット/ブランチ · n/N 塊 · ]/[ ファイル · c 下書きに · r 更新 · ←→ 横 "
    } else if width >= 60 {
        " Esc 閉じる · Tab 切替 · n/N 塊 · ]/[ · c 下書きに "
    } else {
        " Esc · Tab · c "
    }
}

pub fn draw(frame: &mut Frame, area: Rect, app: &App) {
    let Some(sheet) = app.diff_sheet() else {
        return;
    };
    if area.width < 10 || area.height < 4 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {DIFF_SHEET_TITLE} · {} ", sheet.mode.label()))
        .title_bottom(Line::from(hint(area.width)).right_aligned());
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let header = Line::from(Span::styled(
        fit(&app.diff_header(), inner.width as usize),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    frame.render_widget(
        Paragraph::new(header),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height < 3 {
        return;
    }
    // The sheet covers the status line, so the last note shows here.
    let (note, color) = match &app.status {
        StatusMessage::Info(t) => (format!("ℹ {t}"), Color::Cyan),
        StatusMessage::Error(t) => (format!("✗ {t}"), Color::Red),
        StatusMessage::None => (String::new(), Color::Reset),
    };
    if !note.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fit(
                    &crate::sanitize::sanitize_for_display(&note).replace('\n', " "),
                    inner.width as usize,
                ),
                Style::default().fg(color),
            ))),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }
    let mut body = Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 2);
    if area.width >= DIFF_WIDE {
        let files = app.diff_file_list();
        let list = Rect::new(body.x, body.y, LIST_WIDTH, body.height);
        let w = LIST_WIDTH.saturating_sub(1) as usize;
        let mut lines = vec![Line::from(Span::styled(
            fit(&format!("ファイル ({})", files.len()), w),
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        let sel = files.iter().position(|(s, _)| *s).unwrap_or(0);
        let rows = list.height.saturating_sub(1) as usize;
        let start = sel.saturating_sub(rows.saturating_sub(1));
        for (selected, text) in files.iter().skip(start).take(rows) {
            let style = if *selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(fit(text, w), style)));
        }
        frame.render_widget(Paragraph::new(lines), list);
        body = Rect::new(
            body.x + LIST_WIDTH,
            body.y,
            body.width - LIST_WIDTH,
            body.height,
        );
    }
    let selected = sheet.hunk;
    let lines: Vec<Line<'static>> = app
        .diff_rows()
        .into_iter()
        .map(|(kind, text)| {
            let style = match kind {
                DiffRowKind::Section => Style::default().add_modifier(Modifier::BOLD),
                DiffRowKind::File(_) => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                DiffRowKind::Hunk(i) if Some(i) == selected => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::REVERSED),
                DiffRowKind::Hunk(_) => Style::default().fg(Color::Cyan),
                DiffRowKind::Add => Style::default().fg(Color::Green),
                DiffRowKind::Del => Style::default().fg(Color::Red),
                DiffRowKind::Context => Style::default(),
                DiffRowKind::Note => Style::default().add_modifier(Modifier::DIM),
            };
            let text = if let DiffRowKind::Hunk(i) = kind
                && Some(i) == selected
            {
                format!("▶ {text}")
            } else {
                text
            };
            Line::from(Span::styled(text, style))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines).scroll((sheet.scroll, sheet.hscroll)),
        body,
    );
}
