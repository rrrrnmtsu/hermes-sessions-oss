//! Pure reader helpers: no backend, network, execution or persisted transcript state.
use crate::model::PreviewMessage;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchHit {
    pub row: u16,
}

/// Search only already loaded text. Hard line breaks do not form a match.
pub fn search_hits(text: &Text<'_>, query: &str, width: u16) -> Vec<SearchHit> {
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        widgets::{Paragraph, Widget, Wrap},
    };
    if width == 0 {
        return Vec::new();
    }
    let needle = fold(query);
    if needle.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut base_row = 0usize;
    for line in &text.lines {
        let mapped = MappedLine::new(line);
        let ranges = mapped.matches(&needle);
        // Neutral marker styles encode original grapheme indices. Rendering
        // through the actual Paragraph is intentional: cell arithmetic alone
        // disagrees with ratatui's word wrapping, discarded spaces and CJK.
        let marked = Line::from(
            mapped
                .pieces
                .iter()
                .enumerate()
                .map(|(index, piece)| {
                    let id = index + 1;
                    Span::styled(
                        mapped.original[piece.original.clone()].to_owned(),
                        Style::default().fg(Color::Rgb(
                            (id >> 16) as u8,
                            (id >> 8) as u8,
                            id as u8,
                        )),
                    )
                })
                .collect::<Vec<_>>(),
        );
        let paragraph = Paragraph::new(marked).wrap(Wrap { trim: false });
        let row_count = paragraph.line_count(width).max(1);
        if !ranges.is_empty() {
            let mut rows = vec![None; mapped.pieces.len()];
            // Never allocate an unbounded width*height Buffer for a transcript.
            let page_height = (65_536usize / usize::from(width)).clamp(1, 128);
            let render_rows = row_count.min(usize::from(u16::MAX));
            for offset in (0..render_rows).step_by(page_height) {
                let height = page_height.min(render_rows - offset) as u16;
                let area = Rect::new(0, 0, width, height);
                let mut buffer = Buffer::empty(area);
                paragraph
                    .clone()
                    .scroll((offset as u16, 0))
                    .render(area, &mut buffer);
                for y in 0..height {
                    for x in 0..width {
                        if let Color::Rgb(r, g, b) = buffer[(x, y)].fg {
                            let id =
                                (usize::from(r) << 16) | (usize::from(g) << 8) | usize::from(b);
                            if let Some(row) =
                                id.checked_sub(1).and_then(|index| rows.get_mut(index))
                            {
                                row.get_or_insert(offset + usize::from(y));
                            }
                        }
                    }
                }
            }
            for range in ranges {
                let start = mapped
                    .pieces
                    .partition_point(|piece| piece.original.end <= range.start);
                let end = mapped
                    .pieces
                    .partition_point(|piece| piece.original.start < range.end);
                let row = rows[start..end]
                    .iter()
                    .flatten()
                    .next()
                    .copied()
                    // Whitespace-only matches may be swallowed at a wrap.
                    .or_else(|| rows[..start].iter().rev().flatten().next().copied())
                    .or_else(|| rows[end..].iter().flatten().next().copied())
                    .unwrap_or(0);
                hits.push(SearchHit {
                    row: base_row.saturating_add(row).min(usize::from(u16::MAX)) as u16,
                });
            }
        }
        base_row = base_row.saturating_add(row_count);
    }
    hits
}

/// Highlight whole original graphemes, never byte offsets into a case-folded
/// string. Adjacent styled spans are searched as one logical line. A grapheme
/// split across spans uses the base character's style so ratatui cannot drop
/// a standalone combining mark. All other styles/alignment are retained.
pub fn highlight(text: &Text<'_>, query: &str, active_index: usize) -> Text<'static> {
    let needle = fold(query);
    let mut index = 0;
    let lines = text
        .lines
        .iter()
        .map(|line| {
            let mapped = MappedLine::new(line);
            let hits = mapped.matches(&needle);
            let mut spans = Vec::new();
            for piece in &mapped.pieces {
                let candidate = hits.partition_point(|range| range.end <= piece.original.start);
                let hit = hits
                    .get(candidate)
                    .filter(|range| overlaps(range, &piece.original))
                    .map(|_| candidate);
                let mut style = piece.style;
                if let Some(hit) = hit {
                    style = style.bg(if index + hit == active_index {
                        Color::LightYellow
                    } else {
                        Color::DarkGray
                    });
                    if index + hit == active_index {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                }
                push_span(&mut spans, &mapped.original[piece.original.clone()], style);
            }
            index += hits.len();
            Line {
                spans,
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect::<Vec<_>>();
    Text {
        lines,
        style: text.style,
        alignment: text.alignment,
    }
}

fn push_span(spans: &mut Vec<Span<'static>>, content: &str, style: Style) {
    if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
        last.content.to_mut().push_str(content);
    } else {
        spans.push(Span::styled(content.to_owned(), style));
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

// Unicode expansions (İ -> i + dot, ß -> ss, ligatures) are deliberately
// mapped back to their whole original grapheme. Dotless i is not ASCII i.
fn fold(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if c == '\u{131}' {
            out.push(c);
        } else {
            for c in c.to_uppercase().flat_map(char::to_lowercase) {
                if c == 'ß' {
                    out.push_str("ss");
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

struct Piece {
    original: Range<usize>,
    folded: Range<usize>,
    style: Style,
}

struct MappedLine {
    original: String,
    folded: String,
    pieces: Vec<Piece>,
}

impl MappedLine {
    fn new(line: &Line<'_>) -> Self {
        let original = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        let mut folded = String::new();
        let mut pieces = Vec::new();
        let mut span_index = 0;
        let mut span_end = line.spans.first().map_or(0, |span| span.content.len());
        for (start, grapheme) in original.grapheme_indices(true) {
            while span_end <= start && span_index + 1 < line.spans.len() {
                span_index += 1;
                span_end += line.spans[span_index].content.len();
            }
            let fold_start = folded.len();
            folded.push_str(&fold(grapheme));
            pieces.push(Piece {
                original: start..start + grapheme.len(),
                folded: fold_start..folded.len(),
                style: line
                    .spans
                    .get(span_index)
                    .map_or_else(Style::default, |span| span.style),
            });
        }
        Self {
            original,
            folded,
            pieces,
        }
    }

    fn matches(&self, needle: &str) -> Vec<Range<usize>> {
        if needle.is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for (start, _) in self.folded.match_indices(needle) {
            let end = start + needle.len();
            let first = self
                .pieces
                .partition_point(|piece| piece.folded.end <= start);
            let last = self
                .pieces
                .partition_point(|piece| piece.folded.start < end);
            if first < last {
                let range = self.pieces[first].original.start..self.pieces[last - 1].original.end;
                // An expanded character may match more than once (s in ß).
                if matches.last() != Some(&range) {
                    matches.push(range);
                }
            }
        }
        matches
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyItem {
    pub label: String,
    pub text: String,
}

pub fn copy_items(messages: &[PreviewMessage]) -> Vec<CopyItem> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut items = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if !matches!(message.role.as_str(), "user" | "assistant") {
            continue;
        }
        let text = crate::sanitize::sanitize_for_display(&message.content);
        let label = format!("{} message {}", message.role, index + 1);
        items.push(CopyItem {
            label: label.clone(),
            text: text.clone(),
        });
        let mut code = None;
        let mut code_index = 0;
        for event in Parser::new(&text) {
            match event {
                Event::Start(Tag::CodeBlock(_)) => code = Some(String::new()),
                Event::Text(part) if code.is_some() => {
                    code.as_mut().expect("inside code block").push_str(&part);
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(text) = code.take() {
                        code_index += 1;
                        items.push(CopyItem {
                            label: format!("{label} code {code_index}"),
                            text,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    items
}
