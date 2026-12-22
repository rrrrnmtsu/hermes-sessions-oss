//! Round 11 (input slice): the clarify card drawn in place of the input box
//! when several questions wait (see `app/clarify_app.rs`).
use crate::app::{AskState, CARD_CONFIRM_HINT, CARD_CONFIRM_LABEL, CARD_HINT, ClarifyCard};
use crate::sanitize::sanitize_for_display;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// What a staged answer reads as.
fn staged_text(q: &AskState) -> String {
    match &q.staged {
        None => "未回答".into(),
        Some(v) if v.get("decline").is_some() => "スキップ".into(),
        Some(v) => match v.get("value") {
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|i| i.as_str())
                .map(sanitize_for_display)
                .collect::<Vec<_>>()
                .join(", "),
            Some(serde_json::Value::String(s)) => sanitize_for_display(s),
            _ => match (v.get("option_id"), &q.choices) {
                (Some(id), choices) => choices
                    .iter()
                    .find(|c| c.id.as_deref() == id.as_str())
                    .map(|c| sanitize_for_display(&c.label))
                    .unwrap_or_default(),
                _ => String::new(),
            },
        },
    }
}

fn one_line(s: &str, max: usize) -> String {
    let first = s.lines().next().unwrap_or_default();
    let mut out = String::new();
    for c in first.chars() {
        if out.width() + c.to_string().width() > max {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// (lines, cursor row/col when a free-text field is open).
pub fn card_lines(
    card: &ClarifyCard<'_>,
    width: usize,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let sel = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let n = card.questions.len();
    let head = match card.focus {
        Some(i) => format!("質問 {}/{n}", i + 1),
        None => format!("質問 {n}件 · 確定"),
    };
    let mut lines = vec![Line::from(Span::styled(head, bold))];
    let mut cursor = None;
    let text_w = width.saturating_sub(4).max(8);
    for (i, q) in card.questions.iter().enumerate() {
        let focused = card.focus == Some(i);
        let mark = if focused { "› " } else { "  " };
        let answer = staged_text(q);
        if !focused {
            lines.push(Line::from(vec![
                Span::raw(format!("{mark}{}. ", i + 1)),
                Span::raw(one_line(&sanitize_for_display(&q.question), text_w / 2)),
                Span::styled(format!(" — {}", one_line(&answer, text_w / 2)), dim),
            ]));
            continue;
        }
        for (k, l) in sanitize_for_display(&q.question).lines().enumerate() {
            let prefix = if k == 0 {
                format!("{mark}{}. ", i + 1)
            } else {
                "     ".into()
            };
            lines.push(Line::from(Span::styled(format!("{prefix}{l}"), bold)));
        }
        let mut labels: Vec<String> = q
            .choices
            .iter()
            .map(|c| sanitize_for_display(&c.label))
            .collect();
        if q.has_other() {
            labels.push("その他(自由入力)".into());
        }
        for (j, label) in labels.iter().enumerate() {
            let on = j == q.sel && q.editing.is_none();
            let check = if q.multi {
                if q.checked.get(j).copied().unwrap_or(false) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                ""
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "    {}{check}{}. {label}",
                    if on { "› " } else { "  " },
                    j + 1
                ),
                if on { sel } else { Style::default() },
            )));
        }
        if let Some(edit) = &q.editing {
            let edit = sanitize_for_display(edit);
            let rows: Vec<&str> = edit.split('\n').collect();
            for (k, r) in rows.iter().enumerate() {
                lines.push(Line::from(format!(
                    "    {}{r}",
                    if k == 0 { "> " } else { "  " }
                )));
            }
            cursor = Some((
                lines.len() - 1,
                6 + rows.last().map(|r| r.width()).unwrap_or(0),
            ));
        }
        if q.staged.is_some() {
            lines.push(Line::from(Span::styled(
                format!("    控えた回答: {}", one_line(&answer, text_w)),
                dim,
            )));
        }
    }
    let confirm_style = if card.focus.is_none() {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Cyan)
    };
    lines.push(Line::from(vec![
        Span::raw(if card.focus.is_none() { "› " } else { "  " }),
        Span::styled(format!("[ {CARD_CONFIRM_LABEL} ]"), confirm_style),
    ]));
    let mut footer = format!(
        "{n}問中{}問回答済み · 未回答はスキップとして送ります",
        card.staged
    );
    if card.approvals_waiting > 0 {
        footer.push_str(&format!(" · このあと承認 {} 件", card.approvals_waiting));
    }
    lines.push(Line::from(Span::styled(footer, dim)));
    let hint = if card.focus.is_none() {
        CARD_CONFIRM_HINT
    } else {
        CARD_HINT
    };
    lines.push(Line::from(Span::styled(hint, dim)));
    (lines, cursor)
}
