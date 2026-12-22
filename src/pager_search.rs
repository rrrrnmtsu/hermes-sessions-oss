//! Find-in-transcript for the Ctrl-T pager: case-insensitive matching on
//! whole grapheme clusters (a query `e` never matches the `e` of `e` +
//! combining acute, and a hit never ends inside a cluster) and highlighting
//! of the hits in already rendered lines.
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Simple case fold, per grapheme (dotless ı kept, ß as ss).
fn fold(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if c == '\u{131}' {
            out.push(c);
            continue;
        }
        for c in c.to_uppercase().flat_map(char::to_lowercase) {
            if c == 'ß' {
                out.push_str("ss");
            } else {
                out.push(c);
            }
        }
    }
    out
}

/// Byte ranges of `text` matching `query`, each covering whole graphemes.
pub fn grapheme_matches(text: &str, query: &str) -> Vec<Range<usize>> {
    let needle = fold(query);
    if needle.is_empty() {
        return Vec::new();
    }
    // (folded start, folded end, original range) per grapheme.
    let mut folded = String::new();
    let mut map: Vec<(usize, usize, Range<usize>)> = Vec::new();
    for (start, g) in text.grapheme_indices(true) {
        let fs = folded.len();
        folded.push_str(&fold(g));
        map.push((fs, folded.len(), start..start + g.len()));
    }
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(pos) = folded[from..].find(&needle) {
        let start = from + pos;
        let end = start + needle.len();
        let first = map.iter().position(|(fs, _, _)| *fs == start);
        let last = map.iter().position(|(_, fe, _)| *fe == end);
        if let (Some(a), Some(b)) = (first, last)
            && a <= b
        {
            out.push(map[a].2.start..map[b].2.end);
            from = end;
        } else {
            // Advance by one char so overlapping candidates are still tried.
            from = start + folded[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

/// The plain text of a rendered line.
pub fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Hits in `lines`, counted line by line (a hit never spans lines).
pub fn count_matches(lines: &[Line<'_>], query: &str) -> usize {
    lines
        .iter()
        .map(|l| grapheme_matches(&line_text(l), query).len())
        .sum()
}

/// `lines` with every hit on a dark background; hits numbered from
/// `first_index` that fall in `active` are bright and bold instead.
pub fn highlight_lines(
    lines: Vec<Line<'static>>,
    query: &str,
    first_index: usize,
    active: Range<usize>,
) -> Vec<Line<'static>> {
    let mut index = first_index;
    lines
        .into_iter()
        .map(|line| {
            let text = line_text(&line);
            let hits = grapheme_matches(&text, query);
            if hits.is_empty() {
                return line;
            }
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut offset = 0;
            for span in &line.spans {
                let content = span.content.as_ref();
                let span_range = offset..offset + content.len();
                let mut cut = span_range.start;
                for (k, hit) in hits.iter().enumerate() {
                    let a = hit.start.max(span_range.start);
                    let b = hit.end.min(span_range.end);
                    if a >= b {
                        continue;
                    }
                    if cut < a {
                        spans.push(Span::styled(text[cut..a].to_string(), span.style));
                    }
                    let style = if active.contains(&(index + k)) {
                        span.style
                            .bg(Color::LightYellow)
                            .fg(Color::Black)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        span.style.bg(Color::DarkGray)
                    };
                    spans.push(Span::styled(text[a..b].to_string(), style));
                    cut = b;
                }
                if cut < span_range.end {
                    spans.push(Span::styled(
                        text[cut..span_range.end].to_string(),
                        span.style,
                    ));
                }
                offset = span_range.end;
            }
            index += hits.len();
            Line {
                spans,
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cover_whole_graphemes_only() {
        assert_eq!(
            grapheme_matches("cafe\u{301}", "cafe"),
            Vec::<Range<usize>>::new()
        );
        assert_eq!(grapheme_matches("cafe\u{301}", "CAFE\u{301}"), vec![0..6]);
        assert_eq!(grapheme_matches("aXa xa", "xa"), vec![1..3, 4..6]);
        assert_eq!(grapheme_matches("Straße", "STRASSE"), vec![0..7]);
        assert_eq!(grapheme_matches("⚠️ warn", "⚠"), Vec::<Range<usize>>::new());
    }

    #[test]
    fn highlight_splits_spans_without_losing_text() {
        let line = Line::from(vec![Span::raw("ab"), Span::raw("cab")]);
        let out = highlight_lines(vec![line], "ab", 0, 1..2);
        assert_eq!(line_text(&out[0]), "abcab");
        assert_eq!(out[0].spans.len(), 3);
        assert_eq!(out[0].spans[2].style.bg, Some(Color::LightYellow));
        assert_eq!(out[0].spans[0].style.bg, Some(Color::DarkGray));
    }
}
