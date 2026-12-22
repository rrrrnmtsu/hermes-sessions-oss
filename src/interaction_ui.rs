//! Pure, native rendering for the interaction modes. No bridge or clipboard IO.

use crate::app::{App, Focus, Mode, QuickFilter, StatusMessage};
use crate::model::{OwnerKey, Scope};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use unicode_width::UnicodeWidthStr;

/// Render only the new modal modes. Help/Rename remain the main UI's concern;
/// preview-find deliberately leaves the transcript unobscured.
pub fn draw_overlays(frame: &mut Frame, app: &App) {
    match app.mode {
        Mode::QuickSwitch => draw_quick_switcher(frame, app),
        Mode::CopyPicker => draw_copy_picker(frame, app),
        Mode::Worksets => draw_worksets_picker(frame, app),
        Mode::WorksetEdit => draw_workset_editor(frame, app),
        _ => {}
    }
}

/// Override only modes whose controls differ from the main UI footer. In
/// particular, find lives here instead of covering the preview with a modal.
pub fn draw_footer_override(frame: &mut Frame, area: Rect, app: &App) {
    let line = match app.mode {
        Mode::Normal if app.focus == Focus::Preview && !app.preview_query.is_empty() => {
            find_footer(app, area.width, false)
        }
        Mode::PreviewFind => find_footer(app, area.width, true),
        Mode::QuickSwitch => Line::from("Type fuzzy query · Tab filter · Enter open · Esc cancel"),
        Mode::CopyPicker => Line::from("↑/↓ select · Enter copy · Esc cancel"),
        Mode::Worksets => Line::from("↑/↓ select · n new · e edit · Enter apply · Esc cancel"),
        Mode::WorksetEdit => Line::from("Tab name/scopes · Space toggle · Enter save · Esc cancel"),
        _ => return,
    };
    // While typing a find query the real cursor follows it (IME).
    let cursor = (app.mode == Mode::PreviewFind).then(|| {
        line.spans
            .iter()
            .take(2)
            .map(|span| span.content.width())
            .sum::<usize>()
    });
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().fg(Color::Cyan)),
        area,
    );
    if let Some(col) = cursor {
        crate::ui::set_cursor_in(frame, area, col);
    }
}

fn find_footer(app: &App, width: u16, editing: bool) -> Line<'static> {
    let count = app.preview_hit_rows.len();
    let current = if count == 0 {
        0
    } else {
        app.preview_hit_index.min(count - 1) + 1
    };
    let actions = if editing {
        "Enter done  Esc cancel"
    } else {
        "n/N hits · c copy · Esc clear · v close"
    };
    let suffix = format!("  {current}/{count} matches  {actions}");
    let query_width = (width as usize).saturating_sub(6 + suffix.width());
    Line::from(vec![
        Span::raw("Find: "),
        Span::styled(
            input_tail(&app.preview_query, query_width),
            Style::default().fg(Color::White),
        ),
        Span::raw(suffix),
    ])
}

fn draw_quick_switcher(frame: &mut Frame, app: &App) {
    let inner = modal(frame, "Quick Switcher");
    let entries = app.quick_entries();
    let mut info = format!("{} results", entries.len());
    if app.quick_loading {
        info.push_str(" · Loading…");
    }
    if app.quick_has_more {
        info.push_str(" · Incomplete — Ctrl+L more");
    }
    let filters = [
        (QuickFilter::All, "All"),
        (QuickFilter::Recent, "Recent"),
        (QuickFilter::Pinned, "Pinned"),
    ]
    .into_iter()
    .map(|(filter, name)| {
        if app.quick_filter == filter {
            format!("[{name}]")
        } else {
            name.to_owned()
        }
    })
    .collect::<Vec<_>>()
    .join("  ");
    let query_line = format!(
        "Fuzzy query: {}",
        input_tail(&app.quick_query, inner.width.saturating_sub(14) as usize)
    );
    let query_col = query_line.width();
    let heading = vec![
        Line::from(query_line),
        Line::from(format!("Tab filter: {filters}")),
        Line::styled(info, Style::default().fg(Color::Yellow)),
    ];
    let parts = modal_parts(
        frame,
        inner,
        heading,
        app,
        "↑/↓ select · Enter open · Esc cancel",
    );
    crate::ui::set_cursor_in(frame, inner, query_col);
    let items = entries
        .iter()
        .map(|entry| {
            let flags = match (entry.pinned, entry.recent) {
                (true, true) => "[P] [R] ",
                (true, false) => "[P] ",
                (false, true) => "[R] ",
                _ => "",
            };
            let title = label(&entry.title);
            let title = if title.trim().is_empty() {
                "(untitled)"
            } else {
                &title
            };
            ListItem::new(vec![
                Line::from(format!("{flags}{title}")),
                Line::styled(
                    owner_label(&entry.owner, parts.width.saturating_sub(2) as usize),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
        })
        .collect();
    selectable_list(
        frame,
        parts,
        items,
        app.quick_selected,
        true,
        "No matching sessions",
    );
}

fn draw_copy_picker(frame: &mut Frame, app: &App) {
    let inner = modal(frame, "Copy message / code");
    let list = modal_parts(
        frame,
        inner,
        vec![Line::from("Choose a message or code block (labels only).")],
        app,
        "↑/↓ select · Enter copy · Esc cancel",
    );
    // CopyItem.text is intentionally not read, formatted, logged, or cloned.
    let items = app
        .copy_items
        .iter()
        .map(|item| ListItem::new(label(&item.label)))
        .collect();
    selectable_list(
        frame,
        list,
        items,
        app.copy_selected,
        true,
        "No message or code entries in this preview",
    );
}

fn draw_worksets_picker(frame: &mut Frame, app: &App) {
    let inner = modal(frame, "Worksets");
    let list = modal_parts(
        frame,
        inner,
        vec![Line::from("Choose source/profile scope; Enter applies it.")],
        app,
        "↑/↓ select · n new · e edit · Enter apply · Esc cancel",
    );
    // The displayed order is exactly the parent's zero-based workset vector;
    // never inject a synthetic row that would shift Enter/e onto another set.
    let items = app
        .worksets
        .iter()
        .map(|workset| {
            let active = if app.active_workset.as_deref() == Some(workset.name.as_str()) {
                " [active]"
            } else {
                ""
            };
            let suffix = format!(" ({} scopes){active}", workset.members.len());
            let name_width = (list.width as usize).saturating_sub(2 + suffix.width());
            ListItem::new(format!(
                "{}{suffix}",
                clip_start(&label(&workset.name), name_width)
            ))
        })
        .collect();
    selectable_list(
        frame,
        list,
        items,
        app.workset_cursor,
        true,
        "No saved worksets; n creates one",
    );
}

fn draw_workset_editor(frame: &mut Frame, app: &App) {
    let title = if app.workset_edit_original.is_some() {
        "Edit workset"
    } else {
        "New workset"
    };
    let inner = modal(frame, title);
    let name_marker = if app.workset_edit_name_focus {
        ">"
    } else {
        " "
    };
    let scope_marker = if app.workset_edit_name_focus {
        " "
    } else {
        ">"
    };
    let name_line = format!(
        "{name_marker} Name: {}",
        input_tail(
            &app.workset_edit_name,
            inner.width.saturating_sub(10) as usize
        )
    );
    let name_col = name_line.width();
    let heading = vec![
        Line::styled(
            name_line,
            if app.workset_edit_name_focus {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
        ),
        Line::from(format!(
            "{scope_marker} Sources / profiles (Tab switches fields):"
        )),
    ];
    let list = modal_parts(
        frame,
        inner,
        heading,
        app,
        "Tab name/scopes · Space toggle · Enter save · Esc cancel",
    );
    if app.workset_edit_name_focus {
        crate::ui::set_cursor_in(frame, inner, name_col);
    }
    let scopes = app.workset_editor_scopes();
    let items = scopes
        .iter()
        .map(|scope| {
            let checked = app.workset_edit_members.iter().any(|member| match scope {
                Scope::Source(id) => member.connection_id == *id && member.profile.is_none(),
                Scope::Profile(id, profile) => {
                    member.connection_id == *id && member.profile.as_ref() == Some(profile)
                }
                Scope::All | Scope::Project(..) | Scope::ProjectSub(..) | Scope::Merged(_) => false,
            });
            let checkbox = if checked { "[x]" } else { "[ ]" };
            let scope_label = match scope {
                Scope::Source(id) => {
                    let suffix = " (all profiles)";
                    let width = (list.width as usize).saturating_sub(6 + suffix.width());
                    format!("{}{suffix}", clip_start(&label(id), width))
                }
                Scope::Profile(id, profile) => {
                    let width = list.width.saturating_sub(6) as usize;
                    let connection = clip_start(&label(id), width.saturating_sub(3) / 2);
                    let profile = clip_start(
                        &label(profile),
                        width.saturating_sub(3 + connection.width()),
                    );
                    format!("{connection} / {profile}")
                }
                Scope::All | Scope::Project(..) | Scope::ProjectSub(..) | Scope::Merged(_) => {
                    "All sources".to_owned()
                }
            };
            ListItem::new(format!("{checkbox} {scope_label}"))
        })
        .collect();
    selectable_list(
        frame,
        list,
        items,
        app.workset_edit_cursor,
        !app.workset_edit_name_focus,
        "No source/profile scopes available",
    );
}

fn modal(frame: &mut Frame, title: &'static str) -> Rect {
    let area = frame.area();
    let width = area
        .width
        .saturating_sub(if area.width >= 6 { 4 } else { 0 })
        .min(76);
    let height = area
        .height
        .saturating_sub(if area.height >= 6 { 2 } else { 0 })
        .min(22);
    let popup = Rect::new(
        area.x.saturating_add(area.width.saturating_sub(width) / 2),
        area.y
            .saturating_add(area.height.saturating_sub(height) / 2),
        width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    inner
}

/// Reserve the controls independently of the list so a long result collection
/// cannot scroll hints or validation errors out of view.
fn modal_parts(
    frame: &mut Frame,
    inner: Rect,
    heading: Vec<Line<'static>>,
    app: &App,
    hint: &'static str,
) -> Rect {
    let mut bottom = Vec::new();
    match &app.status {
        StatusMessage::Error(message) => bottom.push(Line::styled(
            format!("✗ {}", label(message)),
            Style::default().fg(Color::Red),
        )),
        StatusMessage::Info(message) => bottom.push(Line::styled(
            format!("ℹ {}", label(message)),
            Style::default().fg(Color::Cyan),
        )),
        StatusMessage::None => {}
    }
    bottom.push(Line::styled(hint, Style::default().fg(Color::Cyan)));
    let parts = Layout::vertical([
        Constraint::Length(heading.len() as u16),
        Constraint::Min(0),
        Constraint::Length(bottom.len() as u16),
    ])
    .split(inner);
    frame.render_widget(Paragraph::new(heading), parts[0]);
    frame.render_widget(Paragraph::new(bottom), parts[2]);
    parts[1]
}

fn selectable_list(
    frame: &mut Frame,
    area: Rect,
    items: Vec<ListItem<'static>>,
    selected: usize,
    focused: bool,
    empty: &'static str,
) {
    if items.is_empty() {
        frame.render_widget(Paragraph::new(empty), area);
        return;
    }
    let mut state = ListState::default();
    state.select((selected < items.len()).then_some(selected));
    let widget = List::new(items)
        .highlight_symbol(if focused { "> " } else { "  " })
        .highlight_style(if focused {
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        });
    // Pass the whole collection, without pre-slicing or adjusting its selected
    // index. ListState alone owns scrolling, including two-line quick results.
    frame.render_stateful_widget(widget, area, &mut state);
}

fn owner_label(owner: &OwnerKey, width: usize) -> String {
    let connection = clip_start(&label(&owner.connection_id), width.saturating_sub(6) / 3);
    let profile = clip_start(&label(&owner.profile), width.saturating_sub(6) / 3);
    let id_width = width.saturating_sub(connection.width() + profile.width() + 6);
    let id = clip_start(&label(&owner.id), id_width);
    format!("{connection} / {profile} / {id}")
}

fn clip_start(input: &str, width: usize) -> String {
    crate::wrap::clip_end(input, width)
}

/// Keep the edit end visible, measuring terminal cells (per grapheme
/// cluster, as ratatui paints) rather than bytes or chars.
fn input_tail(input: &str, width: usize) -> String {
    crate::wrap::clip_start(&label(input), width)
}

fn label(input: &str) -> String {
    crate::sanitize::sanitize_for_display(input)
        .chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_labels_strip_terminal_controls_and_stay_on_one_row() {
        let raw = "host\u{1b}]52;c;SECRET\u{07}\nprofile\t\u{1b}[2Jtitle\u{202e}end";
        assert_eq!(label(raw), "host profile titleend");
    }
}
