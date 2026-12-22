//! Rendering for the round 6 box chrome: the plan tray pinned above the
//! input and the trailer under a finished turn. Pure functions of state.
use crate::app::{PlanStatus, Turn, TurnThread, turn_trailer};
use crate::sanitize::sanitize_for_display;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Entries the expanded tray lists before folding the rest.
const TRAY_MAX_ROWS: usize = 8;

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn entry_style(status: PlanStatus, cancelled: bool) -> Style {
    match status {
        PlanStatus::InProgress => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        PlanStatus::Completed if cancelled => dim().add_modifier(Modifier::CROSSED_OUT),
        PlanStatus::Completed => dim(),
        PlanStatus::Pending => Style::default(),
    }
}

/// The tray: collapsed `☐ 3/7 · <item in progress> (Ctrl-L で展開)`; open,
/// one row per entry with its glyph, folded around the item in progress.
pub fn plan_tray_lines(thread: Option<&TurnThread>, open: bool) -> Vec<Line<'static>> {
    // r12-cost: a finished plan hides, but Ctrl-L (open) still shows it.
    let Some(t) = thread.filter(|t| t.plan_visible() || (open && !t.plan.is_empty())) else {
        return Vec::new();
    };
    let (done, total) = t.plan_progress();
    let all_done = done == total;
    let head_glyph = if all_done { "☑" } else { "☐" };
    let current = t
        .plan
        .iter()
        .find(|e| e.status == PlanStatus::InProgress)
        .or_else(|| t.plan.iter().find(|e| e.status == PlanStatus::Pending));
    let mut head = vec![Span::styled(
        format!("{head_glyph} {done}/{total}"),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if !open {
        if let Some(e) = current {
            head.push(Span::raw(" · "));
            head.push(Span::styled(
                sanitize_for_display(&e.content),
                entry_style(e.status, false),
            ));
        }
        head.push(Span::styled(" (Ctrl-L で展開)", dim()));
        return vec![Line::from(head)];
    }
    head.push(Span::styled(" やること (Ctrl-L で畳む)", dim()));
    let mut lines = vec![Line::from(head)];
    let focus = t
        .plan
        .iter()
        .position(|e| e.status != PlanStatus::Completed)
        .unwrap_or(0);
    let start = focus
        .saturating_sub(TRAY_MAX_ROWS / 2)
        .min(t.plan.len().saturating_sub(TRAY_MAX_ROWS));
    if start > 0 {
        lines.push(Line::from(Span::styled(
            format!("  … 前に {start} 件"),
            dim(),
        )));
    }
    for e in t.plan.iter().skip(start).take(TRAY_MAX_ROWS) {
        let cancelled = e.content.starts_with("[cancelled]");
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                format!("{} {}", e.status.glyph(), sanitize_for_display(&e.content)),
                entry_style(e.status, cancelled),
            ),
            Span::styled(
                if e.high { " (優先)" } else { "" },
                Style::default().fg(Color::Yellow),
            ),
        ]));
    }
    let after = t.plan.len().saturating_sub(start + TRAY_MAX_ROWS);
    if after > 0 {
        lines.push(Line::from(Span::styled(
            format!("  … ほか {after} 件"),
            dim(),
        )));
    }
    lines
}

/// The dim `✓ 1m42s · ツール 6 · +12 −3` line under a turn that ended
/// normally.
pub fn trailer_line(turn: &Turn) -> Option<Line<'static>> {
    turn_trailer(turn).map(|text| Line::from(Span::styled(text, dim())))
}
