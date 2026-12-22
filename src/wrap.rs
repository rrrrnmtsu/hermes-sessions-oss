//! Terminal cell widths measured the way ratatui paints them, and the line
//! wrapper the input box uses instead of `Paragraph::wrap`.
//!
//! ratatui writes one grapheme cluster per cell symbol and advances by that
//! cluster's `unicode-width` (dropping zero-width clusters and any holding a
//! control character), so "⚠️" (VS16) takes two cells and a ZWJ family two,
//! not the per-char sums of 1 and 6. Measuring per char made the input
//! cursor and the clipped labels drift by those differences.
//!
//! The wrapper breaks between words, between wide (CJK) characters and
//! around URLs, and never inside a URL that fits on a row.
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Cells one grapheme cluster takes on screen.
pub fn grapheme_width(g: &str) -> usize {
    if g.chars().any(char::is_control) {
        0
    } else {
        g.width()
    }
}

/// Cells `s` takes on screen (one row, no wrapping).
pub fn display_width(s: &str) -> usize {
    s.graphemes(true).map(grapheme_width).sum()
}

/// `s` cut to `width` cells with a trailing `…` when it does not fit.
pub fn clip_end(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut out = String::new();
    for g in s.graphemes(true) {
        let w = grapheme_width(g);
        if used + w > width - 1 {
            break;
        }
        used += w;
        out.push_str(g);
    }
    out.push('…');
    out
}

/// The end of `s` in `width` cells with a leading `…` when it does not fit.
pub fn clip_start(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut tail = Vec::new();
    for g in s.graphemes(true).rev() {
        let w = grapheme_width(g);
        if used + w > width - 1 {
            break;
        }
        used += w;
        tail.push(g);
    }
    let mut out = String::from("…");
    out.extend(tail.into_iter().rev());
    out
}

fn url_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c)
}

/// Byte ranges of the URLs in `s`: `scheme://…` or `www.host.tld…`, ending
/// at whitespace, a non-ASCII character or trailing sentence punctuation.
/// Paths (`src/main.rs`) are not URLs.
pub fn url_ranges(s: &str) -> Vec<Range<usize>> {
    let bytes = s.as_bytes();
    let boundary = |i: usize| i == 0 || !(bytes[i - 1] as char).is_ascii_alphanumeric();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = if s[i..].starts_with("://") {
            // Walk back over the scheme.
            let mut st = i;
            while st > 0 {
                let c = bytes[st - 1] as char;
                if c.is_ascii_alphanumeric() || "+.-".contains(c) {
                    st -= 1;
                } else {
                    break;
                }
            }
            while st < i && !(bytes[st] as char).is_ascii_alphabetic() {
                st += 1;
            }
            (st < i && boundary(st)).then_some((st, i + 3))
        } else if (s[i..].starts_with("www.") || s[i..].starts_with("WWW.")) && boundary(i) {
            Some((i, i + 4))
        } else {
            None
        };
        let Some((st, body)) = start else {
            i += s[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        let mut end = body;
        while end < bytes.len() && url_char(bytes[end] as char) {
            end += 1;
        }
        // Trailing punctuation belongs to the sentence; a `)` only when unbalanced.
        while end > body {
            let c = bytes[end - 1] as char;
            let unbalanced_paren =
                c == ')' && s[st..end].matches('(').count() < s[st..end].matches(')').count();
            if ".,;:!?'\"".contains(c) || unbalanced_paren || c == ']' && !s[st..end].contains('[')
            {
                end -= 1;
            } else {
                break;
            }
        }
        let host_ok = if s[st..].starts_with("www.") || s[st..].starts_with("WWW.") {
            s[st + 4..end].contains('.')
        } else {
            end > body
        };
        if host_ok {
            out.push(st..end);
            i = end;
        } else {
            i = body;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Space,
    Url,
    /// One wide (CJK/emoji) cluster: a break opportunity on both sides.
    Wide,
    Word,
}

struct Glyph<'a> {
    text: &'a str,
    width: usize,
    style: Style,
}

/// Closing punctuation that should not start a row (simple kinsoku).
fn no_line_start(g: &str) -> bool {
    matches!(
        g,
        "。" | "、" | "，" | "．" | "）" | "」" | "』" | "】" | "〉" | "》" | "！" | "？" | "ー"
    )
}

/// `line` broken into rows of at most `width` cells. Each row keeps the
/// line's style and alignment and the spans' styles. A URL is kept on one
/// row when it fits on one; a longer one starts its own row.
pub fn wrap_line(line: &Line<'_>, width: usize) -> Vec<Line<'static>> {
    let owned = || Line {
        spans: line
            .spans
            .iter()
            .map(|s| Span::styled(s.content.to_string(), s.style))
            .collect(),
        style: line.style,
        alignment: line.alignment,
    };
    if width == 0
        || line
            .spans
            .iter()
            .map(|s| display_width(&s.content))
            .sum::<usize>()
            <= width
    {
        return vec![owned()];
    }
    let mut text = String::new();
    let mut glyphs: Vec<(usize, Glyph)> = Vec::new();
    for span in &line.spans {
        for (off, g) in span.content.grapheme_indices(true) {
            glyphs.push((
                text.len() + off,
                Glyph {
                    text: g,
                    width: grapheme_width(g),
                    style: span.style,
                },
            ));
        }
        text.push_str(&span.content);
    }
    let urls = url_ranges(&text);
    let in_url = |off: usize| urls.iter().any(|r| r.contains(&off));
    // Tokens as glyph index ranges.
    let mut tokens: Vec<(Kind, Range<usize>)> = Vec::new();
    for (i, (off, g)) in glyphs.iter().enumerate() {
        let kind = if in_url(*off) {
            Kind::Url
        } else if g.text.chars().all(char::is_whitespace) {
            Kind::Space
        } else if g.width >= 2 {
            Kind::Wide
        } else {
            Kind::Word
        };
        let joins = match tokens.last() {
            None => false,
            Some(_) if g.width == 0 => true,
            Some((last, _)) if kind == Kind::Wide => no_line_start(g.text) && *last != Kind::Space,
            Some((last, _)) => *last == kind && *last != Kind::Wide,
        };
        match tokens.last_mut() {
            Some((_, r)) if joins => r.end = i + 1,
            _ => tokens.push((kind, i..i + 1)),
        }
    }
    let mut rows: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0;
    let width_of =
        |r: &Range<usize>| -> usize { glyphs[r.clone()].iter().map(|(_, g)| g.width).sum() };
    for (kind, r) in tokens {
        let tw = width_of(&r);
        if used + tw <= width {
            rows.last_mut().unwrap().extend(r);
            used += tw;
            continue;
        }
        if kind == Kind::Space {
            // The break replaces the space (a run wider than a row on an
            // empty row is dropped rather than painted past the edge).
            if used > 0 {
                rows.push(Vec::new());
                used = 0;
            }
            continue;
        }
        if tw <= width || (kind == Kind::Url && used > 0) {
            if used > 0 {
                rows.push(Vec::new());
                used = 0;
            }
            if tw <= width {
                rows.last_mut().unwrap().extend(r);
                used = tw;
                continue;
            }
        }
        // Longer than a row: break between clusters.
        for i in r {
            let w = glyphs[i].1.width;
            if used + w > width && used > 0 {
                rows.push(Vec::new());
                used = 0;
            }
            rows.last_mut().unwrap().push(i);
            used += w;
        }
    }
    if rows.len() > 1 && rows.last().is_some_and(Vec::is_empty) {
        rows.pop();
    }
    rows.into_iter()
        .map(|idx| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut cur = String::new();
            let mut style = None;
            for i in idx {
                let g = &glyphs[i].1;
                if style.is_some_and(|s| s != g.style) {
                    spans.push(Span::styled(std::mem::take(&mut cur), style.unwrap()));
                }
                style = Some(g.style);
                cur.push_str(g.text);
            }
            if let Some(s) = style {
                spans.push(Span::styled(cur, s));
            }
            Line {
                spans,
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

/// Every line wrapped to `width` cells.
pub fn wrap_lines(lines: &[Line<'_>], width: usize) -> Vec<Line<'static>> {
    lines.iter().flat_map(|l| wrap_line(l, width)).collect()
}

/// A conversation's rows, built in order from raw lines (wrapped here) and
/// already-wrapped shared blocks (finished cells from the render cache),
/// without copying the blocks: only [`Rows::window`] clones rows, and only
/// the ones on screen. A long transcript then costs a frame little more
/// than its visible part, which keeps the animated status line's 100 ms
/// heartbeat cheap.
#[derive(Debug, Default)]
pub struct Rows {
    width: usize,
    blocks: Vec<std::rc::Rc<Vec<Line<'static>>>>,
    raw: Vec<Line<'static>>,
}

impl Rows {
    pub fn new(width: usize) -> Self {
        Self {
            width,
            ..Self::default()
        }
    }

    /// A line still to be wrapped.
    pub fn push(&mut self, line: Line<'static>) {
        self.raw.push(line);
    }

    /// Lines still to be wrapped.
    pub fn extend(&mut self, lines: impl IntoIterator<Item = Line<'static>>) {
        self.raw.extend(lines);
    }

    /// Rows already wrapped to this width.
    pub fn extend_wrapped(&mut self, rows: std::rc::Rc<Vec<Line<'static>>>) {
        self.flush();
        self.blocks.push(rows);
    }

    fn flush(&mut self) {
        if !self.raw.is_empty() {
            let wrapped = wrap_lines(&std::mem::take(&mut self.raw), self.width);
            self.blocks.push(std::rc::Rc::new(wrapped));
        }
    }

    /// Rows in total.
    pub fn len(&mut self) -> usize {
        self.flush();
        self.blocks.iter().map(|b| b.len()).sum()
    }

    pub fn is_empty(&mut self) -> bool {
        self.len() == 0
    }

    /// Rows `top..top + height`, cloned.
    pub fn window(&mut self, top: usize, height: usize) -> Vec<Line<'static>> {
        self.flush();
        self.blocks
            .iter()
            .flat_map(|b| b.iter())
            .skip(top)
            .take(height)
            .cloned()
            .collect()
    }
}
