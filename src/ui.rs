//! ratatui rendering. Pure function of `&App`; never panics regardless of
//! terminal size (tested down to 1x1) and never blocks on the bridge.

use crate::app::{App, EmptyListReason, Focus, Mode, StatusMessage};
use crate::library::{GroupMode, group_key, project_key};
use crate::model::{Scope, SourceInfo};
use crate::sanitize::sanitize_for_display;
use chrono::{Datelike, Local, TimeZone};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseTarget {
    Scope(usize),
    List(usize),
    Preview,
    ResizeSources,
    ResizeSplit,
}

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

/// Translate screen coordinates to the fixed visible viewport. Selection
/// may be offscreen after wheel scrolling and must not move the viewport.
pub fn hit_test(app: &App, x: u16, y: u16) -> Option<MouseTarget> {
    if app.mode != Mode::Normal {
        return None;
    }
    let full = Rect::new(0, 0, app.viewport_width, app.viewport_height);
    let body = Rect::new(
        0,
        2.min(full.height),
        full.width,
        full.height.saturating_sub(3),
    );
    let geometry = crate::layout::compute_body_geometry(body.width, &app.layout);
    if app.preview_overlay_active() && !geometry.preview_visible {
        let (width, height) = crate::layout::preview_overlay_size(full.width, full.height);
        let popup = Rect::new(
            (full.width - width) / 2,
            (full.height - height) / 2,
            width,
            height,
        );
        // The overlay is modal for pointer input, including its backdrop:
        // clicks outside must not select a row hidden behind the popup.
        return contains(popup, x, y).then_some(MouseTarget::Preview);
    }
    let scope = Rect::new(body.x, body.y, geometry.sources_width, body.height);
    let list = Rect::new(
        body.x + geometry.sources_width,
        body.y,
        geometry.sessions_width,
        body.height,
    );
    let preview = Rect::new(list.right(), body.y, geometry.preview_width, body.height);
    // Adjacent panes each draw a border. Both cells of that visual divider
    // are handles; outer frame borders and hidden columns are not.
    if y >= body.y && y < body.bottom() {
        if geometry.sources_visible && (x == scope.right() - 1 || x == list.x) {
            return Some(MouseTarget::ResizeSources);
        }
        if geometry.preview_visible && (x == list.right() - 1 || x == preview.x) {
            return Some(MouseTarget::ResizeSplit);
        }
    }
    if geometry.preview_visible && contains(preview, x, y) {
        return Some(MouseTarget::Preview);
    }
    if geometry.sources_visible && contains(scope, x, y) {
        let count = app.scope_rows().len();
        return hit_list_row(scope, x, y, count, app.scope_offset, 1).map(MouseTarget::Scope);
    }
    if contains(list, x, y) {
        let count = app.visible_rows().len();
        return hit_list_row(list, x, y, count, app.list_offset, 2).map(MouseTarget::List);
    }
    None
}

/// Only complete items belong to the viewport. Slice before rendering so
/// ratatui cannot scroll to an offscreen selected item or paint half a row.
fn visible_item_range(
    area: Rect,
    count: usize,
    offset: usize,
    row_height: u16,
) -> std::ops::Range<usize> {
    let capacity = if area.width > 2 {
        usize::from(area.height.saturating_sub(2) / row_height)
    } else {
        0
    };
    let start = offset.min(count.saturating_sub(capacity));
    start..start.saturating_add(capacity).min(count)
}

fn hit_list_row(
    area: Rect,
    x: u16,
    y: u16,
    count: usize,
    offset: usize,
    row_height: u16,
) -> Option<usize> {
    let inner = Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    if !contains(inner, x, y) || count == 0 || inner.height < row_height {
        return None;
    }
    let range = visible_item_range(area, count, offset, row_height);
    let index = range.start + usize::from((y - inner.y) / row_height);
    range.contains(&index).then_some(index)
}

/// Compact activity age for the last 24 hours; older activity uses the
/// system's local calendar, including the year only when it is not this year.
/// `now` is supplied by the caller so boundary tests do not read the clock.
pub fn relative_time(timestamp: f64, now: f64) -> String {
    if !timestamp.is_finite() || timestamp <= 0.0 || !now.is_finite() {
        return "—".into();
    }
    let seconds = (now - timestamp).max(0.0) as u64;
    match seconds {
        0..60 => "now".into(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => {
            let Some(date) = Local.timestamp_opt(timestamp as i64, 0).single() else {
                return "—".into();
            };
            let Some(today) = Local.timestamp_opt(now as i64, 0).single() else {
                return "—".into();
            };
            if date.year() == today.year() {
                date.format("%m/%d").to_string()
            } else {
                date.format("%Y/%m/%d").to_string()
            }
        }
    }
}

/// Truncates `s` to at most `max_width` display cells, appending `…` when
/// it had to cut, counting cell width per-`char` rather than slicing bytes
/// — a byte slice can split a multi-byte codepoint (corrupting the string)
/// or a double-width character (misrendering column alignment).
fn ellipsize(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let budget = max_width.saturating_sub(1); // reserve one cell for "…"
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Border style plus a text marker for which pane has focus: color alone
/// (e.g. cyan vs white borders) is invisible on a no-color terminal or to
/// a colorblind user, so the block title itself also changes shape.
fn pane_block(title: &str, focused: bool) -> Block<'static> {
    let (rendered_title, border_style) = if focused {
        (
            format!("» {title} «"),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (title.to_string(), Style::default())
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(rendered_title)
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, rows[0], app);
    draw_body(frame, rows[1], app);
    draw_footer(frame, rows[2], app);
    crate::interaction_ui::draw_footer_override(frame, rows[2], app);

    match app.mode {
        Mode::Help => draw_help_overlay(frame, area, app.help_scroll),
        Mode::Rename => draw_rename_modal(frame, area, app),
        Mode::Compose if app.compose.attn.keys_open => {
            draw_compose_key_sheet(frame, area, app.compose.attn.keys_scroll)
        }
        _ => {}
    }
    crate::interaction_ui::draw_overlays(frame, app);
    if app.mode == Mode::Compose {
        crate::compose_view::draw_transcript_pager(frame, area, app);
        crate::queue_view::draw_queue_panel(frame, area, app);
        crate::r10b_view::draw(frame, area, app); // r10-b
    }
    // Full-frame library panels own both content and footer. Always render
    // them after every older overlay/override so nothing leaks on top.
    if let Some(panel) = app.library_panel() {
        crate::library_ui::draw(frame, &panel);
    }
    if let Some(scroll) = app.hosts.diag {
        draw_diag_sheet(frame, area, app, scroll);
    }
    if let Some(scroll) = app.cost.open {
        draw_cost_sheet(frame, area, app, scroll); // r12-cost
    }
    crate::diff_view::draw(frame, area, app); // r13-diff
    crate::input_sheets_view::draw(frame, area, app); // r10-a
    crate::conn_view::draw(frame, area, app); // r11-conn
    crate::btw_view::draw(frame, area, app); // r13-btw
    crate::inbox_view::draw(frame, area, app); // r12-attn
    crate::nav_view::draw(frame, area, app); // r12-nav
    crate::look_view::draw(frame, area, app); // r12-look: stash list
    // r12-look: no-style theme / 16 colours / ASCII glyphs, on the whole frame.
    crate::theme::apply(frame.buffer_mut(), app.look.config.render);
}

/// The connection diagnostics sheet (`D` / `Ctrl-X D`): full frame, facts
/// only, scrollable.
fn draw_diag_sheet(frame: &mut Frame, area: Rect, app: &App, scroll: u16) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    let lines: Vec<Line<'static>> = app
        .diag_sheet_lines()
        .into_iter()
        .map(|l| {
            if l.starts_with("ホスト ") || l == "端末" {
                Line::from(Span::styled(
                    l,
                    Style::default().add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(l)
            }
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", crate::app::DIAG_SHEET_TITLE))
        .title_bottom(Line::from(" Esc で閉じる · j/k でスクロール ").right_aligned());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(block),
        area,
    );
}

/// r12-cost: the `$` cost sheet, full frame, facts only, scrollable.
fn draw_cost_sheet(frame: &mut Frame, area: Rect, app: &App, scroll: u16) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    let lines: Vec<Line<'static>> = app
        .cost_sheet_lines()
        .into_iter()
        .map(|l| {
            if l.ends_with("別") || l.starts_with("合計") {
                Line::from(Span::styled(
                    l,
                    Style::default().add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(l)
            }
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", crate::app::COST_SHEET_TITLE))
        .title_bottom(
            Line::from(" Esc で閉じる · Tab で集計切替 · r で更新 · j/k でスクロール ")
                .right_aligned(),
        );
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(block),
        area,
    );
}

/// The source backing the current scope (if any), for the header's compact
/// stale/error summary and the "selected source" error detail.
fn scoped_source<'a>(app: &'a App, scope: &Scope) -> Option<&'a SourceInfo> {
    let id = match scope {
        Scope::All => return None,
        Scope::Source(id)
        | Scope::Profile(id, _)
        | Scope::Project(id, _, _)
        | Scope::ProjectSub(id, _, _, _) => id,
        Scope::Merged(merged) => merged.connection_id.as_ref()?,
    };
    app.sources.iter().find(|s| &s.id == id)
}

/// Two lines, not one: cramming view/scope/counts/loading/error onto a
/// single 80-column line left no room at all for the dynamic parts (a
/// stale/error marker, "Loading…", or a status message), so they were
/// silently clipped off the right edge whenever the static prefix alone
/// nearly filled the row. Line 1 is the stable identity line (fleet-health
/// marker, view, scope); line 2 is the counts plus whatever is currently
/// happening.
fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let scope_label = scope_label(app);
    let visible = app.visible_rows().len();
    let loaded = app.sessions.len();

    // Compact fleet-health marker up front, so a stale/unreachable host
    // never silently looks healthy.
    let stale_count = app
        .sources
        .iter()
        .filter(|s| s.stale || !s.reachable)
        .count();
    let error_count = app.sources.iter().filter(|s| s.error.is_some()).count();
    let warn_count = app
        .sources
        .iter()
        .filter(|s| !s.warnings.is_empty())
        .count();
    let mut line1 = String::new();
    if stale_count > 0 || error_count > 0 {
        line1.push_str(&format!("[STALE {stale_count}/ERR {error_count}] "));
    }
    if warn_count > 0 {
        line1.push_str(&format!("[WARN {warn_count}] "));
    }
    line1.push_str(&attention_summary(app));
    line1.push_str(&format!(
        "Hermes Sessions — {} — {}",
        app.view.label(),
        scope_label
    ));

    let mut line2 = format!(
        "{visible} shown / {loaded} loaded ({} total)",
        app.total_matching
    );
    // r12-nav: marked rows.
    if !app.nav.marks.is_empty() {
        line2.push_str(&format!(" · 選択 {}件", app.nav.marks.len()));
    }
    if app.loading {
        line2.push_str(" — 読み込み中…");
    }
    // In the box the status sits above the input instead (see
    // `draw_compose_pane`), so the header keeps the counts only.
    let status = if app.mode == Mode::Compose {
        &StatusMessage::None
    } else {
        &app.status
    };
    // The currently scoped source's own error, if it has one and nothing
    // more urgent (a live action status) is already occupying the line.
    if let Some(source) = scoped_source(app, &app.scope)
        && let Some(err) = &source.error
        && matches!(status, StatusMessage::None)
    {
        line2.push_str(&format!(" — source error: {}", sanitize_for_display(err)));
    } else if let Some(source) = scoped_source(app, &app.scope)
        && let Some(warning) = source.warnings.first()
        && matches!(status, StatusMessage::None)
    {
        // Sessions still list; only project grouping may be incomplete.
        let more = source.warnings.len() - 1;
        let more = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        line2.push_str(&format!(
            " — warning: {}{more}",
            sanitize_for_display(warning)
        ));
    }
    // A16: ssh reuse is off for a reason worth knowing (a foreign or
    // unsafe socket directory); shown while nothing more urgent is.
    if matches!(status, StatusMessage::None)
        && let Some(note) = app.ssh_mux_note()
    {
        line2.push_str(&format!(" — ℹ {note}"));
    }
    let mut second = vec![Span::raw(line2)];
    if let Some(span) = status_span(status) {
        second.push(Span::raw(" — "));
        second.push(span);
    }

    let used: usize = second.iter().map(|s| s.content.width()).sum();
    frame.render_widget(
        Paragraph::new(vec![Line::from(line1), Line::from(second)]),
        area,
    );
    // The host strip sits at the right of the second row when it fits.
    let strip = app.host_strip_text();
    if !strip.is_empty() && area.height >= 2 {
        let strip = format!(" {} ", sanitize_for_display(&strip));
        if used + strip.width() + 2 <= area.width as usize {
            let row = Rect::new(area.x, area.y + 1, area.width, 1);
            // r12-look: each host in its accent colour (same text as `strip`).
            frame.render_widget(
                Paragraph::new(crate::look_view::host_strip_line(app)).right_aligned(),
                row,
            );
        }
    }
}

/// `✗ message` in red or `ℹ message` in cyan; `None` when there is nothing.
fn status_span(status: &StatusMessage) -> Option<Span<'static>> {
    match status {
        StatusMessage::Error(msg) => Some(Span::styled(
            format!("✗ {}", sanitize_for_display(msg)),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        StatusMessage::Info(msg) => Some(Span::styled(
            format!("ℹ {}", sanitize_for_display(msg)),
            Style::default().fg(Color::Cyan),
        )),
        StatusMessage::None => None,
    }
}

fn source_label(app: &App, id: &str) -> String {
    app.sources
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.label.clone())
        .unwrap_or_else(|| id.to_owned())
}

/// Source/connection labels and profile names are external (sourced from
/// the registry/bridge), so they are run through [`sanitize_for_display`]
/// here at render time; the underlying `Scope`/`SourceInfo` values used for
/// request-building and equality stay untouched.
fn scope_label(app: &App) -> String {
    let scope = match &app.scope {
        Scope::All => "All sources".to_string(),
        Scope::Source(id) => sanitize_for_display(
            &app.sources
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| id.clone()),
        ),
        Scope::Profile(id, profile) => {
            let label = app
                .sources
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| id.clone());
            sanitize_for_display(&format!("{label}/{profile}"))
        }
        Scope::Project(id, profile, key) => {
            let label = app
                .sources
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| id.clone());
            let project = app
                .sessions
                .iter()
                .find(|s| {
                    &s.connection_id == id
                        && &s.profile == profile
                        && s.project_key.as_ref() == Some(key)
                })
                .and_then(|s| s.project_label.clone())
                .unwrap_or_else(|| key.clone());
            sanitize_for_display(&format!("{label}/{profile}/{project}"))
        }
        Scope::ProjectSub(id, profile, key, sub) => {
            let label = source_label(app, id);
            let row = app.sessions.iter().find(|s| {
                &s.connection_id == id
                    && &s.profile == profile
                    && s.project_key.as_ref() == Some(key)
            });
            let project = row
                .and_then(|s| s.project_label.clone())
                .unwrap_or_else(|| key.clone());
            let sub = if sub.is_empty() {
                crate::app::DIRECT_SUB_LABEL.to_owned()
            } else {
                app.sessions
                    .iter()
                    .find(|s| {
                        &s.connection_id == id
                            && &s.profile == profile
                            && s.project_key.as_ref() == Some(key)
                            && s.project_sub_key.as_ref() == Some(sub)
                    })
                    .and_then(|s| s.project_sub_label.clone())
                    .unwrap_or_else(|| sub.clone())
            };
            sanitize_for_display(&format!("{label}/{profile}/{project}/{sub}"))
        }
        Scope::Merged(merged) => {
            let mut text = format!("Cross-host/{}", merged.label);
            if let Some(id) = &merged.connection_id {
                text.push('/');
                text.push_str(&source_label(app, id));
            }
            if let Some(profile) = &merged.profile {
                text.push('/');
                text.push_str(profile);
            }
            sanitize_for_display(&text)
        }
    };
    // r12-nav: t's dir level.
    let scope = match app.nav_dir_scope() {
        Some(cwd) => format!("{scope} · dir {}", sanitize_for_display(cwd)),
        None => scope,
    };
    if let Some(name) = &app.active_workset {
        format!("Workset {} · {scope}", sanitize_for_display(name))
    } else {
        scope
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    if app.mode == Mode::Compose {
        // Keys only: the status message sits above the input.
        let text = fit_hints(&app.compose_key_hints(), area.width as usize);
        frame.render_widget(Paragraph::new(text), area);
        return;
    }
    if app.mode == Mode::Search {
        // r12-nav: narrow panes keep room for the chips.
        let actions = if area.width < 70 {
            "Enter · Esc"
        } else {
            "Enter full history · Esc clear"
        };
        let query_width =
            (area.width as usize).saturating_sub("SEARCH: _  ".width() + actions.width());
        // r12-nav: chips shown as [key:value].
        let query =
            crate::wrap::clip_start(&crate::nav_filter::display(&app.search_query), query_width);
        let prefix = format!("SEARCH: {query}");
        frame.render_widget(Paragraph::new(format!("{prefix}   {actions}")), area);
        // The real cursor, so an IME opens its candidates at the query.
        set_cursor_in(frame, area, prefix.width());
        return;
    }
    let hints = match app.focus {
        Focus::Preview if app.markdown_preview => {
            "f find · c copy · j/k/Pg scroll · Home/End · m raw · v close · Tab focus · ? help · q quit"
        }
        Focus::Preview => {
            "f find · c copy · j/k/Pg scroll · Home/End · m pretty · v close · Tab focus · ? help · q quit"
        }
        Focus::Scope if area.width < 110 => {
            "j/k move · Enter scope · ←/→ fold · x hosts · Tab focus · ? help · q quit"
        }
        Focus::Scope => {
            "Ctrl-P switch · w sets · j/k move · Enter scope · ←/→ fold projects · Space toggle · x merge hosts · Tab focus · ? help · q quit"
        }
        Focus::List if area.width < 110 => {
            "Ctrl-P switch · w sets · / local filter · ? help · q quit"
        }
        Focus::List => {
            "Ctrl-P switch · w sets · / local filter · Enter open · Tab focus · p pin · R rename · n more · M mouse · b/v panes · ? help · q quit"
        }
    };
    let mut text = String::new();
    if !app.search_query.is_empty() {
        text.push_str(&format!(
            "filter: {}  ",
            crate::nav_filter::display(&app.search_query) // r12-nav
        ));
    }
    // The box keys lead in the list: they are what it is mostly used for.
    if app.focus == Focus::List {
        text.push_str("i 入力欄 · I 要対応 · ");
    }
    text.push_str(hints);
    frame.render_widget(Paragraph::new(text), area);
}

/// Puts the real terminal cursor `col` cells into the one-row `area`
/// (clamped inside it), for IME candidate windows.
pub(crate) fn set_cursor_in(frame: &mut Frame, area: Rect, col: usize) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let x = area.x + (col.min(u16::MAX as usize) as u16).min(area.width - 1);
    frame.set_cursor_position((x, area.y));
}

fn draw_body(frame: &mut Frame, area: Rect, app: &App) {
    let geometry = crate::layout::compute_body_geometry(area.width, &app.layout);

    let mut constraints = Vec::new();
    if geometry.sources_visible {
        constraints.push(Constraint::Length(geometry.sources_width));
    }
    constraints.push(Constraint::Length(geometry.sessions_width));
    if geometry.preview_visible {
        constraints.push(Constraint::Length(geometry.preview_width));
    }

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    let mut idx = 0;
    if geometry.sources_visible {
        draw_scope_pane(frame, columns[idx], app);
        idx += 1;
    }
    draw_list_pane(frame, columns[idx], app);
    idx += 1;
    if app.mode == Mode::Compose {
        // The box takes Preview's column; without one (compact width) it
        // opens like the compact Preview overlay.
        if geometry.preview_visible {
            draw_compose_pane(frame, columns[idx], app);
        } else {
            let full = frame.area();
            let (width, height) = crate::layout::preview_overlay_size(full.width, full.height);
            let popup = Rect::new(
                full.x + (full.width - width) / 2,
                full.y + (full.height - height) / 2,
                width,
                height,
            );
            frame.render_widget(Clear, popup);
            draw_compose_pane(frame, popup, app);
        }
        return;
    }
    if geometry.preview_visible {
        draw_preview_pane(frame, columns[idx], app, app.focus == Focus::Preview);
    } else if app.preview_overlay_active() {
        // Below `WIDE_THRESHOLD`, Preview never gets its own column (see
        // `compute_body_geometry`) — Sources/Sessions keep the width
        // instead. `v` opens this ad-hoc full-frame overlay so Preview is
        // still reachable at a compact width, rather than squeezing it into
        // an unreadable sliver column alongside the other two.
        let full = frame.area();
        let (width, height) = crate::layout::preview_overlay_size(full.width, full.height);
        let popup = Rect::new(
            full.x + (full.width - width) / 2,
            full.y + (full.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        draw_preview_pane(frame, popup, app, true);
    }
}

fn draw_scope_pane(frame: &mut Frame, area: Rect, app: &App) {
    let block = pane_block("Sources", app.focus == Focus::Scope);
    let nodes = app.scope_tree();
    let range = visible_item_range(area, nodes.len(), app.scope_offset, 1);
    let inner_width = area.width.saturating_sub(2) as usize;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let count_width = nodes[range.clone()]
        .iter()
        .map(|node| node.count.to_string().len())
        .max()
        .unwrap_or(1);
    let items: Vec<ListItem> = nodes[range.clone()]
        .iter()
        .map(|node| {
            let label = scope_row_label(app, node, inner_width, now, count_width);
            let mut style = Style::default();
            if node.scope == app.scope {
                style = style.add_modifier(Modifier::BOLD);
            }
            if matches!(node.scope, Scope::Project(..) | Scope::ProjectSub(..))
                && node.scope != app.scope
            {
                style = style.fg(Color::Cyan);
            }
            ListItem::new(Line::from(Span::styled(label, style)))
        })
        .collect();

    let mut state = ListState::default();
    state.select(
        range
            .contains(&app.scope_selected)
            .then(|| app.scope_selected - range.start),
    );
    let highlight = if app.focus == Focus::Scope {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let list = List::new(items).block(block).highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut state);
}

/// A source/profile row's health marker: "!" when the underlying source is
/// stale, unreachable, carries an error, or could not read a profile's
/// projects.db — a blank space otherwise, so column alignment stays stable
/// whether or not a row is affected.
fn source_health_marker(app: &App, id: &str) -> &'static str {
    match app.sources.iter().find(|s| s.id == id) {
        Some(s) if s.stale || !s.reachable || s.error.is_some() || !s.warnings.is_empty() => "!",
        _ => " ",
    }
}

/// Rows render *hierarchically*: each level shows only its own name under
/// the already-visible parent, not the parent's label repeated. Repeating a
/// long host label left only a few columns for the name itself at the
/// sidebar's width, making distinct profiles/projects indistinguishable.
/// The loaded-session count is right-aligned so it never shifts with names;
/// when the pane is wide enough, a fixed-width activity column (`●` for
/// activity in the last 15 minutes, then the compact age) sits before it.
fn scope_row_label(
    app: &App,
    node: &crate::app::ScopeNode,
    width: usize,
    now: f64,
    count_width: usize,
) -> String {
    let (marker, indent) = match &node.scope {
        Scope::All => (" ", ""),
        Scope::Source(id) => (source_health_marker(app, id), " "),
        Scope::Profile(id, _) => (source_health_marker(app, id), "  "),
        Scope::Project(id, _, _) if node.expandable => (source_health_marker(app, id), "   "),
        Scope::Project(id, _, _) => (source_health_marker(app, id), "     "),
        Scope::ProjectSub(id, _, _, _) => (source_health_marker(app, id), "       "),
        Scope::Merged(merged) => match &merged.connection_id {
            None => (" ", " "),
            Some(id) if merged.profile.is_none() => (source_health_marker(app, id), "     "),
            Some(id) => (source_health_marker(app, id), "       "),
        },
    };
    let disclosure = match (&node.scope, node.expandable, node.expanded) {
        (_, true, true) => "▾ ",
        (_, true, false) => "▸ ",
        (Scope::Profile(..), false, _) => "  ",
        _ => "",
    };
    let count = if width >= ACTIVITY_MIN_WIDTH {
        let dot = if node.latest > 0.0 && now - node.latest <= ACTIVE_WINDOW_SECS {
            "●"
        } else {
            " "
        };
        format!(
            "{dot}{:>3} {:>count_width$}",
            compact_age(node.latest, now),
            node.count
        )
    } else {
        node.count.to_string()
    };
    let prefix = format!("{marker}{indent}{disclosure}");
    let name_width = width
        .saturating_sub(prefix.width())
        .saturating_sub(count.width() + 1);
    let name = ellipsize(&sanitize_for_display(&node.label), name_width);
    let pad = width
        .saturating_sub(prefix.width() + name.width() + count.width())
        .max(1);
    let line = format!("{prefix}{name}{}{count}", " ".repeat(pad));
    if line.width() > width {
        ellipsize(&line, width)
    } else {
        line
    }
}

/// Narrower Sources panes keep the whole width for names and counts.
const ACTIVITY_MIN_WIDTH: usize = 22;
const ACTIVE_WINDOW_SECS: f64 = 15.0 * 60.0;

/// At most three cells: `now`, `59m`, `23h`, `99d`, `52w`, `3y`; empty when
/// the activity time is unknown. `now` is passed in for deterministic tests.
pub fn compact_age(timestamp: f64, now: f64) -> String {
    if !timestamp.is_finite() || timestamp <= 0.0 || !now.is_finite() {
        return String::new();
    }
    let seconds = (now - timestamp).max(0.0) as u64;
    let days = seconds / 86_400;
    match seconds {
        0..60 => "now".into(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        _ if days < 100 => format!("{days}d"),
        _ if days < 365 => format!("{}w", days / 7),
        _ => format!("{}y", (days / 365).min(99)),
    }
}

/// Shortens `cwd` to its final path component(s) so it fits the metadata
/// line without crowding out the connection/profile/message-count fields
/// that share it — the full absolute path rarely adds disambiguating value
/// once a title is already visible on its own line above.
fn short_cwd(cwd: &str, max_width: usize) -> String {
    let tail = cwd.rsplit('/').find(|seg| !seg.is_empty()).unwrap_or(cwd);
    ellipsize(tail, max_width)
}

fn draw_list_pane(frame: &mut Frame, area: Rect, app: &App) {
    let visible = app.visible_rows();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let group_mode = app.group_mode();
    let title = match group_mode {
        GroupMode::None => "Sessions",
        GroupMode::Project => "Sessions · project",
        GroupMode::Profile => "Sessions · profile",
    };
    // r12-attn: the 要対応順 sort and status filter show in the title.
    let title = format!("{title}{}", app.alerts_title_suffix());
    let block = pane_block(&title, app.focus == Focus::List);
    if visible.is_empty() {
        let dim = Style::default().fg(Color::DarkGray);
        let (message, next) = match app.empty_list_reason() {
            // An empty list while the first answer is still out is not
            // "no history"; say it is loading instead.
            _ if app.loading => ("読み込み中…", ""),
            EmptyListReason::FilteredToZero => (
                "一致するセッションがありません",
                "Esc 絞り込み解除 · / で検索し直す",
            ),
            EmptyListReason::ScopeNarrowedToZero => (
                "このスコープにはセッションがありません",
                "Tab → Sources でスコープを変える · 5 すべて · r 再読込",
            ),
            EmptyListReason::NoHistory | EmptyListReason::NotEmpty => (
                "セッションがありません",
                "Ctrl-N 新規 · r 再読込 · 5 すべての種類",
            ),
        };
        let mut text = vec![Line::from(message)];
        if !next.is_empty() {
            text.push(Line::default());
            text.push(Line::from(Span::styled(next, dim)));
        }
        frame.render_widget(
            Paragraph::new(text).wrap(Wrap { trim: false }).block(block),
            area,
        );
        return;
    }
    // Interior width available to each row's text, after the list's own
    // left gutter (selection marker) and the block's borders.
    let inner_width = area.width.saturating_sub(4) as usize;
    let range = visible_item_range(area, visible.len(), app.list_offset, 2);
    let items: Vec<ListItem> = visible[range.clone()]
        .iter()
        .enumerate()
        .map(|(offset, session)| {
            let pin_marker = if session.pinned { "*" } else { " " };
            let stale_marker = if session.stale { "!" } else { " " };
            let (status, status_color) = match session.runtime_status.as_deref() {
                Some("needs-input") => ("needs-input", Color::Yellow),
                Some("working") => ("working", Color::Cyan),
                Some("background") => ("background", Color::Blue),
                Some("unread") => ("unread", Color::Magenta),
                Some("idle") => ("idle", Color::DarkGray),
                _ => ("unknown", Color::DarkGray),
            };
            // Open is a separate, manager-owned mapping, never inferred from
            // recency, runtime activity, or an arbitrary process being alive.
            let opened = if session
                .open_pane_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
            {
                "[open] "
            } else {
                ""
            };
            let badge = format!("[{status}] ");
            // The input box's own state for exactly this owner.
            let (attention, attention_color) = match app.owner_attention(&session.owner_key()) {
                Some(a) => (format!("{} ", a.badge()), attention_color(a)),
                None => (String::new(), Color::Reset),
            };
            // Mattermost unread replies, only when the bridge knows them.
            let unread = crate::mm_view::unread_badge(session)
                .map(|b| format!("{b} "))
                .unwrap_or_default();
            let title_width = inner_width.saturating_sub(
                3 + attention.width() + badge.width() + opened.width() + unread.width(),
            );
            // r12-nav: `+` marks a selected row, ミュート a local mute.
            let owner_key = session.owner_key();
            let mark = if app.is_marked(&owner_key) { "+" } else { " " };
            let muted = if app.is_muted(&owner_key) {
                "ミュート "
            } else {
                ""
            };
            let title_width = title_width.saturating_sub(muted.width());
            let title_line = Line::from(vec![
                Span::raw(format!("{pin_marker}{stale_marker}")),
                Span::styled(
                    mark,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(muted, Style::default().fg(Color::DarkGray)),
                Span::styled(
                    attention,
                    Style::default()
                        .fg(attention_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(badge, Style::default().fg(status_color)),
                Span::styled(opened, Style::default().fg(Color::Green)),
                Span::styled(
                    unread,
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(ellipsize(
                    &crate::library_ui::label(&session.title),
                    title_width,
                )),
            ]);
            let metadata = if group_mode == GroupMode::None {
                crate::library_ui::label(&format!(
                    "    {} · {}/{} · {} msg · {}",
                    relative_time(session.last_active, now),
                    session.connection_label,
                    session.profile,
                    session.message_count,
                    short_cwd(&session.cwd, inner_width.saturating_sub(35).max(4)),
                ))
            } else {
                // Group boundaries live INSIDE the existing metadata line.
                // Never inject header items: mouse indices and two-row wheel
                // offsets must remain exactly the visible session indices.
                let index = range.start + offset;
                let boundary = index == 0
                    || group_key(visible[index - 1], group_mode) != group_key(session, group_mode);
                let marker = if boundary { "┌" } else { "│" };
                let group = match group_mode {
                    GroupMode::Project => {
                        let project = project_key(session)
                            .map(|key| session.project_label.clone().unwrap_or(key.project))
                            .unwrap_or_else(|| "unknown project".into());
                        format!(
                            "project {}",
                            ellipsize(
                                &crate::library_ui::label(&project),
                                inner_width.saturating_sub(12).min(18)
                            )
                        )
                    }
                    GroupMode::Profile => crate::library_ui::label(&session.profile),
                    GroupMode::None => unreachable!("ungrouped metadata handled above"),
                };
                crate::library_ui::label(&format!(
                    " {marker} {group} · {}/{} · {} msg · {}",
                    session.connection_label,
                    session.profile,
                    session.message_count,
                    relative_time(session.last_active, now),
                ))
            };
            let meta_line = Line::from(Span::styled(
                metadata,
                if group_mode == GroupMode::None {
                    Style::default().add_modifier(Modifier::DIM)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ));
            ListItem::new(vec![title_line, meta_line])
        })
        .collect();

    let mut state = ListState::default();
    state.select(
        range
            .contains(&app.selected)
            .then(|| app.selected - range.start),
    );
    let highlight = if app.focus == Focus::List {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let list = List::new(items).block(block).highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut state);
}

/// `app.preview_lines()` is already empty whenever the cached preview
/// belongs to a different owner than the current selection (including
/// "nothing fetched yet") — see [`App::preview_lines`]'s own doc comment —
/// so that single check is enough to tell a genuinely-unselected list apart
/// from a selection whose preview just hasn't arrived/caught up yet, without
/// ever falling back to rendering the stale cached body underneath it.
fn draw_preview_pane(frame: &mut Frame, area: Rect, app: &App, focused: bool) {
    let inner_width = area.width.saturating_sub(2);
    let inner_height = area.height.saturating_sub(2);
    let rendered = app.preview_text();
    let body = if rendered.lines.is_empty() {
        if let Some(row) = app.visible_rows().get(app.selected) {
            let mm: String = app
                .mm_lines_for(&row.owner_key())
                .iter()
                .map(|line| format!("{line}\n"))
                .collect();
            ratatui::text::Text::from(sanitize_for_display(&format!(
                "{}/{} — {}\ncwd: {}\n{mm}\nLoading preview…",
                row.connection_id, row.profile, row.id, row.cwd
            )))
        } else {
            ratatui::text::Text::from("No preview loaded")
        }
    } else {
        rendered
    };
    let total = Paragraph::new(body.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner_width);
    let max_scroll = total.saturating_sub(inner_height as usize);
    let position = usize::from(app.preview_scroll).min(max_scroll);
    let bottom = position.saturating_add(inner_height as usize).min(total);
    let top = if bottom > position { position + 1 } else { 0 };
    let end_marker = if bottom == total && total > 0 && inner_height > 0 {
        "末尾 "
    } else {
        ""
    };
    // Put the marker first so it survives even when a narrow pane clips a
    // large numeric range. The range describes the whole visible page, not
    // just its first row (which never reaches `total` at End).
    let block = pane_block("Preview", focused)
        .title_bottom(format!(" {end_marker}{top}-{bottom}/{total} "));
    frame.render_widget(
        Paragraph::new(body)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((position as u16, 0)),
        area,
    );
    if inner_width > 0 && inner_height > 0 {
        // Paint over the existing right border, not the text interior: the
        // content width and word-wrap contract must stay exactly unchanged.
        let bar_area = Rect::new(area.right() - 1, area.y + 1, 1, inner_height);
        // ratatui 0.28 treats content_length as the number of scroll positions,
        // with its final position at content_length - 1. Using total rows here
        // leaves the thumb above the bottom even on the last full page.
        let mut state = ScrollbarState::new(max_scroll + 1)
            .position(position)
            .viewport_content_length(inner_height as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("░"))
                .track_style(Style::default().fg(Color::DarkGray))
                .thumb_symbol("█")
                .thumb_style(Style::default().fg(if focused { Color::Cyan } else { Color::Gray })),
            bar_area,
            &mut state,
        );
    }
}

/// The one newline hint string. TODO(merge): replace with hs-A's
/// `crate::terminal::NEWLINE_KEYS`.
use crate::terminal::NEWLINE_KEYS;

/// Rows the input box may grow to before it scrolls.
const COMPOSE_MAX_ROWS: usize = 6;

/// The line(s) right above the input while an ACP reply runs:
/// `✻ 考え中… (12s · Ctrl-C で中断 · Esc で一覧へ)`, plus the queue size.
/// The running line is fitted to `width` rather than wrapped.
fn compose_status_lines(
    thread: Option<&crate::app::TurnThread>,
    width: usize,
    style: crate::activity::AnimStyle,
) -> Vec<Line<'static>> {
    use crate::activity as act;
    use crate::app::AcpConn;
    let Some(t) = thread else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(turn) = t.running_acp() {
        // One clock read per frame; everything below is a pure function of it.
        let now = Instant::now();
        let since = |at: Option<Instant>| at.map(|a| now.saturating_duration_since(a));
        let elapsed = since(turn.started).unwrap_or_default();
        let quiet = since(turn.last_event.or(turn.started)).unwrap_or_default();
        let asking = t.ask.is_some();
        // A running tool is working, not stalled: its own clock, no red.
        let tool_for = since(turn.running_tool_since()).filter(|_| quiet >= act::STALL_AFTER);
        // r12-cost: a compression turn is the compaction itself, not a stall.
        let compacting = turn.compacting();
        let stall = if asking || tool_for.is_some() || compacting {
            0.0
        } else {
            act::stall_level(quiet)
        };
        let header = if compacting && !asking && t.acp != AcpConn::Connecting {
            "圧縮中…".to_string()
        } else {
            act::header_text(&act::HeaderInput {
                connecting: t.acp == AcpConn::Connecting,
                tool: crate::tool_runs::status_tool(turn, now), // r11-render
                thought: turn.thought_header(),
                stale_thought: turn.thought_fresh,
                asking,
                streaming: since(turn.last_text).is_some_and(|d| d < act::STREAMING_WINDOW),
                animate: style.animate,
                elapsed,
                seed: act::turn_seed(t.id, t.turns.len().saturating_sub(1)),
            })
        };
        let tokens = match (turn.usage_base, t.usage) {
            (Some(base), Some((used, _))) => Some(used.saturating_sub(base)),
            _ => None,
        };
        let facts = act::StatusFacts {
            elapsed: crate::app::format_elapsed(elapsed),
            tokens: act::token_text(tokens),
            stall: match (asking, tool_for) {
                (true, _) => None,
                (false, Some(d)) => Some(act::tool_running_text(d)),
                (false, None) if compacting => None,
                (false, None) => act::stall_text(quiet),
            },
        };
        let glyph = format!("{} ", act::glyph(elapsed, style));
        let (header, suffix) = act::fit_status(
            width,
            crate::wrap::display_width(&glyph),
            &sanitize_for_display(&header),
            &facts,
        );
        let mut spans = vec![Span::styled(
            glyph,
            Style::default().fg(act::glyph_color(elapsed, stall, style)),
        )];
        spans.extend(act::shimmer_spans(&header, elapsed, style, stall));
        spans.push(Span::styled(suffix, Style::default().fg(Color::DarkGray)));
        lines.push(Line::from(spans));
    }
    if let Some(hint) = crate::compose_view::compress_hint(t) {
        lines.push(hint);
    }
    if let Some(warning) = t.edit_watchdog() {
        lines.push(Line::from(Span::styled(
            format!("! {warning}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }
    lines.extend(queued_lines(&t.queued, t.queue_paused()));
    if let Some((error, text)) = crate::app::connection_badge(t) {
        lines.push(Line::from(Span::styled(
            sanitize_for_display(&text),
            Style::default().fg(if error { Color::Red } else { Color::Yellow }),
        )));
    }
    lines
}

/// The other boxes needing a look (`他に ? 1 · Ctrl-X I で移動`) and the
/// type-ahead guard of a question that just appeared.
fn compose_notes(attention: Option<String>, ask_pause: Option<String>) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(note) = ask_pause {
        lines.push(Line::from(Span::styled(
            note,
            Style::default().fg(Color::Yellow),
        )));
    }
    if let Some(note) = attention {
        lines.push(Line::from(Span::styled(
            sanitize_for_display(&note),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines
}

/// Messages typed with Tab, dim above the input, newest last.
fn queued_lines(queued: &[String], held: bool) -> Vec<Line<'static>> {
    const SHOWN: usize = 3;
    if queued.is_empty() {
        return Vec::new();
    }
    let dim = Style::default().fg(Color::DarkGray);
    let header = if held {
        Line::from(Span::styled(
            format!(
                "⏸ 予約 {} 件を保留中 · Enter で再開 · Ctrl-C で破棄",
                queued.len()
            ),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from(Span::styled(
            format!(
                "  予約 {} 件 (Ctrl-X Q で一覧 · Alt+↑ で戻す · Ctrl-C で取消)",
                queued.len()
            ),
            dim,
        ))
    };
    let mut lines = vec![header];
    if queued.len() > SHOWN {
        lines.push(Line::from(Span::styled(
            format!("    … ほか {} 件", queued.len() - SHOWN),
            dim,
        )));
    }
    for q in &queued[queued.len().saturating_sub(SHOWN)..] {
        let first = sanitize_for_display(q.lines().next().unwrap_or_default());
        let more = if q.lines().nth(1).is_some() {
            " …"
        } else {
            ""
        };
        lines.push(Line::from(Span::styled(
            format!("    ⋯ {first}{more}"),
            dim,
        )));
    }
    lines
}

/// Hermes' "⏩ Steer queued for the active turn: <text>" as a dim system line.
pub(crate) fn steer_line(ack: &str) -> Line<'static> {
    let text = ack
        .split_once("active turn:")
        .map(|(_, rest)| rest.trim())
        .unwrap_or(ack.trim());
    Line::from(Span::styled(
        format!("⏩ 割り込みを渡しました: {}", sanitize_for_display(text)),
        Style::default().fg(Color::DarkGray),
    ))
}

/// A list popup (`@file` / history search) inside the conversation's
/// border, sitting on its bottom edge.
fn draw_list_popup(
    frame: &mut Frame,
    conv: Rect,
    title: String,
    lines: Vec<Line<'static>>,
) -> Option<Rect> {
    let height = (lines.len() as u16 + 2).min(conv.height.saturating_sub(2));
    if height < 3 || conv.width < 6 {
        return None;
    }
    let rect = Rect::new(
        conv.x + 1,
        conv.y + conv.height - 1 - height,
        conv.width - 2,
        height,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
        rect,
    );
    Some(rect)
}

fn list_row(text: String, selected: bool) -> Line<'static> {
    if selected {
        Line::from(Span::styled(
            format!("› {text}"),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(format!("  {text}"))
    }
}

fn draw_file_popup(frame: &mut Frame, conv: Rect, app: &App, popup: crate::app::FilePopup) {
    use crate::app::FilePopup;
    let dim = Style::default().fg(Color::DarkGray);
    let mut title = "ファイル (Tab で挿入 · Esc で閉じる)".to_string();
    let mut first = 0;
    let lines = match popup {
        FilePopup::Loading => vec![Line::from(Span::styled("取得中…", dim))],
        FilePopup::NoCwd => vec![Line::from(Span::styled(
            "作業フォルダが不明なため一覧を表示できません",
            dim,
        ))],
        FilePopup::Failed(e) => vec![Line::from(Span::styled(
            format!("一覧を取得できませんでした: {e}"),
            Style::default().fg(Color::Red),
        ))],
        FilePopup::Items(items) if items.is_empty() => {
            vec![Line::from(Span::styled("一致するファイルなし", dim))]
        }
        FilePopup::Items(items) => {
            let sel = app.compose.popup_sel.min(items.len() - 1);
            title = format!(
                "ファイル {}/{} (Tab で挿入 · Esc で閉じる)",
                sel + 1,
                items.len()
            );
            let rows = crate::app::popup_rows(conv.height.saturating_sub(2) as usize);
            first = crate::app::popup_window(sel, items.len(), rows);
            items
                .into_iter()
                .enumerate()
                .skip(first)
                .take(rows)
                .map(|(i, p)| list_row(sanitize_for_display(&p), i == sel))
                .collect()
        }
    };
    if let Some(rect) = draw_list_popup(frame, conv, title, lines) {
        note_popup_inner(crate::app::PopupKind::File, rect, first);
    }
}

fn draw_history_search(frame: &mut Frame, conv: Rect, app: &App) {
    let Some(search) = &app.compose.search else {
        return;
    };
    let matches = app.history_matches();
    let lines: Vec<Line<'static>> = if matches.is_empty() {
        vec![Line::from(Span::styled(
            "一致なし",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        let sel = search.sel.min(matches.len() - 1);
        let first = sel.saturating_sub(crate::app::LIST_POPUP_ROWS - 1);
        matches
            .iter()
            .enumerate()
            .skip(first)
            .take(crate::app::LIST_POPUP_ROWS)
            .map(|(i, m)| {
                let one = sanitize_for_display(&m.replace('\n', " ⏎ "));
                list_row(one, i == sel)
            })
            .collect()
    };
    let query = format!("履歴検索: {}", sanitize_for_display(&search.query));
    let col = query.width();
    let rect = draw_list_popup(
        frame,
        conv,
        format!("{query} (Ctrl-R で前へ · Enter で入力欄へ · Esc)"),
        lines,
    );
    // The query is typed into the popup's title: the real cursor goes there.
    if let Some(rect) = rect {
        let title_row = Rect::new(rect.x + 1, rect.y, rect.width.saturating_sub(2), 1);
        set_cursor_in(frame, title_row, col);
    }
}

/// The question modal that replaces the input box: (lines, title, cursor
/// row/col inside the block when the free-text field is open).
fn ask_modal_lines(
    ask: &crate::app::AskState,
) -> (Vec<Line<'static>>, &'static str, Option<(usize, usize)>) {
    use crate::app::AskKind;
    let mut lines: Vec<Line<'static>> = sanitize_for_display(&ask.question)
        .lines()
        .map(|l| {
            Line::from(Span::styled(
                l.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ))
        })
        .collect();
    lines.push(Line::default());
    let mut labels: Vec<String> = ask
        .choices
        .iter()
        .map(|c| sanitize_for_display(&c.label))
        .collect();
    if ask.has_other() {
        labels.push("その他(自由入力)".to_string());
    }
    for (i, label) in labels.iter().enumerate() {
        let selected = i == ask.sel && ask.editing.is_none();
        let check = if ask.multi {
            if ask.checked.get(i).copied().unwrap_or(false) {
                "[x] "
            } else {
                "[ ] "
            }
        } else {
            ""
        };
        let text = format!(
            "{}{check}{}. {label}",
            if selected { "› " } else { "  " },
            i + 1
        );
        let style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    let mut cursor = None;
    if let Some(edit) = &ask.editing {
        let edit = sanitize_for_display(edit);
        let mut rows: Vec<&str> = edit.split('\n').collect();
        if rows.is_empty() {
            rows.push("");
        }
        for (i, r) in rows.iter().enumerate() {
            lines.push(Line::from(format!(
                "{}{r}",
                if i == 0 { "> " } else { "  " }
            )));
        }
        cursor = Some((
            lines.len() - 1,
            2 + rows.last().map(|r| r.width()).unwrap_or(0),
        ));
    }
    let hint = match (&ask.kind, ask.editing.is_some(), ask.multi) {
        (_, true, _) => "Enter で送信 · Esc で戻る",
        (AskKind::Clarify, false, true) => "Space で切替 · Enter で送信 · Esc でスキップ",
        (AskKind::Clarify, false, false) => {
            "数字/↑↓ で選択 · Enter で決定 · Esc でスキップ · Ctrl-X A 入力欄で答える" // r11-input
        }
        (AskKind::Approval, false, _) => "数字/↑↓ で選択 · Enter で決定 · Esc で拒否",
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(Color::DarkGray),
    )));
    let title = match ask.kind {
        AskKind::Clarify => "質問",
        AskKind::Approval => "承認が必要です",
    };
    (lines, title, cursor)
}

/// The slash popup's rows, drawn over the bottom of the conversation.
fn draw_slash_popup(
    frame: &mut Frame,
    conv: Rect,
    app: &App,
    popup: Option<Vec<&crate::app::SlashCommand>>,
) {
    let dim = Style::default().fg(Color::DarkGray);
    if conv.width < 6 {
        return;
    }
    let rows = crate::app::popup_rows(conv.height.saturating_sub(2) as usize);
    let mut title = "コマンド".to_string();
    let mut first = 0;
    let lines: Vec<Line> = match popup {
        None => vec![Line::from(Span::styled(
            app.slash_loading_label(std::time::Instant::now()),
            dim,
        ))],
        Some(c) if c.is_empty() => vec![Line::from(Span::styled("一致するコマンドなし", dim))],
        Some(c) => {
            let sel = app.compose.popup_sel.min(c.len() - 1);
            title = format!("コマンド 候補 {}/{}", sel + 1, c.len());
            // r11 item 4: a header heads each section and is never selected.
            let display = crate::app::popup_display_rows(&c);
            let sel_row = display.iter().position(|r| *r == Some(sel)).unwrap_or(0);
            first = crate::app::popup_window(sel_row, display.len(), rows);
            display
                .iter()
                .enumerate()
                .skip(first)
                .take(rows)
                .map(|(at, r)| match r {
                    Some(i) => slash_row(c[*i], *i == sel, dim),
                    None => {
                        let skills = display
                            .get(at + 1)
                            .copied()
                            .flatten()
                            .is_some_and(|i| c[i].src == crate::app::CommandSrc::Skill);
                        let label = if skills {
                            crate::app::SECTION_SKILLS
                        } else {
                            crate::app::SECTION_COMMANDS
                        };
                        Line::from(Span::styled(
                            format!(" {label}"),
                            dim.add_modifier(Modifier::BOLD),
                        ))
                    }
                })
                .collect()
        }
    };
    let mut lines = lines;
    if let Some(note) = app.slash_note() {
        lines.push(Line::from(Span::styled(note, dim)));
    }
    // Inside the conversation's border, sitting on its bottom edge.
    let height = (lines.len() as u16 + 2).min(conv.height.saturating_sub(2));
    if height < 3 {
        return;
    }
    let rect = Rect::new(
        conv.x + 1,
        conv.y + conv.height - 1 - height,
        conv.width - 2,
        height,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
        rect,
    );
    note_popup_inner(crate::app::PopupKind::Slash, rect, first);
}

/// Where a popup's rows landed, so a click can select one (mouse_app.rs).
fn note_popup_inner(kind: crate::app::PopupKind, rect: Rect, first: usize) {
    crate::app::note_popup_rows(
        kind,
        Rect::new(
            rect.x + 1,
            rect.y + 1,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        ),
        first,
    );
}

/// One slash popup row: `/name <hint>  tag  desc`; the tag (plugin / quick /
/// skill) sits before the description so a narrow screen never clips it.
fn slash_row(cmd: &crate::app::SlashCommand, selected: bool, dim: Style) -> Line<'static> {
    let name_style = if selected {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Cyan)
    };
    let mut spans = vec![Span::styled(format!("/{}", cmd.name), name_style)];
    if !cmd.hint.is_empty() {
        spans.push(Span::styled(format!(" <{}>", cmd.hint), dim));
    }
    if let Some(tag) = cmd.src.tag() {
        spans.push(Span::styled(format!("  {tag}"), dim));
    }
    spans.push(Span::raw(format!("  {}", cmd.desc)));
    Line::from(spans)
}

/// The input box under the conversation: messages pinned to the bottom,
/// pending turns streaming in below them, the status line and the input (or
/// a question from the agent) at the bottom.
fn draw_compose_pane(frame: &mut Frame, area: Rect, app: &App) {
    use crate::app::{Cell, ComposeTarget};
    if area.width < 4 || area.height < 5 {
        return;
    }
    let inner_w = area.width.saturating_sub(2) as usize;
    let thread = app.compose_thread();
    let ask = app.compose_ask();
    // The editor keeps control characters out, so its layout is what is drawn.
    let (rows, (cursor_row, cursor_col)) = app.compose.input.layout(inner_w);
    let input_h = rows.len().clamp(1, COMPOSE_MAX_ROWS);
    let modal = ask.map(|a| match a.kind {
        crate::app::AskKind::Approval => {
            let place = thread
                .map(|t| format!("{}/{}", t.connection_id, t.profile))
                .unwrap_or_default();
            let cwd = thread.and_then(|t| {
                t.cwd.clone().or_else(|| {
                    let owner = t.owner.as_ref()?;
                    app.sessions
                        .iter()
                        .find(|r| r.owner_key() == *owner)
                        .map(|r| r.cwd.clone())
                })
            });
            (
                crate::compose_view::approval_modal_lines(a, &place, cwd.as_deref(), inner_w),
                "承認が必要です",
                None,
            )
        }
        // r11-input: several questions show as one card.
        crate::app::AskKind::Clarify => match app.clarify_card() {
            Some(card) => {
                let (lines, cursor) = crate::clarify_view::card_lines(&card, inner_w);
                (lines, "質問", cursor)
            }
            None => ask_modal_lines(a),
        },
    });
    let bottom_h = match &modal {
        Some((lines, _, _)) => {
            let max = (area.height as usize).saturating_sub(5).max(3);
            Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(area.width.saturating_sub(2))
                .min(max)
                + 2
        }
        None => input_h + 2,
    };
    let mut status = crate::chrome_view::plan_tray_lines(thread, app.compose.plan_open);
    // Feedback for what the user just did, near where they typed it; the
    // running line keeps its place right above the input.
    if let Some(span) = status_span(&app.status) {
        status.push(Line::from(span));
    }
    status.extend(compose_notes(
        app.compose_attention_note(),
        app.compose_ask_pause_note(),
    ));
    // r11-input: a parked clarify waits for text typed in the box.
    if let Some(note) = app.clarify_parked_note() {
        status.push(Line::from(Span::styled(
            note,
            Style::default().fg(Color::Yellow),
        )));
    }
    status.extend(compose_status_lines(
        thread,
        area.width as usize,
        app.compose.anim,
    ));
    status.extend(crate::inbox_view::stuck_lines(app)); // r12-attn
    // Wrapped: the edit-watchdog warning is long and must stay readable.
    let status_h = Paragraph::new(status.clone())
        .wrap(Wrap { trim: false })
        .line_count(area.width)
        .min((area.height as usize).saturating_sub(bottom_h + 3));
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(status_h as u16),
            Constraint::Length(bottom_h as u16),
        ])
        .split(area);
    let dim = Style::default().fg(Color::DarkGray);
    let running = thread.is_some_and(|t| t.running());
    let place = match app.compose.target.as_ref() {
        Some(ComposeTarget::Draft(d)) => format!(
            "新しいセッション · {}/{} · {}",
            d.connection_id, d.profile, d.cwd
        ),
        Some(ComposeTarget::Owner(o)) => format!("{}/{} — {}", o.connection_id, o.profile, o.id),
        Some(ComposeTarget::Thread(_)) => thread
            .map(|t| {
                format!(
                    "新しいセッション · {}/{} (id の確定待ち)",
                    t.connection_id, t.profile
                )
            })
            .unwrap_or_default(),
        None => String::new(),
    };
    let mut lines = crate::wrap::Rows::new(inner_w);
    // Each block's first row, so scrolling can anchor on content.
    let mut marks: Vec<(crate::app::RowKey, usize)> = vec![(crate::app::RowKey::Head, 0)];
    lines.push(Line::from(Span::styled(sanitize_for_display(&place), dim)));
    let base = app.compose_messages();
    if let Some((label, failed)) = app.compose_cache_label() {
        marks.push((crate::app::RowKey::Badge, lines.len()));
        let style = if failed {
            Style::default().fg(Color::Yellow)
        } else {
            dim
        };
        lines.push(Line::from(Span::styled(
            sanitize_for_display(&label),
            style,
        )));
    }
    lines.push(Line::default());
    let mark = app.compose_unread_mark();
    let mut unread_placed = false;
    let unread_divider = || {
        Line::from(Span::styled(
            "──── ここから未読 (Ctrl-X U) ────",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ))
    };
    let unread_at = app.compose_unread_index(&base);
    for (index, m) in base.iter().enumerate() {
        if !unread_placed && unread_at == Some(index) {
            unread_placed = true;
            marks.push((crate::app::RowKey::Unread, lines.len()));
            lines.push(unread_divider());
        }
        marks.push((crate::app::RowKey::Base(index), lines.len()));
        // r10-c: a bookmarked history row carries its rule above it.
        if let Some(rule) = app.box_bookmark_rule(m) {
            lines.push(Line::from(Span::styled(
                sanitize_for_display(&rule),
                Style::default().fg(Color::Yellow),
            )));
        }
        let (label, color) = match m.role.as_str() {
            "user" => ("User", Color::Yellow),
            "assistant" => ("Assistant", Color::Cyan),
            other => (other, Color::Gray),
        };
        lines.push(Line::from(Span::styled(
            sanitize_for_display(&format!("── {label} ──")),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        lines.extend_wrapped(crate::compose_view::message_rows(
            &m.content,
            inner_w,
            app.markdown_preview,
        ));
        lines.push(Line::default());
    }
    let assistant_header = || {
        Line::from(Span::styled(
            "── Assistant ──",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
    };
    let render_text = |lines: &mut crate::wrap::Rows, text: &str| {
        lines.extend(crate::compose_view::text_lines(
            text,
            app.markdown_preview,
            false,
        ));
    };
    for (turn_index, t) in thread
        .map(|t| t.turns.as_slice())
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        if !unread_placed && mark.is_some_and(|k| k.before_turn(turn_index)) {
            unread_placed = true;
            marks.push((crate::app::RowKey::Unread, lines.len()));
            lines.push(unread_divider());
        }
        marks.push((crate::app::RowKey::Prompt(turn_index), lines.len()));
        let receipt_style = match t.receipt {
            crate::app::Receipt::Unknown => Style::default().fg(Color::Yellow),
            _ => dim,
        };
        lines.push(Line::from(vec![
            Span::styled(
                "── あなた (この入力欄から) ──",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {}", t.receipt.trail()), receipt_style),
        ]));
        lines.extend(
            sanitize_for_display(&t.prompt)
                .lines()
                .map(|l| Line::from(l.to_owned())),
        );
        lines.push(Line::default());
        if t.acp {
            let mut said = false;
            let answer = crate::compose_view::focus_answer_index(&t.cells);
            // r11-render: consecutive tool calls fold into one summary row.
            let runs = if app.compose.expand_tools || app.compose.focus_view {
                Vec::new()
            } else {
                crate::tool_runs::runs(&t.cells)
            };
            let mut run_row = 0;
            for (i, cell) in t.cells.iter().enumerate() {
                if let Some(run) = runs.iter().find(|r| r.contains(i)) {
                    if i == run.start {
                        run_row = lines.len();
                        let live = crate::tool_runs::run_is_live(t, run);
                        lines.extend(crate::tool_runs::run_rows(&t.cells, run, live, inner_w));
                    }
                    marks.push((crate::app::RowKey::Cell(turn_index, i), run_row));
                    continue;
                }
                if app.compose.focus_view {
                    match cell {
                        Cell::Tool(tc) => {
                            lines.extend(crate::compose_view::focus_tool_rows(tc, inner_w));
                            continue;
                        }
                        Cell::Text(_) if answer == Some(i) => {}
                        _ => continue,
                    }
                }
                if let Cell::Text(text) = cell {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if !said {
                        lines.push(assistant_header());
                        said = true;
                    }
                }
                let streaming = !t.done && i + 1 == t.cells.len();
                marks.push((crate::app::RowKey::Cell(turn_index, i), lines.len()));
                lines.extend_wrapped(crate::compose_view::cell_rows(
                    cell,
                    inner_w,
                    app.compose.expand_tools,
                    app.markdown_preview,
                    streaming,
                ));
            }
            // r11-render: a quiet gap earns a row after 2 s of silence.
            if let Some(row) = crate::tool_runs::quiet_gap_line(
                t,
                thread.is_some_and(|th| th.ask.is_some()),
                Instant::now(),
            ) {
                lines.push(row);
            }
            marks.push((crate::app::RowKey::Tail(turn_index), lines.len()));
            match (&t.error, t.stop.as_deref()) {
                (Some(e), _) => lines.push(Line::from(Span::styled(
                    format!("✗ {e}"),
                    Style::default().fg(Color::Red),
                ))),
                (None, Some("cancelled")) => {
                    lines.push(Line::from(Span::styled("■ 中断しました", dim)))
                }
                (None, Some(stop)) => {
                    if let Some(label) = crate::app::stop_reason_label(stop) {
                        lines.push(Line::from(Span::styled(
                            format!("⚠ {label} ({})", sanitize_for_display(stop)),
                            Style::default().fg(Color::Yellow),
                        )));
                    }
                }
                _ => {}
            }
            lines.extend(crate::chrome_view::trailer_line(t));
            if app.compose.expand_tools {
                lines.extend(
                    crate::app::turn_detail(t)
                        .into_iter()
                        .map(|row| Line::from(Span::styled(sanitize_for_display(&row), dim))),
                );
            }
            lines.push(Line::default());
            continue;
        }
        for (name, what, ok) in &t.tools {
            let (mark, color) = match ok {
                None => ("…", Color::Yellow),
                Some(true) => ("✓", Color::DarkGray),
                Some(false) => ("✗", Color::Red),
            };
            lines.push(Line::from(Span::styled(
                format!("{mark} {name}: {what}"),
                Style::default().fg(color),
            )));
        }
        if !t.reply.trim().is_empty() {
            lines.push(assistant_header());
            render_text(&mut lines, t.reply.trim_start());
        }
        match (&t.error, t.done) {
            (Some(e), _) => lines.push(Line::from(Span::styled(
                format!("✗ {e}"),
                Style::default().fg(Color::Red),
            ))),
            (None, false) => lines.push(Line::from(Span::styled(
                "… 応答中",
                Style::default().fg(Color::Yellow),
            ))),
            (None, true) => {}
        }
        lines.push(Line::default());
    }
    if base.is_empty() && thread.is_none_or(|t| t.turns.is_empty()) {
        marks.push((crate::app::RowKey::Empty, lines.len()));
        lines.push(Line::from(Span::styled(
            "最初のメッセージを入力して Enter",
            dim,
        )));
    }
    // Cells arrive already wrapped (and cached once finished); the rest is
    // wrapped here. Only the visible rows go to the widget.
    let inner_h = parts[0].height.saturating_sub(2) as usize;
    let total = lines.len();
    let max = total.saturating_sub(inner_h);
    // Anything that changes row counts without new content.
    let layout_sig = inner_w * 8
        + usize::from(app.compose.expand_tools)
        + 2 * usize::from(app.markdown_preview)
        + 4 * usize::from(app.compose.focus_view);
    let top = app
        .compose
        .note_rendered_marks(total, inner_h, layout_sig, marks);
    let back = max - top;
    let para = Paragraph::new(lines.window(top, inner_h));
    let scrolled_note = (back > 0).then(|| {
        let fresh = app.compose.new_rows();
        let text = if fresh > 0 {
            format!(" ↓ 新着 {fresh} 行 · End で最新 ")
        } else {
            format!(" ↓ ほか {back} 行 · End で最新 ")
        };
        Line::from(Span::styled(
            text,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .right_aligned()
    });
    let state = if running {
        " ● 応答中 "
    } else {
        " ○ 待機 "
    };
    // The session's own title event wins; before it, the listed row's title.
    let listed = match app.compose.target.as_ref() {
        Some(ComposeTarget::Owner(o)) => app
            .sessions
            .iter()
            .find(|r| r.owner_key() == *o)
            .map(|r| r.title.as_str()),
        _ => None,
    };
    let title = thread
        .and_then(|t| t.title.as_deref())
        .filter(|t| !t.trim().is_empty())
        .or(listed)
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
        .map(|t| format!("会話 · {}", sanitize_for_display(&t)))
        .unwrap_or_else(|| "会話".to_string());
    // The meter is the rightmost title so a narrow pane clips the others first.
    let mut block = pane_block(&title, false).title(Line::from(state).right_aligned());
    block = crate::look_view::box_block(app, block); // r12-look
    if app.compose.focus_view {
        block = block.title(Line::from(" 集中表示 (Ctrl-F) ").right_aligned());
    }
    if let Some(meter) = crate::compose_view::context_title(thread) {
        block = block.title(meter);
    }
    if let Some(model) = crate::compose_view::model_title(app) {
        block = block.title_bottom(model);
    }
    if let Some(note) = scrolled_note {
        block = block.title_bottom(note);
    }
    if let Some(note) = app.conn_rewind_note() {
        // r11-conn: 直して送る waits for the edit.
        block = block.title_bottom(Line::from(Span::styled(
            note,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }
    frame.render_widget(para.block(block), parts[0]);

    if status_h > 0 {
        frame.render_widget(Paragraph::new(status).wrap(Wrap { trim: false }), parts[1]);
    }

    if let Some((lines, title, cursor)) = modal {
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(pane_block(title, true)),
            parts[2],
        );
        if let Some((row, col)) = cursor {
            let y = parts[2].y + 1 + row as u16;
            if y + 1 < parts[2].bottom() {
                frame.set_cursor_position((
                    parts[2].x + 1 + (col as u16).min(parts[2].width.saturating_sub(3)),
                    y,
                ));
            }
        }
        return;
    }

    if app.compose.search.is_some() {
        draw_history_search(frame, parts[0], app);
    } else if let Some(popup) = app.compose_file_popup() {
        draw_file_popup(frame, parts[0], app, popup);
    } else if let Some(popup) = app.compose_popup() {
        draw_slash_popup(frame, parts[0], app, popup);
    }
    crate::compose_view::draw_model_picker(frame, parts[0], app);
    if app.compose.search.is_none()
        && app.compose_file_popup().is_none()
        && app.compose_popup().is_none()
    {
        crate::look_view::draw_welcome(frame, parts[0], app); // r12-look
    }

    let first = cursor_row
        .saturating_sub(input_h - 1)
        .min(rows.len() - input_h);
    let cursor_row = cursor_row - first;
    let shown: Vec<Line> = rows
        .into_iter()
        .skip(first)
        .take(input_h)
        .map(Line::from)
        .collect();
    let acp_running = thread.and_then(|t| t.running_acp()).is_some();
    let title = if acp_running {
        "Tab 予約 · Ctrl-S 割り込み · Ctrl-C 中断 · Esc 一覧へ".to_string()
    } else if running {
        "応答中… (終わってから送信) · Esc で一覧へ".to_string()
    } else {
        format!("Enter で送信 · {NEWLINE_KEYS} で改行 · Esc で一覧へ")
    };
    let title = crate::look_view::input_title(app).unwrap_or(title); // r12-look
    frame.render_widget(
        Paragraph::new(shown).block(crate::look_view::input_block(app, pane_block(&title, true))),
        parts[2],
    );
    if app.compose.search.is_some() {
        // Ctrl-R types into its popup, which placed the cursor already.
        return;
    }
    frame.set_cursor_position((
        parts[2].x + 1 + (cursor_col as u16).min(parts[2].width.saturating_sub(3)),
        parts[2].y + 1 + cursor_row as u16,
    ));
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

/// The list's `?` help: the same scrolling sheet as the box's, with the
/// list keys. Scrolls with ↑↓/j/k/PgUp/PgDn/Home/End (and the wheel).
fn draw_help_overlay(frame: &mut Frame, area: Rect, scroll: u16) {
    let Some((popup, lines)) = key_sheet_layout(area, crate::app::LIST_KEY_SHEET, None) else {
        return;
    };
    let max = help_max_scroll(area);
    let scroll = scroll.min(max);
    let title = if max == 0 {
        "キー一覧 (Esc / ? で閉じる)".to_string()
    } else {
        format!(
            "キー一覧 {} (↑↓ PgUp/PgDn で移動 · Esc / ? で閉じる)",
            scroll_arrows(scroll, max)
        )
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(pane_block(&title, true)),
        popup,
    );
}

/// Rows of the list help that do not fit in its popup over `area`.
pub fn help_max_scroll(area: Rect) -> u16 {
    key_sheet_layout(area, crate::app::LIST_KEY_SHEET, None).map_or(0, |(popup, lines)| {
        (lines.len() as u16).saturating_sub(popup.height.saturating_sub(2))
    })
}

fn scroll_arrows(scroll: u16, max: u16) -> &'static str {
    match (scroll > 0, scroll < max) {
        (true, true) => "↑↓",
        (true, false) => "↑",
        _ => "↓",
    }
}

fn draw_rename_modal(frame: &mut Frame, area: Rect, app: &App) {
    let popup = centered_rect(60, 20, area);
    frame.render_widget(Clear, popup);
    let inner_w = popup.width.saturating_sub(2) as usize;
    // Keep the edit end in view; the real cursor sits right after it.
    let value = crate::wrap::clip_start(
        &sanitize_for_display(&app.rename_input.as_str()),
        inner_w.saturating_sub(1),
    );
    frame.render_widget(
        Paragraph::new(format!(
            "新しいタイトル (Enter で保存 · Esc で取消):\n{value}"
        ))
        .block(Block::default().borders(Borders::ALL).title("名前を変える"))
        .alignment(Alignment::Left),
        popup,
    );
    if popup.height >= 4 {
        let row = Rect::new(popup.x + 1, popup.y + 2, popup.width.saturating_sub(2), 1);
        set_cursor_in(frame, row, value.width());
    }
}

fn attention_color(a: crate::app::Attention) -> Color {
    use crate::app::Attention;
    match a {
        Attention::Waiting => Color::Yellow,
        Attention::Failed => Color::Red,
        Attention::Unread => Color::Green,
        Attention::Running => Color::Cyan,
        Attention::Quiet => Color::LightRed, // r12-attn
    }
}

/// `[● 1 ? 2 ✓ 1 ✗ 1 · I] ` for the header: non-zero counts only, by glyph,
/// plus the jump key when there is somewhere to jump.
fn attention_summary(app: &App) -> String {
    use crate::app::Attention;
    let c = app.attention_counts();
    let parts: Vec<String> = [
        (Attention::Running, c.running),
        (Attention::Waiting, c.waiting),
        (Attention::Unread, c.unread),
        (Attention::Failed, c.failed),
        (Attention::Quiet, c.quiet), // r12-attn
    ]
    .iter()
    .filter(|(_, n)| *n > 0)
    .map(|(a, n)| format!("{} {n}", a.glyph()))
    .collect();
    if parts.is_empty() {
        return String::new();
    }
    let jump = if c.jumpable() > 0 { " · I" } else { "" };
    format!("[{}{jump}] ", parts.join(" "))
}

/// As many whole hints as fit in `width`, joined by ` · `; never a hint
/// clipped mid-word.
pub fn fit_hints(hints: &[&str], width: usize) -> String {
    let mut out = String::new();
    for h in hints {
        let candidate = if out.is_empty() {
            h.to_string()
        } else {
            format!("{out} · {h}")
        };
        if candidate.width() > width {
            break;
        }
        out = candidate;
    }
    out
}

/// The `?` sheet's popup over `area` and its rows already wrapped to the
/// popup's inner width (descriptions hang under their own column), so the
/// row count is exact for scrolling. `None` when the frame is too small.
pub fn compose_key_sheet_layout(area: Rect) -> Option<(Rect, Vec<Line<'static>>)> {
    key_sheet_layout(
        area,
        crate::app::COMPOSE_KEY_SHEET,
        Some(crate::app::ATTENTION_LEGEND),
    )
}

/// A centred key sheet over `area`: keys in one column, descriptions
/// wrapped and hanging under their own column, then an optional legend.
fn key_sheet_layout(
    area: Rect,
    sheet: &[(&str, &str)],
    legend: Option<&str>,
) -> Option<(Rect, Vec<Line<'static>>)> {
    // Wide enough that most rows stay on one line at 80 columns.
    let width = area.width.saturating_sub(2).min(76);
    if width < 10 || area.height < 3 {
        return None;
    }
    let inner = width.saturating_sub(2) as usize;
    let key_w = sheet.iter().map(|(k, _)| k.width()).max().unwrap_or(0);
    let desc_w = inner.saturating_sub(key_w + 2).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (k, what) in sheet {
        let rows = crate::wrap::wrap_line(&Line::from(what.to_string()), desc_w);
        for (i, row) in rows.into_iter().enumerate() {
            let key = if i == 0 {
                format!("{k}{}  ", " ".repeat(key_w - k.width()))
            } else {
                " ".repeat(key_w + 2)
            };
            let mut spans = vec![Span::styled(key, Style::default().fg(Color::Cyan))];
            spans.extend(row.spans);
            lines.push(Line::from(spans));
        }
    }
    if let Some(legend) = legend {
        lines.push(Line::default());
        lines.extend(crate::wrap::wrap_line(
            &Line::from(legend.to_string()),
            inner,
        ));
    }
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    Some((popup, lines))
}

/// Rows of the `?` sheet that do not fit in its popup over `area`.
pub fn compose_key_sheet_max_scroll(area: Rect) -> u16 {
    compose_key_sheet_layout(area).map_or(0, |(popup, lines)| {
        (lines.len() as u16).saturating_sub(popup.height.saturating_sub(2))
    })
}

fn draw_compose_key_sheet(frame: &mut Frame, area: Rect, scroll: u16) {
    let Some((popup, lines)) = compose_key_sheet_layout(area) else {
        return;
    };
    let max = compose_key_sheet_max_scroll(area);
    let scroll = scroll.min(max);
    let title = if max == 0 {
        "キー一覧 (何かキーで閉じる)".to_string()
    } else {
        let arrows = scroll_arrows(scroll, max);
        format!("キー一覧 {arrows} (↑↓ PgUp/PgDn で移動 · 他のキーで閉じる)")
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(pane_block(&title, true)),
        popup,
    );
}
