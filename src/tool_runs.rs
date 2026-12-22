//! Round 11 (Hermes Desktop parity): tool runs and status pacing.
//!
//! Consecutive tool calls in an ACP turn collapse into one quiet summary row
//! (`• ファイルを3件読み取り · コマンドを5回実行 (12s)`), in the present tense
//! for the newest call's category while the run is live, with a one-line
//! ticker naming that call. Edits (and anything carrying a diff or waiting on
//! an approval) are never folded in: they keep their own cell. Ctrl-O shows
//! every call again. Behaviour reimplemented from Hermes Desktop's tool-run
//! summary and turn-activity rules; no copied code.
use crate::app::{Cell, ToolCell, Turn};
use crate::sanitize::sanitize_for_display;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

/// A running tool's name reaches the status line only after this long, so
/// a run of quick calls does not strobe names.
pub const TOOL_NAME_DELAY: Duration = Duration::from_millis(200);
/// Silence before an unnamed wait earns a row of its own: long enough that
/// the pause between two calls stays silent.
pub const QUIET_GAP: Duration = Duration::from_secs(2);

/// A run of at least two foldable tool calls, as cell indices (`start` and
/// `end` inclusive; thoughts and blank text inside it are hidden with it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub tools: Vec<usize>,
}

impl Run {
    pub fn contains(&self, i: usize) -> bool {
        (self.start..=self.end).contains(&i)
    }
}

/// A tool call that may be folded: not an edit, no diff, no approval pending.
fn foldable(tc: &ToolCell) -> bool {
    tc.kind != "edit" && tc.diffs.is_empty() && !(tc.asked && tc.ok.is_none())
}

/// Cells a run passes over without ending.
fn absorbed(cell: &Cell) -> bool {
    match cell {
        Cell::Thought(_) => true,
        Cell::Text(t) => t.trim().is_empty(),
        _ => false,
    }
}

/// Every run of two or more foldable calls, in order.
pub fn runs(cells: &[Cell]) -> Vec<Run> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < cells.len() {
        let Cell::Tool(tc) = &cells[i] else {
            i += 1;
            continue;
        };
        if !foldable(tc) {
            i += 1;
            continue;
        }
        let mut tools = vec![i];
        let mut k = i + 1;
        while k < cells.len() {
            match &cells[k] {
                Cell::Tool(tc) if foldable(tc) => tools.push(k),
                c if absorbed(c) => {}
                _ => break,
            }
            k += 1;
        }
        let end = *tools.last().unwrap_or(&i);
        if tools.len() >= 2 {
            out.push(Run {
                start: i,
                end,
                tools,
            });
        }
        i = end + 1;
    }
    out
}

/// Whether `run` is still happening: the turn runs and nothing but
/// thoughts or blank text came after it. A call left without a result by
/// an ended turn reads as finished.
pub fn run_is_live(turn: &Turn, run: &Run) -> bool {
    !turn.done && turn.cells[run.end + 1..].iter().all(absorbed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Read,
    Execute,
    Search,
    Fetch,
    Other,
}

fn category(kind: &str) -> Category {
    match kind {
        "read" => Category::Read,
        "execute" => Category::Execute,
        "search" => Category::Search,
        "fetch" => Category::Fetch,
        _ => Category::Other,
    }
}

fn clause(cat: Category, n: usize, present: bool) -> String {
    let ing = if present { "中" } else { "" };
    match cat {
        Category::Read => format!("ファイルを{n}件読み取り{ing}"),
        Category::Execute => format!("コマンドを{n}回実行{ing}"),
        Category::Search => format!("{n}回検索{ing}"),
        Category::Fetch => format!("{n}件取得{ing}"),
        Category::Other => format!("ツールを{n}回使用{ing}"),
    }
}

/// The summary text without glyph, failures or duration.
pub fn summary_text(cells: &[Cell], run: &Run, live: bool) -> String {
    let tools: Vec<&ToolCell> = run
        .tools
        .iter()
        .filter_map(|&i| match &cells[i] {
            Cell::Tool(tc) => Some(tc),
            _ => None,
        })
        .collect();
    let mut order: Vec<(Category, usize)> = Vec::new();
    for tc in &tools {
        let cat = category(&tc.kind);
        match order.iter_mut().find(|(c, _)| *c == cat) {
            Some((_, n)) => *n += 1,
            None => order.push((cat, 1)),
        }
    }
    let newest = tools.last().map(|tc| category(&tc.kind));
    order
        .iter()
        .map(|&(cat, n)| clause(cat, n, live && Some(cat) == newest))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// The run's rows wrapped to `width` (0: unwrapped): the summary, and
/// while live a one-line ticker for the newest call.
pub fn run_rows(cells: &[Cell], run: &Run, live: bool, width: usize) -> Vec<Line<'static>> {
    let tools: Vec<&ToolCell> = run
        .tools
        .iter()
        .filter_map(|&i| match &cells[i] {
            Cell::Tool(tc) => Some(tc),
            _ => None,
        })
        .collect();
    let Some(first) = tools.first() else {
        return Vec::new();
    };
    let failed = tools.iter().filter(|tc| tc.ok == Some(false)).count();
    // Same glyphs as hsm: `•` live, `✓` done, `✗` once any call failed.
    let (glyph, color) = match (live, failed > 0) {
        (true, _) => ("• ", crate::compose_view::pulse_color(Some(first.started))),
        (false, true) => ("✗ ", Color::Red),
        (false, false) => ("✓ ", Color::Green),
    };
    let mut spans = vec![
        Span::styled(glyph, Style::default().fg(color)),
        Span::styled(sanitize_for_display(&summary_text(cells, run, live)), dim()),
    ];
    if failed > 0 {
        spans.push(Span::styled(
            format!(" · 失敗 {failed}"),
            Style::default().fg(Color::Red),
        ));
    }
    if live {
        spans.push(Span::styled(" …", dim()));
    } else {
        let end = tools
            .iter()
            .map(|tc| tc.started + tc.took.unwrap_or_default())
            .max()
            .unwrap_or(first.started);
        let took = end.saturating_duration_since(first.started);
        spans.push(Span::styled(
            format!(" ({})", crate::app::format_elapsed(took)),
            dim(),
        ));
    }
    spans.push(Span::styled("  Ctrl-O で内訳", dim()));
    let summary = Line::from(spans);
    let mut lines = if width == 0 {
        vec![summary]
    } else {
        crate::wrap::wrap_line(&summary, width)
    };
    if live && let Some(newest) = tools.last() {
        let (running, finished) = crate::compose_view::kind_verbs(&newest.kind);
        let verb = if newest.ok.is_none() {
            running
        } else {
            finished
        };
        let title = sanitize_for_display(&newest.title);
        let title = title.lines().next().unwrap_or_default();
        let text = format!("  └ {verb} {title}");
        let text = if width == 0 {
            text
        } else {
            crate::wrap::clip_end(&text, width)
        };
        lines.push(Line::from(Span::styled(text, dim())));
    }
    lines
}

/// The running tool's name for the status line, once it has run for
/// [`TOOL_NAME_DELAY`].
pub fn status_tool(turn: &Turn, now: Instant) -> Option<&str> {
    let since = turn.running_tool_since()?;
    (now.saturating_duration_since(since) >= TOOL_NAME_DELAY)
        .then(|| turn.running_tool())
        .flatten()
}

/// `… 応答を待っています 3s` at the transcript tail: the turn runs, no
/// question waits, no tool carries its own timer, and nothing arrived for
/// [`QUIET_GAP`]. Timed from the last event.
pub fn quiet_gap_line(turn: &Turn, asking: bool, now: Instant) -> Option<Line<'static>> {
    if turn.done || !turn.acp || asking || turn.running_tool().is_some() {
        return None;
    }
    let quiet = now.saturating_duration_since(turn.last_event.or(turn.started)?);
    (quiet >= QUIET_GAP).then(|| {
        Line::from(Span::styled(
            format!("… 応答を待っています {}", crate::app::format_elapsed(quiet)),
            dim(),
        ))
    })
}
