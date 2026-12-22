//! Rendering for the input box's cells and overlays (UX round 3): tool cells
//! with kind verbs and folded diffs, thought cells, line-gated streaming
//! markdown, the approval modal, the context meter, the model picker and the
//! Ctrl-T transcript pager. Pure functions of app state.
use crate::app::{
    App, AskState, Cell, FileDiff, PagerEntry, ThoughtCell, ToolCell, TurnThread, pager_entries,
};
use crate::sanitize::sanitize_for_display;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

/// Rows a diff shows while folded.
const DIFF_FOLDED_ROWS: usize = 6;
/// Rows a diff shows inside the approval modal.
const DIFF_MODAL_ROWS: usize = 12;
/// Above this many cells the line diff falls back to "all removed, all added".
const LCS_MAX_CELLS: usize = 250_000;

pub const APPROVAL_FIXED_LINE: &str = "常に許可はここでは出せん (Hermes の TUI タブで)";

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// Colour of a pulsing bullet: it cycles while something runs.
pub fn pulse_color(since: Option<std::time::Instant>) -> Color {
    crate::activity::pulse(since.map(|s| s.elapsed()).unwrap_or_default())
}

/// (while running, once done) verbs for an ACP tool kind.
pub fn kind_verbs(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "read" => ("読み込み中", "読んだ"),
        "search" => ("検索中", "検索"),
        "edit" => ("編集中", "編集"),
        "delete" => ("削除中", "削除"),
        "move" => ("移動中", "移動"),
        "fetch" => ("取得中", "取得"),
        _ => ("実行中", "実行"),
    }
}

/// Japanese label for a tool kind in the approval modal.
fn kind_label(kind: &str) -> &str {
    match kind {
        "execute" => "実行",
        "read" => "読み込み",
        "search" => "検索",
        "edit" => "編集",
        "delete" => "削除",
        "move" => "移動",
        "fetch" => "取得",
        other => other,
    }
}

/// `terminal result` style first line of a tool output: its name again.
fn is_result_header(line: &str) -> bool {
    line.strip_suffix(" result")
        .is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace))
}

/// One diff as marked rows: `(' ' | '-' | '+', text)`, changed region only
/// (common leading/trailing lines are dropped).
pub fn diff_rows(d: &FileDiff) -> Vec<(char, String)> {
    diff_rows_numbered(d)
        .into_iter()
        .map(|(mark, _, text)| (mark, text))
        .collect()
}

/// [`diff_rows`] with each row's line number: the old file's for `-`, the
/// new file's for `+` and context rows.
pub fn diff_rows_numbered(d: &FileDiff) -> Vec<(char, usize, String)> {
    let old: Vec<&str> = d
        .old
        .as_deref()
        .map(|o| o.lines().collect())
        .unwrap_or_default();
    let new: Vec<&str> = d.new.lines().collect();
    let pre = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let max_suf = old.len().min(new.len()) - pre;
    let suf = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suf)
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[pre..old.len() - suf], &new[pre..new.len() - suf]);
    let mut rows = Vec::new();
    if a.len().saturating_mul(b.len()) > LCS_MAX_CELLS {
        rows.extend(
            a.iter()
                .enumerate()
                .map(|(k, l)| ('-', pre + k + 1, l.to_string())),
        );
        rows.extend(
            b.iter()
                .enumerate()
                .map(|(k, l)| ('+', pre + k + 1, l.to_string())),
        );
        return rows;
    }
    // lcs[i][j] = LCS length of a[i..], b[j..].
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            rows.push((' ', pre + j + 1, a[i].to_string()));
            i += 1;
            j += 1;
        } else if j < b.len() && (i == a.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            rows.push(('+', pre + j + 1, b[j].to_string()));
            j += 1;
        } else {
            rows.push(('-', pre + i + 1, a[i].to_string()));
            i += 1;
        }
    }
    rows
}

/// Lines added and removed across `diffs` (`+12 −3`).
pub fn diffstat(diffs: &[FileDiff]) -> (usize, usize) {
    diffs
        .iter()
        .flat_map(diff_rows)
        .fold((0, 0), |(a, d), (m, _)| match m {
            '+' => (a + 1, d),
            '-' => (a, d + 1),
            _ => (a, d),
        })
}

/// How many colours the terminal shows, for the diff background tints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Ansi256,
    Ansi16,
}

impl ColorDepth {
    /// From `COLORTERM` and `TERM`.
    pub fn from_env(colorterm: Option<&str>, term: Option<&str>) -> Self {
        let ct = colorterm.unwrap_or_default().to_ascii_lowercase();
        let term = term.unwrap_or_default().to_ascii_lowercase();
        if ct == "truecolor" || ct == "24bit" || term.contains("direct") {
            Self::TrueColor
        } else if term.contains("256") {
            Self::Ansi256
        } else {
            Self::Ansi16
        }
    }

    /// This process's terminal, read once.
    pub fn detect() -> Self {
        static DEPTH: std::sync::OnceLock<ColorDepth> = std::sync::OnceLock::new();
        *DEPTH.get_or_init(|| {
            Self::from_env(
                std::env::var("COLORTERM").ok().as_deref(),
                std::env::var("TERM").ok().as_deref(),
            )
        })
    }
}

const ADD_TINT: (u8, u8, u8) = (0x21, 0x29, 0x22);
const DEL_TINT: (u8, u8, u8) = (0x3c, 0x17, 0x0f);

/// Nearest chromatic xterm-256 cube colour to a tint. Greys (and black)
/// are skipped: the two dark tints would both land on the same grey and the
/// add/delete distinction would vanish.
fn nearest_256((r, g, b): (u8, u8, u8)) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let dist = |(x, y, z): (u8, u8, u8)| {
        let d = |p: u8, q: u8| (p as i32 - q as i32).pow(2);
        d(x, r) + d(y, g) + d(z, b)
    };
    (0..216u16)
        .map(|i| (i / 36, i / 6 % 6, i % 6))
        .filter(|(ri, gi, bi)| !(ri == gi && gi == bi))
        .min_by_key(|&(ri, gi, bi)| {
            dist((
                LEVELS[ri as usize],
                LEVELS[gi as usize],
                LEVELS[bi as usize],
            ))
        })
        .map_or(16, |(ri, gi, bi)| (16 + 36 * ri + 6 * gi + bi) as u8)
}

/// (added, deleted) row backgrounds: dark tints, quantized to the palette;
/// none on 16 colours, where the red/green text and the `+`/`-` gutter
/// carry it.
pub fn diff_tints(depth: ColorDepth) -> (Option<Color>, Option<Color>) {
    match depth {
        ColorDepth::TrueColor => {
            let rgb = |(r, g, b): (u8, u8, u8)| Some(Color::Rgb(r, g, b));
            (rgb(ADD_TINT), rgb(DEL_TINT))
        }
        ColorDepth::Ansi256 => (
            Some(Color::Indexed(nearest_256(ADD_TINT))),
            Some(Color::Indexed(nearest_256(DEL_TINT))),
        ),
        ColorDepth::Ansi16 => (None, None),
    }
}

/// Diffs as numbered red/green rows on tinted backgrounds, folded to
/// `max_rows` per diff unless `expand`. With a `width` (0: unwrapped), long
/// rows wrap and every wrapped row repeats the `+`/`-` gutter (the number
/// only on the first), so a wrapped addition never reads as context.
pub fn diff_lines(
    diffs: &[FileDiff],
    expand: bool,
    max_rows: usize,
    indent: &str,
    show_path: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let (add_bg, del_bg) = diff_tints(ColorDepth::detect());
    let mut lines = Vec::new();
    for d in diffs {
        if show_path || diffs.len() > 1 {
            lines.push(Line::from(Span::styled(
                format!("{indent}{}", sanitize_for_display(&d.path)),
                dim().add_modifier(Modifier::BOLD),
            )));
        }
        let rows = diff_rows_numbered(d);
        let shown = if expand {
            rows.len()
        } else {
            rows.len().min(max_rows)
        };
        let num_w = rows[..shown]
            .iter()
            .map(|(_, n, _)| n.to_string().len())
            .max()
            .unwrap_or(1);
        let gutter_w = indent.len() + num_w + 1;
        for (mark, num, text) in &rows[..shown] {
            let (fg, bg) = match mark {
                '-' => (Some(Color::Red), del_bg),
                '+' => (Some(Color::Green), add_bg),
                _ => (None, None),
            };
            let mut style = fg.map_or_else(dim, |c| Style::default().fg(c));
            if let Some(bg) = bg {
                style = style.bg(bg);
            }
            let text = sanitize_for_display(text);
            let body_w = width.saturating_sub(gutter_w + 2);
            let pieces: Vec<String> = if width == 0 || body_w == 0 {
                vec![text]
            } else {
                crate::wrap::wrap_line(&Line::from(text), body_w)
                    .iter()
                    .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                    .collect()
            };
            for (k, piece) in pieces.into_iter().enumerate() {
                let number = if k == 0 {
                    format!("{num:>num_w$}")
                } else {
                    " ".repeat(num_w)
                };
                lines.push(Line::from(vec![
                    Span::raw(indent.to_string()),
                    Span::styled(format!("{number} "), dim()),
                    Span::styled(format!("{mark} {piece}"), style),
                ]));
            }
        }
        if shown < rows.len() {
            lines.push(Line::from(Span::styled(
                format!("{indent}… +{} 行 (Ctrl-O で全部)", rows.len() - shown),
                dim(),
            )));
        }
        if d.truncated {
            lines.push(Line::from(Span::styled(
                format!("{indent}(差分が大きいため途中まで)"),
                dim(),
            )));
        }
    }
    lines
}

/// A tool call as a cell: `• 実行中 <title>` while it runs, then
/// `• 実行 <title> (0.4s)` with its output dim and collapsed. Edits show
/// `• 編集 <path>` and their diff instead of the output text.
pub fn tool_cell_lines(tc: &ToolCell, expand: bool) -> Vec<Line<'static>> {
    tool_cell_lines_at(tc, expand, 0)
}

/// [`tool_cell_lines`] with diffs wrapped to `width` (0: unwrapped).
pub fn tool_cell_lines_at(tc: &ToolCell, expand: bool, width: usize) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let (running, finished) = kind_verbs(&tc.kind);
    let label = if tc.kind == "edit" && !tc.paths.is_empty() {
        tc.paths.join(", ")
    } else {
        tc.title.clone()
    };
    let mut lines = vec![match tc.ok {
        None => Line::from(vec![
            Span::styled("• ", Style::default().fg(pulse_color(Some(tc.started)))),
            Span::styled(format!("{running} "), bold),
            Span::raw(label),
        ]),
        Some(ok) => Line::from(vec![
            Span::styled(
                if ok { "• " } else { "✗ " },
                Style::default().fg(if ok { Color::Green } else { Color::Red }),
            ),
            Span::styled(format!("{finished} "), bold),
            Span::raw(format!(
                "{label} ({:.1}s)",
                tc.took.unwrap_or_default().as_secs_f64()
            )),
        ]),
    }];
    if !tc.diffs.is_empty() {
        lines.extend(diff_lines(
            &tc.diffs,
            expand,
            DIFF_FOLDED_ROWS,
            "    ",
            false,
            width,
        ));
        return lines;
    }
    let mut out: Vec<&str> = tc.output.lines().collect();
    if out.first().is_some_and(|l| is_result_header(l)) {
        out.remove(0);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let shown: Vec<String> = if expand || out.len() <= 4 {
        out.iter().map(|l| l.to_string()).collect()
    } else {
        let mut v: Vec<String> = out[..2].iter().map(|l| l.to_string()).collect();
        v.push(format!("… +{} 行", out.len() - 4));
        v.extend(out[out.len() - 2..].iter().map(|l| l.to_string()));
        v
    };
    for (i, l) in shown.into_iter().enumerate() {
        let prefix = if i == 0 { "  └ " } else { "    " };
        lines.push(Line::from(Span::styled(format!("{prefix}{l}"), dim())));
    }
    lines
}

/// A thought: `• 考えた時間 8s` dim and collapsed; expanded, its text.
pub fn thought_lines(th: &ThoughtCell, expand: bool) -> Vec<Line<'static>> {
    let header = match th.took {
        Some(took) => format!("• 考えた時間 {}", crate::app::format_elapsed(took)),
        None => format!(
            "• 考え中… ({})",
            crate::app::format_elapsed(th.started.elapsed())
        ),
    };
    let mut lines = vec![Line::from(Span::styled(header, dim()))];
    if expand {
        lines.extend(
            th.text
                .trim_matches('\n')
                .lines()
                .map(|l| Line::from(Span::styled(format!("  │ {l}"), dim()))),
        );
    }
    lines
}

/// Reply text. While it streams, markdown applies only up to the last
/// newline and the unfinished tail stays plain, so a half-typed `**` never
/// flickers between styles.
pub fn text_lines(text: &str, markdown: bool, streaming: bool) -> Vec<Line<'static>> {
    let plain = |t: &str| -> Vec<Line<'static>> {
        sanitize_for_display(t)
            .lines()
            .map(|l| Line::from(l.to_owned()))
            .collect()
    };
    if !markdown {
        return plain(text);
    }
    if !streaming {
        return crate::markdown::render(text);
    }
    match text.rfind('\n') {
        None => plain(text),
        Some(idx) => {
            let mut lines = crate::markdown::render(&text[..idx]);
            lines.extend(plain(&text[idx + 1..]));
            lines
        }
    }
}

/// The lines of one cell.
pub fn cell_lines(
    cell: &Cell,
    expand: bool,
    markdown: bool,
    streaming: bool,
) -> Vec<Line<'static>> {
    match cell {
        Cell::Text(text) => text_lines(text.trim_start_matches('\n'), markdown, streaming),
        Cell::Tool(tc) => tool_cell_lines(tc, expand),
        Cell::Thought(th) => thought_lines(th, expand),
        Cell::Steer(ack) => vec![crate::ui::steer_line(ack)],
    }
}

/// Content fingerprint of a cell that will not change any more; `None`
/// while it runs or streams (those are drawn fresh every frame).
fn finished_fingerprint(cell: &Cell, streaming: bool) -> Option<u64> {
    use crate::render_cache::fingerprint;
    match cell {
        Cell::Text(text) => (!streaming).then(|| fingerprint(&("text", text))),
        Cell::Steer(ack) => Some(fingerprint(&("steer", ack))),
        Cell::Thought(th) => th
            .took
            .map(|took| fingerprint(&("thought", &th.text, took))),
        Cell::Tool(tc) => {
            let ok = tc.ok?;
            let diffs: Vec<_> = tc
                .diffs
                .iter()
                .map(|d| (&d.path, &d.old, &d.new, d.truncated))
                .collect();
            Some(fingerprint(&(
                ("tool", &tc.id, &tc.title, &tc.kind, &tc.paths),
                (&tc.output, ok, tc.took, diffs),
            )))
        }
    }
}

fn cache_key(content: u64, width: usize, expand: bool, markdown: bool) -> crate::render_cache::Key {
    crate::render_cache::Key {
        content,
        width: width.min(u16::MAX as usize) as u16,
        expand,
        markdown,
    }
}

/// A cell's rows wrapped to `width`, from the render cache once finished.
pub fn cell_rows(
    cell: &Cell,
    width: usize,
    expand: bool,
    markdown: bool,
    streaming: bool,
) -> std::rc::Rc<Vec<Line<'static>>> {
    let build = || {
        let lines = match cell {
            Cell::Tool(tc) => tool_cell_lines_at(tc, expand, width),
            other => cell_lines(other, expand, markdown, streaming),
        };
        crate::wrap::wrap_lines(&lines, width)
    };
    match finished_fingerprint(cell, streaming) {
        Some(content) => {
            crate::render_cache::rows(cache_key(content, width, expand, markdown), build)
        }
        None => std::rc::Rc::new(build()),
    }
}

/// A history message's body (markdown or plain) wrapped to `width`, cached.
pub fn message_rows(
    content: &str,
    width: usize,
    markdown: bool,
) -> std::rc::Rc<Vec<Line<'static>>> {
    let build = || {
        let lines = if markdown {
            crate::markdown::render(content)
        } else {
            sanitize_for_display(content)
                .lines()
                .map(|l| Line::from(l.to_owned()))
                .collect()
        };
        crate::wrap::wrap_lines(&lines, width)
    };
    let content = crate::render_cache::fingerprint(&("message", content));
    crate::render_cache::rows(cache_key(content, width, false, markdown), build)
}

/// Ctrl-F focus view: the cell that is a turn's answer (its last non-empty
/// text). Every other text and thought is hidden.
pub fn focus_answer_index(cells: &[Cell]) -> Option<usize> {
    cells
        .iter()
        .rposition(|c| matches!(c, Cell::Text(t) if !t.trim().is_empty()))
}

/// Ctrl-F focus view: a tool as one line, `• 編集 src/a.rs +12 −3 (0.4s)`.
pub fn focus_tool_rows(tc: &ToolCell, width: usize) -> Vec<Line<'static>> {
    let (running, finished) = kind_verbs(&tc.kind);
    let label = if tc.kind == "edit" && !tc.paths.is_empty() {
        tc.paths.join(", ")
    } else {
        tc.title.clone()
    };
    let label = sanitize_for_display(label.lines().next().unwrap_or_default());
    let stat = if tc.diffs.is_empty() {
        String::new()
    } else {
        let (a, d) = diffstat(&tc.diffs);
        format!(" +{a} −{d}")
    };
    let took = format!(" ({:.1}s)", tc.took.unwrap_or_default().as_secs_f64());
    let (glyph, color, verb, took) = match tc.ok {
        None => ("• ", pulse_color(Some(tc.started)), running, String::new()),
        Some(true) => ("• ", Color::Green, finished, took),
        Some(false) => ("✗ ", Color::Red, finished, took),
    };
    let fixed =
        2 + crate::wrap::display_width(verb) + 1 + crate::wrap::display_width(&stat) + took.len();
    let line = Line::from(vec![
        Span::styled(glyph, Style::default().fg(color)),
        Span::styled(
            format!("{verb} "),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(crate::wrap::clip_end(&label, width.saturating_sub(fixed))),
        Span::styled(stat, Style::default().fg(Color::Gray)),
        Span::styled(took, dim()),
    ]);
    crate::wrap::wrap_line(&line, width)
}

fn context_style(pct: u64) -> Style {
    // r12-cost: warn from 80%, alert from 90%.
    if pct >= crate::app::CONTEXT_ALERT_PCT {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if pct >= crate::app::CONTEXT_WARN_PCT {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    }
}

/// ` 文脈 12% ` for the conversation title: yellow from 80%, red from 90%
/// (the number is always there, so the state never rests on colour alone).
pub fn context_title(thread: Option<&TurnThread>) -> Option<Line<'static>> {
    let pct = thread?.context_percent()?;
    Some(Line::from(Span::styled(format!(" 文脈 {pct}% "), context_style(pct))).right_aligned())
}

/// From 80% a status line under the conversation offers the host's
/// compression command; `Ctrl-X %` only types it. It sits there rather
/// than in the title, which a narrow pane clips.
pub fn compress_hint(thread: &TurnThread) -> Option<Line<'static>> {
    let pct = thread
        .context_percent()
        .filter(|p| *p >= crate::app::CONTEXT_WARN_PCT)?;
    Some(Line::from(Span::styled(
        match thread.compress_command() {
            Some(cmd) => format!("⚠ 文脈 {pct}% · Ctrl-X % で {cmd}"),
            None => format!("⚠ 文脈 {pct}% · 圧縮コマンドなし"),
        },
        context_style(pct),
    )))
}

/// ` モデル: <name> ` for the conversation's bottom border.
pub fn model_title(app: &App) -> Option<Line<'static>> {
    let model = app.compose_model()?;
    Some(Line::from(Span::styled(
        format!(
            " モデル: {} (Ctrl-P) ",
            sanitize_for_display(model.current_name())
        ),
        dim(),
    )))
}

/// The approval modal's lines: the whole request (command wrapped, never
/// cut), the tool kind, where it runs, any diff, the choices with the cursor
/// (it starts on 拒否) and the fixed note that standing grants live in the
/// Hermes TUI.
pub fn approval_modal_lines(
    ask: &AskState,
    place: &str,
    cwd: Option<&str>,
    width: usize,
) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'static>> = sanitize_for_display(&ask.question)
        .lines()
        .map(|l| Line::from(Span::styled(l.to_string(), bold)))
        .collect();
    if !ask.tool_kind.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("種類: ", dim()),
            Span::raw(kind_label(&ask.tool_kind).to_string()),
        ]));
    }
    let mut where_ = sanitize_for_display(place);
    if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
        where_.push_str(&format!(" · {}", sanitize_for_display(cwd)));
    }
    if !where_.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("場所: ", dim()),
            Span::raw(where_),
        ]));
    }
    let detail = sanitize_for_display(&ask.detail);
    if !detail.trim().is_empty() && detail.trim() != ask.question.trim() {
        lines.extend(detail.lines().map(|l| {
            Line::from(Span::styled(
                l.to_string(),
                Style::default().fg(Color::Cyan),
            ))
        }));
    }
    if !ask.diffs.is_empty() {
        lines.extend(diff_lines(
            &ask.diffs,
            false,
            DIFF_MODAL_ROWS,
            "  ",
            true,
            width,
        ));
    }
    lines.push(Line::default());
    for (i, c) in ask.choices.iter().enumerate() {
        let label = match c.kind.as_deref() {
            Some("allow_once") => "今回だけ許可".to_string(),
            Some("reject_once") => "拒否".to_string(),
            _ => sanitize_for_display(&c.label),
        };
        let selected = i == ask.sel;
        let style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!("{}{}. {label}", if selected { "› " } else { "  " }, i + 1),
            style,
        )));
    }
    lines.push(Line::from(Span::styled(APPROVAL_FIXED_LINE, dim())));
    lines.push(Line::from(Span::styled(
        "数字/↑↓ で選択 · Enter で決定 · Esc で拒否",
        dim(),
    )));
    lines
}

/// The model picker, drawn over the bottom of the conversation.
pub fn draw_model_picker(frame: &mut Frame, conv: Rect, app: &App) {
    let Some((rows, sel)) = app.model_picker_rows() else {
        return;
    };
    let query = app
        .compose
        .model_picker
        .as_ref()
        .map(|p| sanitize_for_display(&p.query))
        .unwrap_or_default();
    let current = app
        .compose_model()
        .map(|m| m.current.clone())
        .unwrap_or_default();
    let mut lines = vec![Line::from(vec![
        Span::styled("絞り込み: ", dim()),
        Span::raw(format!("{query}_")),
    ])];
    const ROWS: usize = 8;
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("一致するモデルなし", dim())));
    }
    let start = sel
        .saturating_sub(ROWS - 1)
        .min(rows.len().saturating_sub(ROWS));
    for (i, o) in rows.iter().enumerate().skip(start).take(ROWS) {
        let selected = i == sel;
        let style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let mut spans = vec![Span::styled(
            format!("{}{}", if selected { "› " } else { "  " }, o.name),
            style,
        )];
        if o.value == current {
            spans.push(Span::styled(" (使用中)", dim()));
        }
        lines.push(Line::from(spans));
    }
    let height = (lines.len() as u16 + 2).min(conv.height.saturating_sub(2));
    if height < 3 || conv.width < 6 {
        return;
    }
    let rect = Rect::new(
        conv.x + 1,
        conv.y + conv.height - 1 - height,
        conv.width - 2,
        height,
    );
    // Row 0 inside the border is the filter line; candidates follow.
    crate::app::note_popup_rows(
        crate::app::PopupKind::Model,
        Rect::new(
            rect.x + 1,
            rect.y + 2,
            rect.width - 2,
            rect.height.saturating_sub(3),
        ),
        start,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title("モデルを選ぶ · Enter 決定 · Esc 閉じる"),
        ),
        rect,
    );
}

/// One pager entry's lines as drawn (without the selection marker); find
/// matches against exactly these.
/// `width` is the pager's text width, so diff rows wrap exactly as drawn
/// (0: unwrapped).
pub fn pager_entry_body(
    app: &App,
    entry: &PagerEntry<'_>,
    index: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let expand = app
        .compose
        .pager
        .as_ref()
        .is_some_and(|p| p.expanded.contains(&index))
        || app.compose.expand_tools;
    match entry {
        PagerEntry::Prompt(p) => {
            let mut v = vec![Line::from(Span::styled(
                "── あなた ──",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))];
            v.extend(
                sanitize_for_display(p)
                    .lines()
                    .map(|l| Line::from(l.to_owned())),
            );
            v
        }
        PagerEntry::Cell(Cell::Tool(tc)) => tool_cell_lines_at(tc, expand, width),
        PagerEntry::Cell(cell) => cell_lines(cell, expand, app.markdown_preview, false),
        PagerEntry::Reply(text) => text_lines(text.trim_start(), app.markdown_preview, false),
    }
}

/// The pager's bottom line: its keys, or the find prompt with the hit
/// position (`/query · 2/5`, `一致なし`).
fn pager_footer(app: &App, sel: usize) -> Line<'static> {
    let search = app.compose.pager.as_ref().and_then(|p| p.search.as_ref());
    let Some(s) = search else {
        return Line::from(Span::styled(
            " ↑↓ 選択 · Enter 開閉 · / 検索 · { } 前/次の質問 · Esc/Ctrl-T 閉じる ",
            dim(),
        ));
    };
    let query = sanitize_for_display(&s.query);
    let hits = app.pager_hits();
    let pos = if s.query.is_empty() {
        String::new()
    } else if hits.is_empty() {
        " · 一致なし".to_string()
    } else {
        match hits.iter().position(|h| *h == sel) {
            Some(i) => format!(" · {}/{}", i + 1, hits.len()),
            None => format!(" · {} 件", hits.len()),
        }
    };
    let keys = if s.editing {
        " · Enter 確定 · Esc 取消"
    } else {
        " · n/N 次/前 · Esc 解除"
    };
    let cursor = if s.editing { "_" } else { "" };
    Line::from(vec![
        Span::styled(
            format!(" /{query}{cursor}"),
            Style::default().fg(Color::Yellow),
        ),
        Span::styled(format!("{pos}{keys} "), dim()),
    ])
}

/// Ctrl-T: the box's whole transcript over the full frame. Each prompt and
/// cell is an entry; ↑↓ select, Enter expands or collapses that entry only.
pub fn draw_transcript_pager(frame: &mut Frame, area: Rect, app: &App) {
    let Some(pager) = app.compose.pager.as_ref() else {
        return;
    };
    if area.width < 4 || area.height < 3 {
        return;
    }
    let thread = app.compose_thread();
    let entries = thread.map(pager_entries).unwrap_or_default();
    let sel = pager.sel.min(entries.len().saturating_sub(1));
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut sel_start = 0;
    let query = pager
        .search
        .as_ref()
        .map(|s| s.query.clone())
        .filter(|q| !q.is_empty());
    let mut hit_index = 0;
    for (i, entry) in entries.iter().enumerate() {
        let mut body = pager_entry_body(app, entry, i, area.width.saturating_sub(4) as usize);
        if let Some(q) = query.as_deref() {
            let n = crate::pager_search::count_matches(&body, q);
            let active = if i == sel {
                hit_index..hit_index + n
            } else {
                0..0
            };
            body = crate::pager_search::highlight_lines(body, q, hit_index, active);
            hit_index += n;
        }
        if body.is_empty() {
            body.push(Line::default());
        }
        let marker = if i == sel {
            Span::styled(
                "› ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("  ")
        };
        if i == sel {
            sel_start = lines.len();
        }
        for (k, mut line) in body.into_iter().enumerate() {
            line.spans.insert(
                0,
                if k == 0 {
                    marker.clone()
                } else {
                    Span::raw("  ")
                },
            );
            lines.push(line);
        }
    }
    if entries.is_empty() {
        lines.push(Line::from(Span::styled("  (まだ何もありません)", dim())));
    }
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    // Wrapped here (grapheme widths, URLs kept whole) rather than by
    // `Paragraph::wrap`, so the row count and the paint agree.
    let before = crate::wrap::wrap_lines(&lines[..sel_start], inner_w).len();
    let rows = crate::wrap::wrap_lines(&lines, inner_w);
    let total = rows.len();
    let para = Paragraph::new(rows);
    let top = before
        .saturating_sub(inner_h / 3)
        .min(total.saturating_sub(inner_h));
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title("» トランスクリプト «")
        .title_bottom(pager_footer(app, sel));
    frame.render_widget(para.block(block).scroll((top as u16, 0)), area);
}
